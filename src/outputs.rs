//! Starting and stopping recordings, streams and the other outputs. Starting
//! something already running does nothing; a start that fails part way closes
//! what it had opened; a stop never makes the window wait.

use crate::engine::{Compositor, Engine};
use crate::model::*;
use crate::netvideo::{Net, NetOut};
use crate::output::{Encoder, Spec, Target};
use crate::outsize::{self, Format};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Finishes encoders side by side, so several cost one wait, not the sum.
fn finish_all(list: Vec<Encoder>, patience: Duration) -> Vec<thread::JoinHandle<bool>> {
    list.into_iter().map(|e| thread::spawn(move || e.finish(patience))).collect()
}

/// The network outputs a function's value names: empty for none, `None` for
/// one it does not know.
fn parse_net_outputs(value: &str) -> Option<Vec<Net>> {
    value
        .split([',', ' ', '+'])
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| match w.to_ascii_uppercase().as_str() {
            "NDI" => Some(Net::Ndi),
            "OMT" => Some(Net::Omt),
            _ => None,
        })
        .collect()
}

fn finish_later(list: Vec<Encoder>, patience: Duration) {
    drop(finish_all(list, patience));
}

/// How long a stopped recording waits for the picture under way and its
/// sound. Longer means a loop is stuck, and its end is padded.
const END_WAIT: Duration = Duration::from_secs(1);

/// A recording stopped, which the loops keep feeding until its picture and
/// its sound reach where it ends.
pub(crate) struct Ending {
    pub(crate) encoder: Encoder,
    /// The input a multi-recording records, `None` for the program.
    pub(crate) input: Option<u64>,
    patience: Duration,
    since: Instant,
}

/// Recordings being ended, and those being finished. Streams are not ended
/// this way: their last pictures do not matter, and a publisher kept a moment
/// longer would make a quick restart to the same key fail.
///
/// Locked before the lists recordings are taken from, so that the loops,
/// which visit it after them, find each recording in one or the other.
#[derive(Default)]
pub(crate) struct Endings {
    pub(crate) list: Vec<Ending>,
    /// Closing the program waits for these: killed with it, ffmpeg would
    /// leave a file without its end.
    finishing: Vec<thread::JoinHandle<bool>>,
    /// Closing has begun: it finishes the recordings left here itself.
    closing: bool,
}

impl Endings {
    fn end(&mut self, list: impl IntoIterator<Item = (Encoder, Option<u64>)>, patience: Duration) {
        let since = Instant::now();
        for (encoder, input) in list {
            encoder.stop();
            self.list.push(Ending { encoder, input, patience, since });
        }
    }

    fn finish(&mut self, list: Vec<Encoder>, patience: Duration) {
        self.finishing.retain(|job| !job.is_finished());
        self.finishing.extend(finish_all(list, patience));
    }
}

/// Stamp to the millisecond: stopping and starting within a second must not
/// write over the file still being closed.
fn stamp() -> String {
    chrono::Local::now().format("livecraft-%Y%m%d-%H%M%S-%3f").to_string()
}

/// Network senders being destroyed in the background. Starting new ones waits
/// for these, as a name stays taken until its sender is gone.
pub(crate) struct Teardowns {
    count: Mutex<usize>,
    idle: std::sync::Condvar,
}

impl Teardowns {
    fn begin(&self) {
        *self.count.lock().unwrap() += 1;
    }

    fn end(&self) {
        *self.count.lock().unwrap() -= 1;
        self.idle.notify_all();
    }

    /// Returns when none is left, or after `limit`.
    pub(crate) fn wait_idle(&self, limit: Duration) {
        let guard = self.count.lock().unwrap();
        drop(self.idle.wait_timeout_while(guard, limit, |n| *n > 0).unwrap());
    }
}

pub(crate) fn net_teardowns() -> &'static Teardowns {
    static T: Teardowns = Teardowns { count: Mutex::new(0), idle: std::sync::Condvar::new() };
    &T
}

/// Waits before the first, second and later restarts of a dropped stream.
const BACKOFF: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];

/// A restarted stream that held this long was a real connection: the next
/// loss starts the waits again from the shortest.
const STABLE: Duration = Duration::from_secs(30);

/// A restarted stream still shows as reconnecting until it has held this long,
/// as a publisher takes a moment to be refused.
const SETTLE: Duration = Duration::from_secs(5);

/// How long to wait before restart number `attempt` (the first is 1): 2 s,
/// 5 s, 10 s, then 10 s for ever.
pub(crate) fn backoff(attempt: u32) -> Duration {
    BACKOFF[(attempt.max(1) as usize - 1).min(BACKOFF.len() - 1)]
}

/// What the operator sees of the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Off,
    Streaming,
    /// Wanted but not up: the number of the restart under way or waited for.
    Reconnecting(u32),
}

impl StreamState {
    /// The word the remote control API gives.
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Streaming => "streaming",
            Self::Reconnecting(_) => "reconnecting",
        }
    }

    /// The elements of the API state: `streaming` stays True while wanted.
    pub fn xml(self) -> String {
        let wanted = if self == Self::Off { "False" } else { "True" };
        let attempt = if let Self::Reconnecting(n) = self { n } else { 0 };
        format!(
            "<streaming>{wanted}</streaming><streamingState>{}</streamingState>\
             <streamingAttempt>{attempt}</streamingAttempt>",
            self.api_name()
        )
    }
}

/// One destination group of the stream: the shared encoder, or a destination
/// with its own quality.
#[derive(Default)]
struct Slot {
    /// Restarts since the stream last held; 0 while it runs on its first go.
    attempt: u32,
    /// When the next restart starts. `None` while it runs, or is being tried.
    retry: Option<Instant>,
    trying: bool,
    /// When its encoder last started.
    since: Option<Instant>,
    /// What this encoder was started with: a restart uses it, not the project
    /// as it is now, so that unticking or reordering destinations mid-show
    /// cannot restart it onto another destination.
    group: Option<Group>,
}

impl Slot {
    fn up(&self) -> bool {
        self.retry.is_none() && !self.trying
    }
}

/// Streaming as the operator wants it, apart from what is running: it is
/// wanted from StartStreaming until StopStreaming, whatever the encoders do.
///
/// Locked after `streamers` where both are.
#[derive(Default)]
pub(crate) struct StreamWish {
    wanted: bool,
    slots: std::collections::BTreeMap<usize, Slot>,
}

impl StreamWish {
    fn state(&self) -> StreamState {
        if !self.wanted {
            return StreamState::Off;
        }
        let down = |s: &Slot| !s.up() || (s.attempt > 0 && s.since.is_some_and(|t| t.elapsed() < SETTLE));
        match self.slots.values().filter(|s| down(s)).map(|s| s.attempt.max(1)).max() {
            Some(n) => StreamState::Reconnecting(n),
            None => StreamState::Streaming,
        }
    }

    /// Notes that the encoder of `slot` ended on its own, and when to start
    /// again. Returns the number of the restart and the wait before it.
    fn lost(&mut self, slot: usize, now: Instant) -> (u32, Duration) {
        let s = self.slots.entry(slot).or_default();
        let held = s.since.is_some_and(|t| now.duration_since(t) >= STABLE);
        s.attempt = if held { 1 } else { s.attempt + 1 };
        let wait = backoff(s.attempt);
        s.retry = Some(now + wait);
        s.trying = false;
        s.since = None;
        (s.attempt, wait)
    }

    /// Stops waiting for `slot`: its error cannot heal. With no slot left the
    /// stream is no longer wanted.
    fn give_up(&mut self, slot: usize) {
        self.slots.remove(&slot);
        if self.slots.is_empty() {
            self.wanted = false;
        }
    }

    /// The slots whose restart is due, marked as being tried.
    fn due(&mut self, now: Instant) -> Vec<(usize, u32)> {
        if !self.wanted {
            return Vec::new();
        }
        let mut list = Vec::new();
        for (n, s) in self.slots.iter_mut() {
            if !s.trying && s.retry.is_some_and(|t| t <= now) {
                s.trying = true;
                s.retry = None;
                list.push((*n, s.attempt));
            }
        }
        list
    }
}

/// Whether a stream error is one that waiting cannot heal: an address that
/// cannot be used, a server that refused the key or the user, a missing
/// encoder. Anything else, as a refused, reset or timed-out connection, is
/// taken for the network and retried.
pub(crate) fn cannot_heal(error: &str) -> bool {
    let e = error.to_lowercase();
    const NETWORK: [&str; 11] = [
        "connection refused",
        "connection reset",
        "connection timed out",
        "timed out",
        "broken pipe",
        "unreachable",
        "end of file",
        "i/o error",
        "server returned 408",
        "server returned 429",
        "-138",
    ];
    const PERMANENT: [&str; 14] = [
        "protocol not found",
        "unable to parse",
        "invalid argument",
        "invalid url",
        "invalid address",
        "no such file",
        "permission denied",
        "unauthorized",
        "forbidden",
        "authentication failed",
        "server returned 4",
        "unrecognized option",
        "encoder not found",
        "unknown encoder",
    ];
    !NETWORK.iter().any(|n| e.contains(n)) && PERMANENT.iter().any(|p| e.contains(p))
}

/// Hides the stream keys in a text bound for the screen or a log, and what
/// follows the application name in any stream address left in it.
pub(crate) fn mask_keys(text: &str, keys: &[String]) -> String {
    let masked =
        keys.iter().filter(|k| !k.is_empty()).fold(text.to_string(), |e, k| e.replace(k.as_str(), "••••"));
    masked
        .split(' ')
        .map(|word| {
            let Some(i) = word.find("rtmp://").or_else(|| word.find("rtmps://")) else {
                return word.to_string();
            };
            // scheme://host/app/key: the key is whatever follows the 4th slash.
            match word[i..].match_indices('/').nth(3) {
                Some((j, _)) if j + 1 < word[i..].len() => format!("{}••••", &word[..i + j + 1]),
                _ => word.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One encoder of a stream, as `start_streaming` builds it.
#[derive(Clone)]
struct Group {
    slot: usize,
    label: String,
    urls: Vec<String>,
    format: Format,
    codec: String,
    kbps: u32,
    audio_kbps: u32,
    /// The stream keys inside `urls`, for hiding them.
    keys: Vec<String>,
}

impl Engine {
    /// The stream keys of the project, for hiding them.
    ///
    /// Those of the project as it is now, and those the running stream was
    /// started with: a key edited since is still in the address it uses.
    pub(crate) fn stream_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> =
            self.state.lock().unwrap().project.streams.iter().map(|d| d.key.trim().to_string()).collect();
        let wish = self.stream_wish.lock().unwrap();
        keys.extend(wish.slots.values().filter_map(|s| s.group.as_ref()).flat_map(|g| g.keys.clone()));
        keys
    }

    /// For interface tests: the stream is wanted and its first restart is
    /// under way, with nothing real behind it.
    #[cfg(test)]
    pub(crate) fn pretend_stream_reconnecting(&self) {
        let mut wish = self.stream_wish.lock().unwrap();
        wish.wanted = true;
        wish.slots.insert(0, Slot { attempt: 1, trying: true, ..Slot::default() });
    }

    pub fn stream_state(&self) -> StreamState {
        let state = self.stream_wish.lock().unwrap().state();
        // Encoders running with no wish, as when a test starts them by hand.
        if state == StreamState::Off && !self.streamers.lock().unwrap().is_empty() {
            return StreamState::Streaming;
        }
        state
    }

    fn format(&self) -> (usize, usize, u32) {
        let s = self.state.lock().unwrap();
        (s.project.out_w, s.project.out_h, s.project.fps)
    }

    /// Whether the graphics card composes: only it scales an output's size as
    /// it makes the picture. The processor would scale each size over again
    /// for every output, a cost not measured, so without the card, and while
    /// it is still opening, the outputs keep the project's size. Their rate
    /// is not held to this: a division of it only leaves pictures out.
    fn scales_on_card(&self) -> bool {
        matches!(*self.compositor.lock().unwrap(), Compositor::Gpu(_))
    }

    /// The `size` an output is made at: its own on the card, else the project's.
    fn size_here<'a>(&self, size: &'a str) -> &'a str {
        if self.scales_on_card() { size } else { "" }
    }

    /// What an output with its own `size` and `rate_div` is made as.
    fn made_as(&self, size: &str, rate_div: u32) -> Format {
        Format::of(self.format(), self.size_here(size), rate_div)
    }

    pub fn is_recording(&self) -> bool {
        !self.recorders.lock().unwrap().is_empty()
    }

    /// Streaming is on from the start until the operator stops it, also while
    /// a dropped stream waits to reconnect.
    pub fn is_streaming(&self) -> bool {
        self.stream_state() != StreamState::Off
    }

    pub fn is_multi(&self) -> bool {
        !self.multi.lock().unwrap().is_empty()
    }

    pub fn is_srt(&self) -> bool {
        !self.srt.lock().unwrap().is_empty()
    }

    /// Whether the program is composed on the graphics card now. Decides the
    /// pipe of an encoder starting: only from the card does NV12 come made.
    fn composing_on_card(&self) -> bool {
        matches!(*self.compositor.lock().unwrap(), Compositor::Gpu(_))
    }

    pub fn is_replay(&self) -> bool {
        self.replay.lock().unwrap().started.is_some()
    }

    /// Starts every enabled recorder. Returns where the first one writes.
    pub fn start_recording(&self, fallback_dir: &str) -> Result<String, String> {
        if self.is_recording() {
            return Ok(String::new());
        }
        *self.output_failure.lock().unwrap() = None;
        let on_card = self.composing_on_card();
        let cfgs = self.state.lock().unwrap().project.records.clone();
        let stamp = stamp();
        // Before anything starts, so that no recorder leaves a file behind for
        // another that cannot. Asked without waiting: not known yet is let
        // through, and ffmpeg then says what is wrong itself.
        for (n, cfg) in cfgs.iter().enumerate().filter(|(_, c)| c.enabled) {
            if let Some(p) = cfg.editing()
                && crate::ffmpeg::capabilities_if_known().is_some_and(|c| c.lacks_editing(p.encoder))
            {
                return Err(t!("outputs.profile_missing", n = n + 1, encoder = p.encoder));
            }
        }
        let mut started = Vec::new();
        let mut first = String::new();
        for (n, cfg) in cfgs.iter().enumerate().filter(|(_, c)| c.enabled) {
            let dir = if cfg.folder.is_empty() { fallback_dir } else { &cfg.folder };
            let made = self.made_as(&cfg.size, cfg.rate_div);
            let path = std::path::Path::new(dir)
                .join(format!("{stamp}-{}.{}", n + 1, cfg.extension()))
                .to_string_lossy()
                .into_owned();
            let opened = std::fs::create_dir_all(dir).map_err(|e| e.to_string()).and_then(|()| {
                Encoder::start_program(
                    Spec {
                        label: t!("outputs.recording_n", n = n + 1),
                        target: Target::File { path: path.clone(), split_minutes: cfg.split_minutes },
                        codec: cfg.encoder().to_string(),
                        w: made.w,
                        h: made.h,
                        fps: made.fps,
                        every: made.every,
                        kbps: cfg.video_kbps,
                        quality: cfg.quality(),
                        audio_kbps: cfg.audio_kbps,
                        audio: cfg.audio,
                    },
                    on_card,
                )
            });
            match opened {
                Ok(e) => started.push(e),
                Err(e) => {
                    finish_later(started, Duration::from_secs(5));
                    return Err(e);
                }
            }
            if first.is_empty() {
                first = path;
            }
        }
        if started.is_empty() {
            return Err(t!("outputs.no_recorder").into());
        }
        *self.recorders.lock().unwrap() = started;
        *self.record_started.lock().unwrap() = Some(Instant::now());
        Ok(first)
    }

    /// Each file ends where it was stopped, with the picture under way and
    /// the sound already made: the loops feed it until then, out of sight.
    pub fn stop_recording(&self) {
        let mut ending = self.ending.lock().unwrap();
        let list = std::mem::take(&mut *self.recorders.lock().unwrap());
        ending.end(list.into_iter().map(|e| (e, None)), Duration::from_secs(15));
        drop(ending);
        *self.record_started.lock().unwrap() = None;
    }

    /// Finishes the stopped recordings that reached their end, or waited too
    /// long for it. Both loops call it, so that one stuck cannot hold a file
    /// open.
    pub(crate) fn finish_ended(&self) {
        let mut ending = self.ending.lock().unwrap();
        if ending.closing || ending.list.is_empty() {
            return;
        }
        let done: Vec<Ending> =
            ending.list.extract_if(.., |e| e.encoder.ended() || e.since.elapsed() > END_WAIT).collect();
        for e in done {
            ending.finish(vec![e.encoder], e.patience);
        }
    }

    /// Every encoder that closing the program lets reach its end.
    fn each_ending_encoder(&self, mut visit: impl FnMut(&Encoder)) {
        self.recorders.lock().unwrap().iter().for_each(&mut visit);
        self.multi.lock().unwrap().iter().for_each(|(_, e)| visit(e));
        self.replay.lock().unwrap().cams.iter().for_each(|c| visit(&c.encoder));
        self.ending.lock().unwrap().list.iter().for_each(|e| visit(&e.encoder));
    }

    /// The encoders the stream needs, and how many destinations are ticked.
    /// Destinations of the same quality go through one encoder: those marked
    /// as sharing destination 1's, and any others whose own settings (size,
    /// rate, encoder, bitrates) come out the same. Each group is known by its
    /// first destination, so that a reconnect brings back that group alone.
    fn stream_plan(&self) -> Result<(Vec<Group>, usize), String> {
        let cfgs = self.state.lock().unwrap().project.streams.clone();
        let address = |c: &StreamCfg| {
            let base = c.url.trim().trim_end_matches('/');
            let key = c.key.trim();
            if key.is_empty() { base.to_string() } else { format!("{base}/{key}") }
        };
        let ready: Vec<&StreamCfg> =
            cfgs.iter().filter(|c| c.enabled && c.url.trim().len() > "rtmp://".len()).collect();
        if ready.is_empty() {
            return Err(t!("outputs.no_stream_address").into());
        }
        // The size each is made at: its own, or the project's when the processor composes.
        let owned: Vec<StreamCfg> = ready
            .iter()
            .map(|c| StreamCfg { size: self.size_here(&c.size).to_string(), ..(*c).clone() })
            .collect();
        let groups = stream_groups(&owned, self.format())
            .into_iter()
            .map(|(quality, members)| Group {
                slot: members[0],
                label: if members.len() > 1 || members[0] == 0 {
                    t!("outputs.streaming_shared", count = members.len())
                } else {
                    t!("outputs.streaming_n", n = members[0] + 1)
                },
                urls: members.iter().map(|n| address(ready[*n])).collect(),
                format: quality.format,
                codec: quality.codec,
                kbps: quality.kbps,
                audio_kbps: quality.audio_kbps,
                keys: members.iter().map(|n| ready[*n].key.trim().to_string()).collect(),
            })
            .collect();
        Ok((groups, ready.len()))
    }

    /// A fresh encoder for one group, started as for a normal start.
    fn start_group(&self, g: &Group) -> Result<Encoder, String> {
        let mut enc = Encoder::start_program(
            Spec {
                label: g.label.clone(),
                target: Target::Rtmp(g.urls.clone()),
                codec: g.codec.clone(),
                w: g.format.w,
                h: g.format.h,
                fps: g.format.fps,
                every: g.format.every,
                kbps: g.kbps,
                quality: None,
                audio_kbps: g.audio_kbps,
                audio: AudioPick::MASTER,
            },
            self.composing_on_card(),
        )?;
        enc.slot = g.slot;
        Ok(enc)
    }

    pub fn start_streaming(&self) -> Result<usize, String> {
        if self.is_streaming() {
            return Ok(0);
        }
        *self.output_failure.lock().unwrap() = None;
        let (groups, count) = self.stream_plan()?;
        let mut started: Vec<Encoder> = Vec::new();
        for g in &groups {
            match self.start_group(g) {
                Ok(e) => started.push(e),
                Err(e) => {
                    finish_later(started, Duration::from_secs(3));
                    return Err(e);
                }
            }
        }
        let now = Instant::now();
        let mut list = self.streamers.lock().unwrap();
        let mut wish = self.stream_wish.lock().unwrap();
        wish.wanted = true;
        wish.slots = groups
            .iter()
            .map(|g| (g.slot, Slot { since: Some(now), group: Some(g.clone()), ..Slot::default() }))
            .collect();
        drop(wish);
        *list = started;
        drop(list);
        *self.stream_started.lock().unwrap() = Some(now);
        Ok(count)
    }

    /// Only the operator ends a stream that is wanted: this also cancels any
    /// restart waiting or under way.
    pub fn stop_streaming(&self) {
        let mut list = self.streamers.lock().unwrap();
        *self.stream_wish.lock().unwrap() = StreamWish::default();
        let list = std::mem::take(&mut *list);
        *self.stream_started.lock().unwrap() = None;
        finish_later(list, Duration::from_secs(5));
    }

    /// Starts the restarts that are due, each on a thread of its own: an
    /// encoder takes a moment to start, and the mixer must not wait for it.
    pub(crate) fn check_reconnects(self: &Arc<Self>) {
        let due = self.stream_wish.lock().unwrap().due(Instant::now());
        for (slot, attempt) in due {
            let engine = self.clone();
            thread::spawn(move || engine.reconnect(slot, attempt));
        }
    }

    fn reconnect(&self, slot: usize, attempt: u32) {
        eprintln!("stream: reconnecting, attempt {attempt}");
        // The group it started with, not today's project.
        let group = self.stream_wish.lock().unwrap().slots.get(&slot).and_then(|s| s.group.clone());
        let opened = group
            .ok_or_else(|| "its destination is no longer set".to_string())
            .and_then(|g| self.start_group(&g));
        let mut list = self.streamers.lock().unwrap();
        let mut wish = self.stream_wish.lock().unwrap();
        // Stopped while it started: the new encoder goes with the rest.
        if !wish.wanted {
            drop((wish, list));
            if let Ok(enc) = opened {
                finish_later(vec![enc], Duration::from_secs(3));
            }
            return;
        }
        match opened {
            Ok(enc) => {
                if let Some(s) = wish.slots.get_mut(&slot) {
                    s.trying = false;
                    s.since = Some(Instant::now());
                }
                list.push(enc);
            }
            Err(e) => {
                // Mask before giving up: the slot's group holds the keys.
                let heals = !cannot_heal(&e);
                let (n, wait) = if heals { wish.lost(slot, Instant::now()) } else { (0, Duration::ZERO) };
                drop((wish, list));
                let line = mask_keys(&e, &self.stream_keys());
                if !heals {
                    self.stream_wish.lock().unwrap().give_up(slot);
                    eprintln!("stream: attempt {attempt} failed for good: {line}; giving up");
                    *self.output_error.lock().unwrap() = Some(t!("outputs.streaming_stopped", reason = line));
                    return;
                }
                eprintln!(
                    "stream: attempt {attempt} failed: {line}; next in {}s (attempt {n})",
                    wait.as_secs()
                );
                *self.output_error.lock().unwrap() =
                    Some(t!("outputs.stream_reconnecting", reason = line, secs = wait.as_secs(), n = n));
            }
        }
    }

    /// One file per live input, with the chosen sound. Returns how many.
    pub fn start_multi(&self, dir: &str, ids: &[u64], audio: AudioPick) -> Result<usize, String> {
        if self.is_multi() {
            return Ok(0);
        }
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let (inputs, cfg) = {
            let s = self.state.lock().unwrap();
            let p = &s.project;
            let picked: Vec<Input> = p.inputs.iter().filter(|i| ids.contains(&i.id)).cloned().collect();
            (picked, p.records[0].clone())
        };
        if let Some(p) = cfg.editing()
            && crate::ffmpeg::capabilities_if_known().is_some_and(|c| c.lacks_editing(p.encoder))
        {
            return Err(t!("outputs.profile_missing", n = 1, encoder = p.encoder));
        }
        let stamp = stamp();
        // Made as the first recorder is, which these files are set by.
        let made = self.made_as(&cfg.size, cfg.rate_div);
        let mut started: Vec<(u64, Encoder)> = Vec::new();
        for input in inputs {
            let safe: String =
                input.name.chars().map(|c| if c.is_alphanumeric() { c } else { '_' }).collect();
            let ext = if cfg.editing().is_some() { cfg.extension() } else { "mp4" };
            let path = std::path::Path::new(dir)
                .join(format!("{stamp}-{}-{safe}.{ext}", input.id))
                .to_string_lossy()
                .into_owned();
            let opened = Encoder::start(Spec {
                label: t!("outputs.multi_label", name = input.name),
                target: Target::File { path, split_minutes: 0 },
                codec: cfg.encoder().to_string(),
                w: made.w,
                h: made.h,
                fps: made.fps,
                every: made.every,
                kbps: cfg.video_kbps.min(20000),
                quality: cfg.quality(),
                audio_kbps: 160,
                audio,
            });
            match opened {
                Ok(e) => started.push((input.id, e)),
                Err(e) => {
                    finish_later(started.into_iter().map(|(_, e)| e).collect(), Duration::from_secs(5));
                    return Err(e);
                }
            }
        }
        let n = started.len();
        *self.multi.lock().unwrap() = started;
        Ok(n)
    }

    /// Each file ends where it was stopped, as a recording does.
    pub fn stop_multi(&self) {
        let mut ending = self.ending.lock().unwrap();
        let list = std::mem::take(&mut *self.multi.lock().unwrap());
        ending.end(list.into_iter().map(|(id, e)| (e, Some(id))), Duration::from_secs(15));
    }

    /// Ends at once what records the inputs `which` picks, those already
    /// ending included: such an input is closing, or about to be another one
    /// carrying the same number in a new project.
    pub(crate) fn stop_multi_at_once(&self, which: impl Fn(u64) -> bool) {
        let mut ending = self.ending.lock().unwrap();
        let mut multi = self.multi.lock().unwrap();
        let (gone, kept): (Vec<_>, Vec<_>) =
            std::mem::take(&mut *multi).into_iter().partition(|(i, _)| which(*i));
        *multi = kept;
        drop(multi);
        let mut list: Vec<Encoder> = gone.into_iter().map(|(_, e)| e).collect();
        list.extend(ending.list.extract_if(.., |e| e.input.is_some_and(&which)).map(|e| e.encoder));
        ending.finish(list, Duration::from_secs(15));
    }

    pub fn start_srt(&self) -> Result<usize, String> {
        if self.is_srt() {
            return Ok(0);
        }
        let cfgs = self.state.lock().unwrap().project.srt.clone();
        let mut started: Vec<(Route, Encoder)> = Vec::new();
        for (n, c) in cfgs.iter().enumerate().filter(|(_, c)| c.enabled) {
            let made = self.made_as(&c.size, c.rate_div);
            let opened = Encoder::start(Spec {
                label: format!("SRT {}", n + 1),
                target: Target::Srt(c.url.clone()),
                codec: "libx264".into(),
                w: made.w,
                h: made.h,
                fps: made.fps,
                every: made.every,
                kbps: c.kbps,
                quality: None,
                audio_kbps: 160,
                audio: c.audio,
            });
            match opened {
                Ok(e) => started.push((c.route, e)),
                Err(e) => {
                    finish_later(started.into_iter().map(|(_, e)| e).collect(), Duration::from_secs(3));
                    return Err(e);
                }
            }
        }
        let n = started.len();
        *self.srt.lock().unwrap() = started;
        Ok(n)
    }

    pub fn stop_srt(&self) {
        let list = std::mem::take(&mut *self.srt.lock().unwrap());
        finish_later(list.into_iter().map(|(_, e)| e).collect(), Duration::from_secs(3));
    }

    pub fn is_net(&self) -> bool {
        !self.net.lock().unwrap().is_empty()
    }

    /// Ticks the NDI and OMT outputs named in `value` ("NDI", "OMT" or
    /// "NDI,OMT", any case), leaving the others as they are. Nothing named
    /// changes nothing; a name that is neither is refused before anything is
    /// ticked.
    pub(crate) fn tick_net_outputs(&self, value: Option<&str>) -> Result<(), String> {
        let named = parse_net_outputs(value.unwrap_or_default())
            .ok_or_else(|| t!("functions.unreadable_value", value = value.unwrap_or_default()).to_string())?;
        let mut s = self.state.lock().unwrap();
        for net in named {
            match net {
                Net::Ndi => s.project.ndi_out.enabled = true,
                Net::Omt => s.project.omt_out.enabled = true,
            }
        }
        Ok(())
    }

    /// Which network outputs are sending now.
    pub fn net_running(&self) -> Vec<Net> {
        self.net.lock().unwrap().iter().map(|o| o.net).collect()
    }

    /// Offers the program on the network as each enabled NDI or OMT source.
    pub fn start_net(&self) -> Result<usize, String> {
        if self.is_net() {
            return Ok(0);
        }
        let (_, _, fps) = self.format();
        let wanted: Vec<(Net, NetOutCfg)> = {
            let p = &self.state.lock().unwrap().project;
            [(Net::Ndi, p.ndi_out.clone()), (Net::Omt, p.omt_out.clone())]
                .into_iter()
                .filter(|(_, c)| c.enabled)
                .collect()
        };
        if wanted.is_empty() {
            return Err(t!("outputs.net_none_ticked").into());
        }
        // A sender just stopped may still hold its name; wait for it to let go.
        net_teardowns().wait_idle(Duration::from_secs(5));
        let mut started = Vec::new();
        for (net, cfg) in wanted {
            let name = cfg.name.trim();
            let name = if name.is_empty() { "LiveCraft" } else { name };
            // On failure, those already started stop as `started` is dropped.
            started.push(NetOut::start(net, name, fps)?);
        }
        let n = started.len();
        *self.net.lock().unwrap() = started;
        Ok(n)
    }

    pub fn stop_net(&self) {
        let list = std::mem::take(&mut *self.net.lock().unwrap());
        // Each waits for its last picture to leave; the window does not.
        if list.is_empty() {
            return;
        }
        let pending = net_teardowns();
        pending.begin();
        thread::spawn(move || {
            drop(list);
            pending.end();
        });
    }

    /// An input closing ends whatever was recording it on its own.
    pub(crate) fn stop_outputs_of(&self, id: u64) {
        self.stop_multi_at_once(|i| i == id);
        for (route, _) in self.srt.lock().unwrap().iter_mut() {
            if *route == Route::Input(id) {
                *route = Route::Output;
            }
        }
    }

    /// For closing the program: waits for files to be complete.
    pub fn shutdown(&self) {
        // Streams and network senders stop at once, as when stopped by hand.
        *self.stream_wish.lock().unwrap() = StreamWish::default();
        let mut streams = std::mem::take(&mut *self.streamers.lock().unwrap());
        streams.extend(std::mem::take(&mut *self.srt.lock().unwrap()).into_iter().map(|(_, e)| e));
        let mut jobs = finish_all(streams, Duration::from_secs(15));
        drop(std::mem::take(&mut *self.net.lock().unwrap()));
        // Every file ends where it was stopped, while the loops still run to
        // bring it the picture under way. Those already ending stay to be fed
        // too, but the loops no longer hand them on: they are finished here.
        self.ending.lock().unwrap().closing = true;
        self.each_ending_encoder(Encoder::stop);
        let asked = Instant::now();
        while asked.elapsed() < END_WAIT {
            let mut all = true;
            self.each_ending_encoder(|e| all &= e.ended());
            if all {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.quit.store(true, Ordering::Relaxed);
        self.replay_stop();
        let ended = std::mem::take(&mut *self.ending.lock().unwrap());
        let mut list = std::mem::take(&mut *self.recorders.lock().unwrap());
        list.extend(ended.list.into_iter().map(|e| e.encoder));
        list.extend(std::mem::take(&mut *self.multi.lock().unwrap()).into_iter().map(|(_, e)| e));
        jobs.extend(finish_all(list, Duration::from_secs(15)));
        // Those stopped earlier and still being finished.
        jobs.extend(ended.finishing);
        for job in jobs {
            let _ = job.join();
        }
        for rt in self.rts.lock().unwrap().values() {
            rt.shutdown();
        }
    }

    /// A stream encoder ended on its own. While the stream is wanted, a restart
    /// is scheduled; returns what to tell the operator.
    fn stream_lost(&self, slot: usize, reason: &str) -> String {
        let reason = mask_keys(reason, &self.stream_keys());
        let mut wish = self.stream_wish.lock().unwrap();
        if !wish.wanted {
            return t!("outputs.streaming_stopped", reason = reason);
        }
        if cannot_heal(&reason) {
            wish.give_up(slot);
            drop(wish);
            eprintln!("stream: lost for good ({reason}); giving up");
            return t!("outputs.streaming_stopped", reason = reason);
        }
        let (n, wait) = wish.lost(slot, Instant::now());
        drop(wish);
        eprintln!("stream: lost ({reason}); reconnecting in {}s (attempt {n})", wait.as_secs());
        t!("outputs.stream_reconnecting", reason = reason, secs = wait.as_secs(), n = n)
    }

    /// Lock order: `state` comes before `recorders`, `streamers` and
    /// `stream_wish`. Code holding `state` may ask for the stream state, so
    /// `state` is never taken while one of these is held. `streamers` comes
    /// before `stream_wish`.
    pub(crate) fn check_outputs(&self) {
        let mut problem = None;
        for (slot, recording) in [(&self.recorders, true), (&self.streamers, false)] {
            let mut list = slot.lock().unwrap();
            for enc in list.iter() {
                if let Some(warning) = enc.take_warning() {
                    problem = Some(if recording {
                        t!("outputs.recording_warning", warning = warning)
                    } else {
                        t!("outputs.streaming_warning", warning = warning)
                    });
                }
            }
            if let Some(i) = list.iter().position(|e| e.failure().is_some() && e.last_words_in()) {
                let mut enc = list.remove(i);
                match try_software(&enc, true) {
                    Some((mut replacement, said)) => {
                        replacement.slot = enc.slot;
                        enc.hand_over_file();
                        // In the place of the one that ended: fed from the next picture on.
                        list.insert(i, replacement);
                        problem = Some(said);
                    }
                    None => {
                        // stream_lost takes `state` (for the keys) and `stream_wish`.
                        drop(list);
                        let reason = enc.failure().unwrap_or_default();
                        problem = Some(if recording {
                            t!("outputs.recording_stopped", reason = reason)
                        } else {
                            self.stream_lost(enc.slot, &reason)
                        });
                    }
                }
                finish_later(vec![enc], Duration::from_secs(2));
            }
        }
        // A clock must not keep running once what it times has stopped.
        if !self.is_recording() {
            *self.record_started.lock().unwrap() = None;
        }
        if !self.is_streaming() {
            *self.stream_started.lock().unwrap() = None;
        }
        let mut multi = self.multi.lock().unwrap();
        if let Some(i) = multi.iter().position(|(_, e)| e.failure().is_some() && e.last_words_in()) {
            let (id, mut enc) = multi.remove(i);
            match try_software(&enc, false) {
                Some((replacement, said)) => {
                    enc.hand_over_file();
                    multi.insert(i, (id, replacement));
                    problem = Some(said);
                }
                None => {
                    problem = Some(t!("outputs.multi_failed", reason = enc.failure().unwrap_or_default()))
                }
            }
            finish_later(vec![enc], Duration::from_secs(2));
        }
        drop(multi);
        let mut srt = self.srt.lock().unwrap();
        if let Some(i) = srt.iter().position(|(_, e)| e.failure().is_some() && e.last_words_in()) {
            let (_, enc) = srt.remove(i);
            problem = Some(t!("outputs.srt_stopped", reason = enc.failure().unwrap_or_default()));
            finish_later(vec![enc], Duration::from_secs(2));
        }
        drop(srt);
        if problem.is_some() {
            *self.output_failure.lock().unwrap() = problem.clone();
            *self.output_error.lock().unwrap() = problem;
        }
    }
}

/// What one stream encoder is made with: destinations whose settings come out
/// the same share it.
#[derive(PartialEq, Eq, Hash, Clone, Debug)]
pub(crate) struct Setup {
    pub(crate) format: Format,
    pub(crate) codec: String,
    pub(crate) kbps: u32,
    pub(crate) audio_kbps: u32,
}

/// The encoders the ready destinations need, each with the positions (in
/// `ready`) of the destinations it feeds. A destination sharing destination
/// 1's quality takes its settings, size and rate included; the others their
/// own. Settings that come out the same share an encoder, in the order the
/// first of them stands.
pub(crate) fn stream_groups(ready: &[StreamCfg], project: (usize, usize, u32)) -> Vec<(Setup, Vec<usize>)> {
    // Only what is already known: "automatic" not yet resolved stays itself,
    // and is compared as such, rather than waiting for the tries.
    stream_groups_with(ready, project, crate::hwenc::resolved_if_known_for)
}

/// `stream_groups`, with `resolve` giving the encoder a setting runs as, so
/// that "automatic" and the encoder it comes to share an encode.
pub(crate) fn stream_groups_with(
    ready: &[StreamCfg],
    project: (usize, usize, u32),
    resolve: impl Fn(&str) -> String,
) -> Vec<(Setup, Vec<usize>)> {
    let quality = |c: &StreamCfg| Setup {
        format: Format::of(project, &c.size, c.rate_div),
        codec: resolve(&c.codec),
        kbps: c.kbps,
        audio_kbps: c.audio_kbps,
    };
    let lead = ready.first().map(quality);
    outsize::group(ready.iter().enumerate().map(|(n, c)| {
        let own = if n == 0 || c.shared { lead.clone().unwrap_or_else(|| quality(c)) } else { quality(c) };
        (own, n)
    }))
}

/// An output whose hardware encoder would not start, started again with
/// libx264, and what to tell the person. `None` when the end was not the
/// encoder's, or the new one will not start either: the output then stops, as
/// any other that fails. The software one asks for no hardware, so this
/// cannot go round again.
fn try_software(ended: &Encoder, program: bool) -> Option<(Encoder, String)> {
    let (spec, reason) = ended.fallback()?;
    let (label, hardware) = (spec.label.clone(), ended.codec.clone());
    // Only the encoder's name goes to the log: the reason may carry an address.
    eprintln!("{label}: {hardware} did not start, using libx264");
    let started =
        if program { Encoder::start_program(spec, ended.takes_nv12()) } else { Encoder::start(spec) };
    let replacement = started.ok()?;
    let said = t!(
        "outputs.hardware_fallback",
        label = label,
        encoder = crate::hwenc::short_name(&hardware),
        reason = reason
    );
    Some((replacement, said))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::Args;

    #[test]
    fn a_function_value_names_the_network_outputs() {
        assert_eq!(parse_net_outputs("NDI"), Some(vec![Net::Ndi]));
        assert_eq!(parse_net_outputs("omt"), Some(vec![Net::Omt]));
        assert_eq!(parse_net_outputs("NDI,OMT"), Some(vec![Net::Ndi, Net::Omt]));
        assert_eq!(parse_net_outputs(" ndi + omt "), Some(vec![Net::Ndi, Net::Omt]));
        assert_eq!(parse_net_outputs(""), Some(vec![]), "nothing named, nothing ticked");
        assert_eq!(parse_net_outputs("NDI,SRT"), None);
        assert_eq!(parse_net_outputs("1"), None);
    }

    /// The network output starts and stops through the API, ticked by the
    /// function itself, and the XML says what is sending.
    #[test]
    fn the_network_output_starts_and_stops_through_the_api() {
        let mut project = Project::blank();
        project.ndi_out.name = format!("LiveCraft api test {}", std::process::id());
        let engine = Engine::start(project);
        // Nothing ticked and nothing named: it says what to do.
        assert!(engine.call("StartNetOutput", &Args::new()).is_err());
        // A name it does not know is refused, and ticks nothing.
        assert!(engine.call("StartNetOutput", &Args::new().value("NDI,FOO")).is_err());
        assert!(!engine.state.lock().unwrap().project.ndi_out.enabled);
        assert!(engine.xml_state().contains(r#"<netOutput ndi="False" omt="False">False</netOutput>"#));
        if crate::netvideo::Net::Ndi.available().is_err() {
            eprintln!("skipped the start: no NDI runtime on this computer");
            engine.shutdown();
            return;
        }
        engine.call("StartNetOutput", &Args::new().value("NDI")).unwrap();
        assert!(engine.state.lock().unwrap().project.ndi_out.enabled, "ticked by the function");
        assert!(!engine.state.lock().unwrap().project.omt_out.enabled, "OMT left as it was");
        assert!(engine.is_net());
        assert!(engine.xml_state().contains(r#"<netOutput ndi="True" omt="False">True</netOutput>"#));
        engine.call("StopNetOutput", &Args::new()).unwrap();
        assert!(!engine.is_net());
        assert!(engine.xml_state().contains(r#"<netOutput ndi="False" omt="False">False</netOutput>"#));
        // The toggle starts what is now ticked, then stops it.
        engine.call("StartStopNetOutput", &Args::new()).unwrap();
        assert!(engine.is_net());
        engine.call("StartStopNetOutput", &Args::new()).unwrap();
        assert!(!engine.is_net());
        engine.shutdown();
    }

    /// A recording whose encoder will not open, as h264_nvenc on a driver
    /// too old for the FFmpeg build, leaves no empty file, and its reason stays
    /// readable in the API until recording starts again.
    #[test]
    fn a_recording_whose_encoder_will_not_open_leaves_no_empty_file_and_says_why() {
        use crate::output::{Encoder, Spec, Target};
        let dir = std::env::temp_dir().join(format!("livecraft-failed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("failed.mp4");
        // libx264 refuses an odd size when it opens, after ffmpeg has made the
        // file: the same order as an NVENC driver that is too old.
        let (w, h) = (161, 91);
        let spec = Spec {
            quality: None,
            every: 1,
            label: "test".into(),
            target: Target::File { path: path.to_string_lossy().into(), split_minutes: 0 },
            codec: "libx264".into(),
            w,
            h,
            fps: 25,
            kbps: 1000,
            audio_kbps: 64,
            audio: crate::model::AudioPick::MASTER,
        };
        let engine = Engine::start(Project::blank());
        let encoder = Encoder::start(spec).unwrap();
        let picture = std::sync::Arc::new(crate::frame::Frame::new(w, h));
        let gave_up = Instant::now() + Duration::from_secs(15);
        while encoder.failure().is_none() {
            assert!(Instant::now() < gave_up, "the encoder never failed");
            let now = crate::clock::now();
            encoder.push_video(picture.clone(), now);
            encoder.push_audio(vec![0i16; 2 * 960], now);
            thread::sleep(Duration::from_millis(40));
        }
        assert!(path.exists(), "ffmpeg made the file before failing, as reported");
        engine.recorders.lock().unwrap().push(encoder);
        engine.check_outputs();
        // It is finished on its own thread, once ffmpeg has exited.
        let removed_by = Instant::now() + Duration::from_secs(10);
        while path.exists() {
            assert!(Instant::now() < removed_by, "the empty file is still there");
            thread::sleep(Duration::from_millis(50));
        }
        let said = engine.output_failure.lock().unwrap().clone().unwrap_or_default();
        assert!(said.contains("divisible by 2"), "ffmpeg's reason is kept: {said}");
        assert!(engine.output_error.lock().unwrap().is_some(), "the window is told");
        let xml = engine.xml_state();
        assert!(xml.contains("<outputError>") && xml.contains("divisible by 2"), "{xml}");
        // Starting again clears it, whatever then happens.
        let _ = engine.start_recording(&dir.to_string_lossy());
        engine.stop_recording();
        assert!(engine.output_failure.lock().unwrap().is_none());
        assert!(engine.xml_state().contains("<outputError></outputError>"));
        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stopped recording whose picture or sound never comes, as when a loop
    /// is stuck, is left to reach its end for a second, then finished padded
    /// rather than left open; closing the program waits for its file.
    #[test]
    fn a_recording_that_never_reaches_its_end_is_finished_after_a_second() {
        let engine = Engine::start(Project::blank());
        // Its process never ends by itself: finishing it waits this long.
        let patience = Duration::from_secs(2);
        let stopped = Instant::now();
        engine.ending.lock().unwrap().end([(crate::output::never_ending(), None)], patience);
        engine.finish_ended();
        assert_eq!(engine.ending.lock().unwrap().list.len(), 1, "finished before its end");
        // Both loops hand it on once the second is up.
        while !engine.ending.lock().unwrap().list.is_empty() {
            assert!(stopped.elapsed() < END_WAIT * 2, "still open after {:?}", stopped.elapsed());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(stopped.elapsed() >= END_WAIT);
        assert_eq!(engine.ending.lock().unwrap().finishing.len(), 1);
        let handed = Instant::now();
        engine.shutdown();
        let waited = handed.elapsed();
        assert!(waited >= patience - Duration::from_millis(300), "closing waited only {waited:?} for it");
    }

    fn program_spec() -> Spec {
        Spec {
            label: String::new(),
            target: Target::File {
                path: std::env::temp_dir().join("lc-pipe-test.mkv").to_string_lossy().into_owned(),
                split_minutes: 0,
            },
            codec: "libx264".into(),
            w: 640,
            h: 360,
            fps: 30,
            kbps: 1000,
            audio_kbps: 128,
            audio: AudioPick::MASTER,
            every: 1,
            quality: None,
        }
    }

    /// The tests that start a real encoder skip without ffmpeg, as on the CI runners.
    fn have_ffmpeg() -> bool {
        let found = std::process::Command::new(crate::ffmpeg::program("ffmpeg"))
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !found {
            eprintln!("ignoré : pas de ffmpeg");
        }
        found
    }

    /// Composing on the processor, the picture loop would pay for the NV12
    /// conversion that ffmpeg pays for otherwise: the pipe is RGBA then.
    #[test]
    fn an_encoder_started_while_composing_on_the_processor_gets_rgba() {
        if !have_ffmpeg() {
            return;
        }
        let enc = Encoder::start_program(program_spec(), false).unwrap();
        assert!(!enc.takes_nv12());
        enc.finish(Duration::from_secs(2));
        let enc = Encoder::start_program(program_spec(), true).unwrap();
        assert!(enc.takes_nv12());
        enc.finish(Duration::from_secs(2));
    }

    /// The pipe follows what composes the program when the encoder starts.
    #[test]
    fn the_pipe_follows_the_compositor() {
        let engine = Engine::start(Project::blank());
        for (by, card) in [
            (Compositor::Starting, false),
            (Compositor::Cpu("off".into()), false),
            (Compositor::Gpu("card".into()), true),
        ] {
            *engine.compositor.lock().unwrap() = by;
            assert_eq!(engine.composing_on_card(), card);
        }
        engine.shutdown();
    }

    /// A recording that is ending still takes NV12 made on the card.
    #[test]
    fn an_ending_nv12_encoder_still_has_nv12_made() {
        if !have_ffmpeg() {
            return;
        }
        let engine = Engine::start(Project::blank());
        assert!(engine.nv12_sizes().is_empty());
        let enc = Encoder::start_program(program_spec(), true).unwrap();
        engine.ending.lock().unwrap().end([(enc, None)], Duration::from_secs(5));
        assert_eq!(engine.nv12_sizes(), [(640, 360)]);
        engine.shutdown();
    }

    use std::process::Command;

    fn destination(size: &str, rate_div: u32, kbps: u32, shared: bool) -> StreamCfg {
        StreamCfg {
            enabled: true,
            url: "rtmp://a/live".into(),
            shared,
            kbps,
            size: size.into(),
            rate_div,
            codec: "libx264".into(),
            ..StreamCfg::default()
        }
    }

    /// Destinations whose settings come out the same share one encoder, the
    /// ones marked as sharing destination 1's included, wherever they stand.
    #[test]
    fn stream_destinations_of_the_same_settings_share_one_encoder() {
        let project = (1920, 1080, 50);
        let groups = |list: &[StreamCfg]| -> Vec<Vec<usize>> {
            stream_groups(list, project).into_iter().map(|(_, members)| members).collect()
        };
        // Marked as sharing: destination 1's size and rate go with its quality.
        let marked = [destination("720p", 2, 4000, true), destination("", 1, 9000, true)];
        assert_eq!(groups(&marked), vec![vec![0, 1]]);
        // Not marked, but the same size, rate and bitrate: still one encode.
        let alike = [destination("720p", 2, 4000, true), destination("720p", 2, 4000, false)];
        assert_eq!(groups(&alike), vec![vec![0, 1]]);
        // A destination of its own size is its own encode, and a third that
        // matches it joins it rather than the first.
        let apart = [
            destination("", 1, 6000, true),
            destination("720p", 2, 4000, false),
            destination("720p", 2, 4000, false),
            destination("720p", 1, 4000, false),
        ];
        assert_eq!(groups(&apart), vec![vec![0], vec![1, 2], vec![3]]);
        let formats: Vec<Format> =
            stream_groups(&apart, project).into_iter().map(|(q, _)| q.format).collect();
        assert_eq!(
            formats,
            vec![
                Format { w: 1920, h: 1080, fps: 50, every: 1 },
                Format { w: 1280, h: 720, fps: 25, every: 2 },
                Format { w: 1280, h: 720, fps: 50, every: 1 },
            ]
        );
    }

    /// "Automatic" that comes to libx264 shares with an explicit libx264.
    #[test]
    fn automatic_shares_an_encode_with_the_encoder_it_resolves_to() {
        let project = (1920, 1080, 50);
        let mut auto = destination("", 1, 6000, false);
        auto.codec = crate::hwenc::AUTO.into();
        let list = [destination("", 1, 6000, true), auto, destination("", 1, 6000, false)];
        let groups = |resolved: &'static str| -> Vec<Vec<usize>> {
            let said = |c: &str| if c == crate::hwenc::AUTO { resolved.to_string() } else { c.to_string() };
            stream_groups_with(&list, project, said).into_iter().map(|(_, m)| m).collect()
        };
        assert_eq!(groups("libx264"), vec![vec![0, 1, 2]]);
        assert_eq!(groups("h264_nvenc"), vec![vec![0, 2], vec![1]]);
    }

    /// Without the card an output keeps the project's size, and takes its
    /// division of the rate all the same.
    #[test]
    fn without_the_card_outputs_keep_the_projects_size_and_their_rate() {
        let mut project = Project::blank();
        (project.out_w, project.out_h, project.fps) = (1920, 1080, 50);
        let engine = Engine::start(project);
        let deadline = Instant::now() + Duration::from_secs(10);
        while *engine.compositor.lock().unwrap() == Compositor::Starting {
            assert!(Instant::now() < deadline, "the mixer never chose");
            thread::sleep(Duration::from_millis(20));
        }
        // Set at once before it is read: the mixer says its compositor only
        // when that changes.
        *engine.compositor.lock().unwrap() = Compositor::Gpu("a card".into());
        assert_eq!(engine.made_as("720p", 2), Format { w: 1280, h: 720, fps: 25, every: 2 });
        *engine.compositor.lock().unwrap() = Compositor::Cpu("no card".into());
        assert_eq!(engine.made_as("720p", 2), Format { w: 1920, h: 1080, fps: 25, every: 2 });
        assert_eq!(engine.made_as("720p", 1), Format { w: 1920, h: 1080, fps: 50, every: 1 });
        *engine.compositor.lock().unwrap() = Compositor::Starting;
        assert_eq!(engine.made_as("360p", 1), Format { w: 1920, h: 1080, fps: 50, every: 1 });
        engine.shutdown();
    }

    fn probe(path: &str) -> (usize, usize, String, u64) {
        let out = Command::new(crate::ffmpeg::program("ffprobe"))
            .args(["-v", "error", "-select_streams", "v:0", "-count_packets"])
            // The rate the stream is made at: the average also counts a
            // first picture held a little longer to start with its sound.
            .args(["-show_entries", "stream=width,height,r_frame_rate,nb_read_packets", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .expect("ffprobe");
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let f: Vec<&str> = text.split(',').collect();
        assert_eq!(f.len(), 4, "ffprobe said {text:?}");
        (f[0].parse().unwrap(), f[1].parse().unwrap(), f[2].to_string(), f[3].parse().unwrap())
    }

    /// From a 1080p50 project, a recording at the project's size and another
    /// at 720p and half the rate (what a stream at 720p/25 is made as) are
    /// fed through the real loops and come out, each at its own size and rate.
    /// A real-time encode, so left out of the plain run: the sums it rests on
    /// are checked at once in `outsize.rs` and `output.rs`.
    #[test]
    #[ignore = "needs FFmpeg and about 6 s"]
    fn outputs_come_out_at_their_own_sizes_and_rates() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-own-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut project = Project::blank();
        (project.out_w, project.out_h, project.fps) = (1920, 1080, 50);
        for (n, (size, div)) in [("", 1), ("720p", 2)].into_iter().enumerate() {
            let r = &mut project.records[n];
            (r.enabled, r.codec, r.video_kbps) = (true, "libx264".into(), 3000);
            (r.size, r.rate_div, r.folder) = (size.into(), div, dir.to_string_lossy().into_owned());
        }
        let engine = Engine::start(project);
        // Its own size is made on the card; without one it is the project's.
        let deadline = Instant::now() + Duration::from_secs(10);
        while *engine.compositor.lock().unwrap() == Compositor::Starting {
            assert!(Instant::now() < deadline, "the mixer never chose");
            thread::sleep(Duration::from_millis(20));
        }
        let small_size = match *engine.compositor.lock().unwrap() {
            Compositor::Gpu(_) => (1280, 720),
            _ => (1920, 1080),
        };
        let first = engine.start_recording(&dir.to_string_lossy()).expect("recording starts");
        thread::sleep(Duration::from_secs(6));
        // What LiveCraft handed to each encoder: pushes taken into its queue
        // and those refused for a full one. Both count the pictures its loop
        // gave it, whatever the encoder's speed.
        let handed: Vec<u64> = engine
            .recorders
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.sent.load(Ordering::Relaxed) + e.dropped.load(Ordering::Relaxed))
            .collect();
        engine.shutdown();
        let second = first.replace("-1.mp4", "-2.mp4");
        let (full, small) = (probe(&first), probe(&second));
        assert_eq!((full.0, full.1, full.2.as_str()), (1920, 1080, "50/1"), "{full:?}");
        assert_eq!((small.0, small.1, small.2.as_str()), (small_size.0, small_size.1, "25/1"), "{small:?}");
        // Dropping evenly: of the ticks fed, the 25 fps output took every
        // second one. The two counts are read a moment apart, so a tick or
        // two may fall between them.
        assert_eq!(handed.len(), 2);
        assert!(handed[0] >= 50 * 4, "{} pictures handed in about 6 s at 50", handed[0]);
        let ratio = handed[0] as f64 / handed[1] as f64;
        assert!((1.95..2.05).contains(&ratio), "handed {} and {}", handed[0], handed[1]);
        // Load-proof: both files have pictures, and the 25 fps one is no
        // longer than what it was handed, give or take the second of repeats
        // that fills a stall. Not the encoder's speed.
        assert!(full.3 > 0 && small.3 > 0, "{} and {} pictures in the files", full.3, small.3);
        assert!(small.3 <= handed[1] + 25, "{} pictures in the file, {} handed", small.3, handed[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    #[test]
    fn restarts_wait_2_then_5_then_10_seconds_for_ever() {
        let secs: Vec<u64> = (1..=6).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, [2, 5, 10, 10, 10, 10]);
        assert_eq!(backoff(0), backoff(1), "no restart numbered 0");
        assert_eq!(backoff(u32::MAX).as_secs(), 10);
    }

    fn wished(slots: usize) -> StreamWish {
        let mut w = StreamWish { wanted: true, ..Default::default() };
        for n in 0..slots {
            w.slots.insert(n, Slot { since: Some(Instant::now()), ..Slot::default() });
        }
        w
    }

    #[test]
    fn a_lost_stream_is_retried_on_the_schedule_until_it_holds() {
        let mut w = wished(1);
        assert_eq!(w.state(), StreamState::Streaming);
        let t0 = Instant::now();
        let (n, wait) = w.lost(0, t0);
        assert_eq!((n, wait.as_secs()), (1, 2));
        assert_eq!(w.state(), StreamState::Reconnecting(1));
        assert!(w.due(t0 + Duration::from_millis(1900)).is_empty(), "not before the wait is over");
        assert_eq!(w.due(t0 + Duration::from_secs(2)), [(0, 1)]);
        assert!(w.due(t0 + Duration::from_secs(60)).is_empty(), "being tried, not tried twice");
        assert_eq!(w.state(), StreamState::Reconnecting(1));
        // The attempt starts an encoder that dies at once: the next wait is longer.
        w.slots.get_mut(&0).unwrap().trying = false;
        w.slots.get_mut(&0).unwrap().since = Some(t0 + Duration::from_secs(2));
        let (n, wait) = w.lost(0, t0 + Duration::from_secs(3));
        assert_eq!((n, wait.as_secs()), (2, 5));
        let (n, wait) = w.lost(0, t0 + Duration::from_secs(9));
        assert_eq!((n, wait.as_secs()), (3, 10));
        let (n, wait) = w.lost(0, t0 + Duration::from_secs(20));
        assert_eq!((n, wait.as_secs()), (4, 10));
    }

    #[test]
    fn a_connection_that_held_starts_the_waits_again() {
        let mut w = wished(1);
        let t0 = Instant::now();
        w.slots.get_mut(&0).unwrap().attempt = 5;
        w.slots.get_mut(&0).unwrap().since = Some(t0);
        let (n, wait) = w.lost(0, t0 + STABLE);
        assert_eq!((n, wait.as_secs()), (1, 2));
        w.slots.get_mut(&0).unwrap().since = Some(t0);
        let (n, _) = w.lost(0, t0 + STABLE - Duration::from_secs(1));
        assert_eq!(n, 2, "not held long enough");
    }

    #[test]
    fn stopping_clears_the_wish_and_nothing_is_due() {
        let mut w = wished(2);
        let t0 = Instant::now();
        w.lost(1, t0);
        assert_eq!(w.state(), StreamState::Reconnecting(1));
        w = StreamWish::default();
        assert_eq!(w.state(), StreamState::Off);
        assert!(w.due(t0 + Duration::from_secs(99)).is_empty());
    }

    #[test]
    fn one_group_down_is_enough_to_show_reconnecting() {
        let mut w = wished(2);
        w.lost(1, Instant::now());
        assert_eq!(w.state(), StreamState::Reconnecting(1));
    }

    #[test]
    fn the_api_keeps_streaming_true_while_wanted() {
        assert_eq!(
            StreamState::Reconnecting(3).xml(),
            "<streaming>True</streaming><streamingState>reconnecting</streamingState>\
             <streamingAttempt>3</streamingAttempt>"
        );
        assert!(
            StreamState::Streaming.xml().starts_with("<streaming>True</streaming><streamingState>streaming<")
        );
        assert!(StreamState::Off.xml().starts_with("<streaming>False</streaming><streamingState>off<"));
    }

    #[test]
    fn keys_and_addresses_are_hidden_in_what_is_logged() {
        let keys = vec!["sekrit".to_string(), String::new()];
        let said = mask_keys("tcp://x failed for sekrit", &keys);
        assert_eq!(said, "tcp://x failed for ••••");
        let said = mask_keys("rtmp://live.example.com/app/abc123?token=9: Connection refused", &[]);
        assert!(!said.contains("abc123") && said.contains("rtmp://live.example.com/app/"), "{said}");
        let plain = "rtmp://127.0.0.1:1935/live";
        assert_eq!(mask_keys(plain, &[]), plain, "no key in it");
    }

    #[test]
    fn the_xml_state_of_an_engine_follows_the_wish() {
        let engine = Engine::start(Project::blank());
        assert!(
            engine.xml_state().contains("<streaming>False</streaming><streamingState>off</streamingState>")
        );
        engine.stream_wish.lock().unwrap().wanted = true;
        engine
            .stream_wish
            .lock()
            .unwrap()
            .slots
            .insert(0, Slot { attempt: 2, trying: true, ..Slot::default() });
        let x = engine.xml_state();
        assert!(
            x.contains("<streaming>True</streaming><streamingState>reconnecting</streamingState>"),
            "{x}"
        );
        assert!(x.contains("<streamingAttempt>2</streamingAttempt>"));
        assert_eq!(top_level(&x, "streaming").as_deref(), Some("True"), "{x}");
        engine.stop_streaming();
        assert!(!engine.is_streaming());
        assert_eq!(top_level(&engine.xml_state(), "streaming").as_deref(), Some("False"));
        engine.shutdown();
    }

    /// The text of the first element called `name` directly inside the root,
    /// as a controller reading the API sees it. `None` if it holds elements.
    fn top_level(xml: &str, name: &str) -> Option<String> {
        let mut depth = 0usize;
        let mut rest = xml;
        while let Some(at) = rest.find('<') {
            let end = rest[at..].find('>')? + at;
            let tag = &rest[at + 1..end];
            let after = &rest[end + 1..];
            if tag.starts_with('/') {
                depth -= 1;
            } else if !tag.ends_with('/') {
                depth += 1;
                let tag_name = tag.split_whitespace().next().unwrap_or("");
                if depth == 2 && tag_name == name {
                    let text_end = after.find('<')?;
                    let close = format!("</{name}>");
                    return after[text_end..].starts_with(&close).then(|| after[..text_end].to_string());
                }
            }
            rest = after;
        }
        None
    }

    fn dest(n: u32, own_quality: bool) -> StreamCfg {
        StreamCfg {
            enabled: true,
            url: format!("rtmp://host{n}.example.com/app"),
            key: format!("key{n}"),
            shared: !own_quality,
            kbps: 1000 * n,
            ..StreamCfg::default()
        }
    }

    /// The first destinations of the project; the others are unticked.
    fn set_streams<const N: usize>(engine: &Engine, list: [StreamCfg; N]) {
        let mut s = engine.state.lock().unwrap();
        s.project.streams.iter_mut().for_each(|d| *d = StreamCfg::default());
        for (slot, cfg) in list.into_iter().enumerate() {
            s.project.streams[slot] = cfg;
        }
    }

    /// Notes the running groups in the wish, as `start_streaming` does.
    fn running(engine: &Engine) {
        let (groups, _) = engine.stream_plan().unwrap();
        let mut wish = engine.stream_wish.lock().unwrap();
        wish.wanted = true;
        wish.slots = groups
            .into_iter()
            .map(|g| (g.slot, Slot { since: Some(Instant::now()), group: Some(g), ..Slot::default() }))
            .collect();
    }

    fn restarted(engine: &Engine, slot: usize) -> Option<(Vec<String>, u32)> {
        let wish = engine.stream_wish.lock().unwrap();
        wish.slots.get(&slot).and_then(|s| s.group.as_ref()).map(|g| (g.urls.clone(), g.kbps))
    }

    #[test]
    fn a_restart_uses_the_destination_it_started_with_when_another_is_unticked() {
        let engine = Engine::start(Project::blank());
        set_streams(&engine, [dest(1, false), dest(2, true), dest(3, true)]);
        running(&engine);
        let before = restarted(&engine, 2).unwrap();
        assert_eq!(before, (vec!["rtmp://host3.example.com/app/key3".to_string()], 3000));
        // The operator unticks destination 2 mid-show: today's slot 2 is gone.
        engine.state.lock().unwrap().project.streams[1].enabled = false;
        assert!(engine.stream_plan().unwrap().0.iter().all(|g| g.slot != 2));
        assert_eq!(restarted(&engine, 2), Some(before), "destination 3 restarts as itself");
        engine.shutdown();
    }

    #[test]
    fn a_restart_uses_the_destination_it_started_with_when_they_are_reordered_or_edited() {
        let engine = Engine::start(Project::blank());
        set_streams(&engine, [dest(1, false), dest(2, true), dest(3, true)]);
        running(&engine);
        let second = restarted(&engine, 1).unwrap();
        let third = restarted(&engine, 2).unwrap();
        {
            let mut s = engine.state.lock().unwrap();
            s.project.streams.swap(1, 2);
            s.project.streams[1].kbps = 9;
            s.project.streams[1].key = "newkey".into();
        }
        assert_eq!(restarted(&engine, 1), Some(second));
        assert_eq!(restarted(&engine, 2), Some(third));
        // The key it runs with is still hidden, and the new one too.
        let keys = engine.stream_keys();
        assert!(keys.contains(&"key2".to_string()) && keys.contains(&"newkey".to_string()));
        engine.shutdown();
    }

    #[test]
    fn a_shared_group_restarts_with_all_its_destinations() {
        let engine = Engine::start(Project::blank());
        set_streams(&engine, [dest(1, false), dest(2, false)]);
        running(&engine);
        engine.state.lock().unwrap().project.streams[1].enabled = false;
        let (urls, kbps) = restarted(&engine, 0).unwrap();
        assert_eq!(urls.len(), 2);
        assert_eq!(kbps, 1000);
        engine.shutdown();
    }

    #[test]
    fn errors_that_cannot_heal_are_told_from_those_that_can() {
        for gone in [
            "rtmp://x/live/k: Protocol not found",
            "Unable to parse URL",
            "rtmp://x/live: Server returned 403 Forbidden (access denied)",
            "Server returned 401 Unauthorized",
            "rtmp://x/live: Permission denied",
            "Invalid argument",
            "No such file or directory",
            "Unknown encoder 'libx999'",
        ] {
            assert!(cannot_heal(gone), "{gone}");
        }
        for heals in [
            "rtmp://x/live/k: Connection refused",
            "Error number -138 occurred",
            "Connection reset by peer",
            "Connection timed out",
            "av_interleaved_write_frame(): Broken pipe",
            "No route to host: network is unreachable",
            "Server returned 503 Service Unavailable",
            "Server returned 429 Too Many Requests",
            "something nobody has seen before",
            "",
        ] {
            assert!(!cannot_heal(heals), "{heals}");
        }
        // A refusal said with a network word in it is still the network's.
        assert!(!cannot_heal("Server returned 4xx: Connection reset"));
    }

    #[test]
    fn giving_up_on_the_last_group_ends_the_wish_and_on_one_of_two_keeps_the_other() {
        let mut w = wished(2);
        w.give_up(1);
        assert!(w.wanted);
        assert_eq!(w.state(), StreamState::Streaming);
        assert!(w.due(Instant::now() + Duration::from_secs(60)).is_empty());
        w.give_up(0);
        assert!(!w.wanted);
        assert_eq!(w.state(), StreamState::Off);
    }

    #[test]
    fn a_stream_that_is_lost_for_good_is_not_retried() {
        let engine = Engine::start(Project::blank());
        set_streams(&engine, [dest(1, false)]);
        running(&engine);
        let said = engine.stream_lost(0, "rtmp://host1.example.com/app/key1: Server returned 403 Forbidden");
        assert!(said.contains("Server returned 403") && !said.contains("key1"), "{said}");
        assert_eq!(engine.stream_state(), StreamState::Off);
        assert!(!engine.is_streaming());
        engine.shutdown();
        // A network loss is retried as before.
        let engine = Engine::start(Project::blank());
        set_streams(&engine, [dest(1, false)]);
        running(&engine);
        engine.stream_lost(0, "Connection refused");
        assert_eq!(engine.stream_state(), StreamState::Reconnecting(1));
        engine.shutdown();
    }
    /// A receiver for one publisher, as a streaming service would be. `None`
    /// when ffmpeg cannot be run, so that the test is skipped.
    fn receiver(port: u16, out: &std::path::Path) -> Option<Child> {
        Command::new("ffmpeg")
            .args(["-y", "-v", "warning", "-listen", "1", "-i"])
            .arg(format!("rtmp://127.0.0.1:{port}/live/test"))
            .args(["-c", "copy", "-flush_packets", "1", "-f", "flv"])
            .arg(out)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .ok()
    }

    /// A receiver on a port nothing else holds. A port picked by binding and
    /// letting go can be taken by another test before ffmpeg binds it, so a
    /// receiver that exits at once is tried again on another port.
    fn receiver_on_free_port(out: &std::path::Path) -> Option<(Child, u16)> {
        for _ in 0..5 {
            let port = std::net::TcpListener::bind("127.0.0.1:0").ok()?.local_addr().ok()?.port();
            let mut rx = receiver(port, out)?;
            thread::sleep(Duration::from_millis(500));
            if rx.try_wait().ok()?.is_none() {
                return Some((rx, port));
            }
        }
        None
    }

    /// What is known of a stream that has not arrived, for the failure message.
    fn report(engine: &Engine, file: &std::path::Path) -> String {
        let fed: Vec<(u64, u64)> = {
            let list = engine.streamers.lock().unwrap();
            list.iter()
                .map(|e| (e.sent.load(Ordering::Relaxed), e.audio_sent.load(Ordering::Relaxed)))
                .collect()
        };
        let error = engine.output_error.lock().unwrap().clone();
        let ticks = engine.stats.ticks_per_sec.load(Ordering::Relaxed);
        format!("{} bytes, {:?}, {error:?}, {ticks} ticks/s, fed {fed:?}", size(file), engine.stream_state())
    }

    fn size(p: &std::path::Path) -> u64 {
        std::fs::metadata(p).map_or(0, |m| m.len())
    }

    fn wait_for(limit: Duration, mut done: impl FnMut() -> bool) -> Option<Duration> {
        let t = Instant::now();
        while t.elapsed() < limit {
            if done() {
                return Some(t.elapsed());
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn streaming_engine(port: u16) -> Arc<Engine> {
        let engine = Engine::start(Project::blank());
        let cfg = StreamCfg {
            enabled: true,
            url: format!("rtmp://127.0.0.1:{port}/live"),
            key: "test".into(),
            kbps: 1000,
            ..StreamCfg::default()
        };
        engine.state.lock().unwrap().project.streams[0] = cfg;
        engine
    }

    /// The receiver is killed and comes back 5 s later: the stream is
    /// published again by itself, and stays wanted throughout.
    /// Run with `cargo test reconnect_tests -- --ignored`.
    #[test]
    #[ignore = "needs FFmpeg and about 15 s"]
    fn a_dropped_stream_republishes_when_the_receiver_returns() {
        let dir = std::env::temp_dir().join(format!("livecraft-reconnect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, second) = (dir.join("first.flv"), dir.join("second.flv"));
        let Some((mut rx, port)) = receiver_on_free_port(&first) else {
            eprintln!("skipped: ffmpeg cannot be run or has no free port");
            return;
        };
        let engine = streaming_engine(port);
        engine.start_streaming().expect("starts");
        let got = wait_for(Duration::from_secs(20), || size(&first) > 20_000);
        assert!(got.is_some(), "never published: {}", report(&engine, &first));
        assert_eq!(engine.stream_state(), StreamState::Streaming);

        rx.kill().unwrap();
        let _ = rx.wait();
        let killed = Instant::now();
        let mut seen_reconnecting = false;
        let mut always_wanted = true;
        while killed.elapsed() < Duration::from_secs(5) {
            always_wanted &= engine.is_streaming();
            seen_reconnecting |= matches!(engine.stream_state(), StreamState::Reconnecting(_));
            thread::sleep(Duration::from_millis(100));
        }
        assert!(seen_reconnecting, "never showed reconnecting");
        assert!(engine.xml_state().contains("<streaming>True</streaming><streamingState>reconnecting"));
        let mut rx2 = receiver(port, &second).expect("ffmpeg ran a moment ago");
        let took = wait_for(Duration::from_secs(40), || {
            always_wanted &= engine.is_streaming();
            size(&second) > 20_000
        });
        let took = took.expect("not republished within 40 s");
        eprintln!("republished {:.1} s after the receiver returned", took.as_secs_f64());
        // A restart just refused waits its 5 s, or the 10 s of a third try, before the
        // next one; then the encoder takes a few seconds to start and publish.
        assert!(took < Duration::from_secs(20), "took {took:?}");
        assert!(always_wanted, "streaming was not wanted at some point");
        assert!(
            wait_for(Duration::from_secs(10), || engine.stream_state() == StreamState::Streaming).is_some()
        );
        engine.stop_streaming();
        assert_eq!(engine.stream_state(), StreamState::Off);
        engine.shutdown();
        let _ = rx2.kill();
        let _ = rx2.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs FFmpeg and about 15 s"]
    fn stopping_during_a_reconnect_cancels_it() {
        let dir = std::env::temp_dir().join(format!("livecraft-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, second) = (dir.join("first.flv"), dir.join("second.flv"));
        let Some((mut rx, port)) = receiver_on_free_port(&first) else {
            eprintln!("skipped: ffmpeg cannot be run or has no free port");
            return;
        };
        let engine = streaming_engine(port);
        engine.start_streaming().expect("starts");
        let got = wait_for(Duration::from_secs(20), || size(&first) > 20_000);
        assert!(got.is_some(), "never published: {}", report(&engine, &first));
        rx.kill().unwrap();
        let _ = rx.wait();
        assert!(
            wait_for(Duration::from_secs(10), || matches!(
                engine.stream_state(),
                StreamState::Reconnecting(_)
            ))
            .is_some()
        );
        engine.stop_streaming();
        assert_eq!(engine.stream_state(), StreamState::Off);
        assert!(!engine.is_streaming());
        assert!(!engine.xml_state().contains("<streaming>True"));
        // A receiver is back well within the longest wait: nothing comes.
        let mut rx2 = receiver(port, &second).expect("ffmpeg ran a moment ago");
        thread::sleep(Duration::from_secs(9));
        assert_eq!(size(&second), 0, "it published after being stopped");
        assert!(engine.streamers.lock().unwrap().is_empty());
        assert_eq!(engine.stream_state(), StreamState::Off);
        engine.shutdown();
        let _ = rx2.kill();
        let _ = rx2.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

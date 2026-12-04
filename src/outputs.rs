//! Starting and stopping recordings, streams and the other outputs. Starting
//! something already running does nothing; a start that fails part way closes
//! what it had opened; a stop never makes the window wait.

use crate::engine::Engine;
use crate::model::*;
use crate::netvideo::{Net, NetOut};
use crate::output::{Encoder, Spec, Target};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Finishes encoders side by side, so several cost one wait, not the sum.
fn finish_all(list: Vec<Encoder>, patience: Duration) -> Vec<thread::JoinHandle<bool>> {
    list.into_iter().map(|e| thread::spawn(move || e.finish(patience))).collect()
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

    pub fn is_replay(&self) -> bool {
        self.replay.lock().unwrap().started.is_some()
    }

    /// Starts every enabled recorder. Returns where the first one writes.
    pub fn start_recording(&self, fallback_dir: &str) -> Result<String, String> {
        if self.is_recording() {
            return Ok(String::new());
        }
        let (w, h, fps) = self.format();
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
            let path = std::path::Path::new(dir)
                .join(format!("{stamp}-{}.{}", n + 1, cfg.extension()))
                .to_string_lossy()
                .into_owned();
            let opened = std::fs::create_dir_all(dir).map_err(|e| e.to_string()).and_then(|()| {
                Encoder::start(Spec {
                    label: t!("outputs.recording_n", n = n + 1),
                    target: Target::File { path: path.clone(), split_minutes: cfg.split_minutes },
                    codec: cfg.encoder().to_string(),
                    w,
                    h,
                    fps,
                    kbps: cfg.video_kbps,
                    audio_kbps: cfg.audio_kbps,
                    audio: cfg.audio,
                })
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

    /// The encoders the stream needs: destinations sharing destination 1's
    /// quality go through one, each other through its own. Also how many
    /// destinations are ticked.
    fn stream_groups(&self) -> Result<(Vec<Group>, usize), String> {
        let cfgs = self.state.lock().unwrap().project.streams.clone();
        let address = |c: &StreamCfg| {
            let base = c.url.trim().trim_end_matches('/');
            let key = c.key.trim();
            if key.is_empty() { base.to_string() } else { format!("{base}/{key}") }
        };
        let ready: Vec<&StreamCfg> =
            cfgs.iter().filter(|c| c.enabled && c.url.trim().len() > "rtmp://".len()).collect();
        let Some(lead) = ready.first() else {
            return Err(t!("outputs.no_stream_address").into());
        };
        let shared: Vec<&StreamCfg> =
            ready.iter().enumerate().filter(|(n, c)| *n == 0 || c.shared).map(|(_, c)| *c).collect();
        let group = |slot: usize, label: String, of: &[&StreamCfg], c: &StreamCfg| Group {
            slot,
            label,
            urls: of.iter().map(|d| address(d)).collect(),
            codec: c.codec.clone(),
            kbps: c.kbps,
            audio_kbps: c.audio_kbps,
            keys: of.iter().map(|d| d.key.trim().to_string()).collect(),
        };
        let label = t!("outputs.streaming_shared", count = shared.len());
        let mut groups = vec![group(0, label, &shared, lead)];
        for (n, c) in ready.iter().enumerate().filter(|(n, c)| *n > 0 && !c.shared) {
            groups.push(group(n, t!("outputs.streaming_n", n = n + 1), &[*c], c));
        }
        Ok((groups, ready.len()))
    }

    /// A fresh encoder for one group, started as for a normal start.
    fn start_group(&self, g: &Group) -> Result<Encoder, String> {
        let (w, h, fps) = self.format();
        let mut enc = Encoder::start(Spec {
            label: g.label.clone(),
            target: Target::Rtmp(g.urls.clone()),
            codec: g.codec.clone(),
            w,
            h,
            fps,
            kbps: g.kbps,
            audio_kbps: g.audio_kbps,
            audio: AudioPick::MASTER,
        })?;
        enc.slot = g.slot;
        Ok(enc)
    }

    pub fn start_streaming(&self) -> Result<usize, String> {
        if self.is_streaming() {
            return Ok(0);
        }
        let (groups, count) = self.stream_groups()?;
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
        let (w, h, fps) = self.format();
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
                w,
                h,
                fps,
                kbps: cfg.video_kbps.min(20000),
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
        let (w, h, fps) = self.format();
        let cfgs = self.state.lock().unwrap().project.srt.clone();
        let mut started: Vec<(Route, Encoder)> = Vec::new();
        for (n, c) in cfgs.iter().enumerate().filter(|(_, c)| c.enabled) {
            let opened = Encoder::start(Spec {
                label: format!("SRT {}", n + 1),
                target: Target::Srt(c.url.clone()),
                codec: "libx264".into(),
                w,
                h,
                fps,
                kbps: c.kbps,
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
            if let Some(i) = list.iter().position(|e| e.failure().is_some()) {
                let enc = list.remove(i);
                // stream_lost takes `state` (for the keys) and `stream_wish`.
                drop(list);
                let reason = enc.failure().unwrap_or_default();
                problem = Some(if recording {
                    t!("outputs.recording_stopped", reason = reason)
                } else {
                    self.stream_lost(enc.slot, &reason)
                });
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
        if let Some(i) = multi.iter().position(|(_, e)| e.failure().is_some()) {
            let (_, enc) = multi.remove(i);
            problem = Some(t!("outputs.multi_failed", reason = enc.failure().unwrap_or_default()));
            finish_later(vec![enc], Duration::from_secs(2));
        }
        drop(multi);
        let mut srt = self.srt.lock().unwrap();
        if let Some(i) = srt.iter().position(|(_, e)| e.failure().is_some()) {
            let (_, enc) = srt.remove(i);
            problem = Some(t!("outputs.srt_stopped", reason = enc.failure().unwrap_or_default()));
            finish_later(vec![enc], Duration::from_secs(2));
        }
        drop(srt);
        if problem.is_some() {
            *self.output_error.lock().unwrap() = problem;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let (groups, _) = engine.stream_groups().unwrap();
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
        assert!(engine.stream_groups().unwrap().0.iter().all(|g| g.slot != 2));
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

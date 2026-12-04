//! Starting and stopping recordings, streams and the other outputs. Starting
//! something already running does nothing; a start that fails part way closes
//! what it had opened; a stop never makes the window wait.

use crate::engine::{Compositor, Engine};
use crate::model::*;
use crate::netvideo::{Net, NetOut};
use crate::output::{Encoder, Spec, Target};
use crate::outsize::{self, Format};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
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

impl Engine {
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

    pub fn is_streaming(&self) -> bool {
        !self.streamers.lock().unwrap().is_empty()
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

    /// Destinations of the same quality go through one encoder: those marked
    /// as sharing destination 1's, and any others whose own settings (size,
    /// rate, encoder, bitrates) come out the same.
    pub fn start_streaming(&self) -> Result<usize, String> {
        if self.is_streaming() {
            return Ok(0);
        }
        let on_card = self.composing_on_card();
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
        let count = ready.len();
        let wanted: Vec<StreamCfg> = ready
            .iter()
            .map(|c| StreamCfg { size: self.size_here(&c.size).to_string(), ..(*c).clone() })
            .collect();
        let groups = stream_groups(&wanted, self.format());
        let mut started: Vec<Encoder> = Vec::new();
        for (quality, members) in groups {
            let urls: Vec<String> = members.iter().map(|n| address(ready[*n])).collect();
            let label = if members.len() > 1 || members[0] == 0 {
                t!("outputs.streaming_shared", count = urls.len())
            } else {
                t!("outputs.streaming_n", n = members[0] + 1)
            };
            let opened = Encoder::start_program(
                Spec {
                    label,
                    target: Target::Rtmp(urls),
                    codec: quality.codec,
                    w: quality.format.w,
                    h: quality.format.h,
                    fps: quality.format.fps,
                    every: quality.format.every,
                    kbps: quality.kbps,
                    audio_kbps: quality.audio_kbps,
                    audio: AudioPick::MASTER,
                },
                on_card,
            );
            match opened {
                Ok(e) => started.push(e),
                Err(e) => {
                    finish_later(started, Duration::from_secs(3));
                    return Err(e);
                }
            }
        }
        *self.streamers.lock().unwrap() = started;
        *self.stream_started.lock().unwrap() = Some(Instant::now());
        Ok(count)
    }

    pub fn stop_streaming(&self) {
        let list = std::mem::take(&mut *self.streamers.lock().unwrap());
        *self.stream_started.lock().unwrap() = None;
        finish_later(list, Duration::from_secs(5));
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
                let enc = list.remove(i);
                match try_software(&enc, true) {
                    Some((replacement, said)) => {
                        // In the place of the one that ended: fed from the next picture on.
                        list.insert(i, replacement);
                        problem = Some(said);
                    }
                    None => {
                        let reason = enc.failure().unwrap_or_default();
                        problem = Some(if recording {
                            t!("outputs.recording_stopped", reason = reason)
                        } else {
                            t!("outputs.streaming_stopped", reason = reason)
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
            let (id, enc) = multi.remove(i);
            match try_software(&enc, false) {
                Some((replacement, said)) => {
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
            *self.output_error.lock().unwrap() = problem;
        }
    }
}

/// Starts `spec` in place of an encoder that ended. A program output keeps
/// the choice the ended one made about NV12 (`on_card`): the mixer makes NV12
/// only while some encoder takes it, and which pictures it makes was decided
/// when the first one started.
fn start_again(spec: Spec, program: bool, on_card: bool) -> Result<Encoder, String> {
    if program { Encoder::start_program(spec, on_card) } else { Encoder::start(spec) }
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
    let started = start_again(spec, program, ended.takes_nv12());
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
            every: 1,
            kbps: 1000,
            audio_kbps: 128,
            audio: AudioPick::MASTER,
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

    /// An output started again in software keeps the pipe the ended one had.
    #[test]
    fn a_restarted_program_output_keeps_its_pipe() {
        if !have_ffmpeg() {
            return;
        }
        for card in [true, false] {
            let enc = start_again(program_spec(), true, card).unwrap();
            assert_eq!(enc.takes_nv12(), card);
            enc.finish(Duration::from_secs(2));
        }
        let enc = start_again(program_spec(), false, true).unwrap();
        assert!(!enc.takes_nv12(), "only the program's own outputs take NV12");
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
        assert_eq!(engine.nv12_sizes(), vec![(640, 360)]);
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

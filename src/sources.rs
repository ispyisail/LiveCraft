//! Live inputs. Each runs on its own thread and publishes its latest frame;
//! nothing waits on a slow source. Files, cameras, the screen and microphones
//! are decoded by an ffmpeg process that already scales to the output size.

use crate::decode::{self, Hardware};
use crate::frame::Frame;
use crate::model::{Input, Kind, ListItem, TitleObject, TitleStyle};
use crate::netvideo::{self, Net};
use crate::titles::{self, Stroke};
use crate::{playback, text};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const AUDIO_RATE: usize = 48_000;
pub(crate) fn ffmpeg_missing() -> &'static str {
    t!("sources.ffmpeg_missing")
}

/// Bounded queue of interleaved stereo samples.
pub struct Ring {
    q: Mutex<VecDeque<f32>>,
    cap: usize,
}

impl Ring {
    pub fn new(seconds: f32) -> Self {
        let cap = (AUDIO_RATE as f32 * 2.0 * seconds) as usize;
        Self { q: Mutex::new(VecDeque::with_capacity(cap)), cap }
    }

    pub fn room(&self) -> usize {
        self.cap.saturating_sub(self.q.lock().unwrap().len())
    }

    pub fn len(&self) -> usize {
        self.q.lock().unwrap().len()
    }

    /// Stereo frames waiting to be pulled.
    pub fn queued(&self) -> usize {
        self.q.lock().unwrap().len() / 2
    }

    /// Throws away up to `frames` of the oldest stereo frames.
    pub fn discard(&self, frames: usize) {
        let mut q = self.q.lock().unwrap();
        let n = (frames * 2).min(q.len());
        q.drain(..n);
    }

    /// Adds samples, dropping the oldest if the reader fell behind.
    pub fn push(&self, s: &[f32]) {
        let mut q = self.q.lock().unwrap();
        q.extend(s.iter().copied());
        let extra = q.len().saturating_sub(self.cap);
        q.drain(..extra);
    }

    /// Fills `out`, padding with silence on underrun.
    pub fn pull(&self, out: &mut [f32]) {
        let mut q = self.q.lock().unwrap();
        for v in out.iter_mut() {
            *v = q.pop_front().unwrap_or(0.0);
        }
    }

    pub fn clear(&self) {
        self.q.lock().unwrap().clear();
    }

    pub fn is_empty(&self) -> bool {
        self.q.lock().unwrap().is_empty()
    }
}

/// A replay clip to play, set by the engine and read by the Replay input.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplayPlay {
    /// One per camera shown, up to four.
    pub clips: Vec<ReplayClip>,
    /// Seconds of the show from the first picture to the out mark.
    pub span_s: f64,
    pub speed: f32,
}

/// Part of one recording, and when each of its pictures was taken.
#[derive(Clone, Debug, PartialEq)]
pub struct ReplayClip {
    pub file: String,
    /// Where reading starts and stops, in seconds from the file's first picture.
    pub from_s: f64,
    pub to_s: f64,
    /// When each picture read was taken, in seconds from the start of the
    /// moment. Empty when the recording kept no log: pictures then follow at
    /// the frame rate, as they did in the file.
    pub times: Vec<f64>,
}

impl ReplayClip {
    /// When picture `n` of the clip is due, or None past its last one.
    pub fn due(&self, n: usize, fps: u32) -> Option<f64> {
        if self.times.is_empty() { Some(n as f64 / fps.max(1) as f64) } else { self.times.get(n).copied() }
    }
}

/// Running state of one input, shared with the mixer and the UI.
pub struct InputRt {
    pub frame: Mutex<Option<Arc<Frame>>>,
    pub seq: AtomicU64,
    pub stop: AtomicBool,
    pub status: Mutex<Option<String>>,
    pub playing: AtomicBool,
    pub pos_ms: AtomicU64,
    pub dur_ms: AtomicU64,
    pub seek_ms: AtomicI64,
    /// Asks a List, Photos or PowerPoint input to jump to an item.
    pub select: AtomicI64,
    pub item: AtomicU64,
    pub items: AtomicU64,
    /// On air, in preview or going to an output. A source nobody is watching
    /// only has its card to feed, and can do far less.
    pub showing: AtomicBool,
    /// Where playback stops short of the end of the file; 0 is the end.
    pub end_ms: AtomicU64,
    /// Counts each time playback or a countdown reached its end.
    pub completions: AtomicU64,
    pub audio: Option<Arc<Ring>>,
    pub peak: AtomicU32,
    pub replay: Mutex<Option<ReplayPlay>>,
    pub strokes: Mutex<Vec<Stroke>>,
    pub strokes_gen: AtomicU64,
    /// Processes started for this input. A source that keeps restarting
    /// shows here long before anyone notices a blink on air.
    pub launches: AtomicU64,
    /// The running decoder was asked to use the graphics card.
    pub hardware: AtomicBool,
    /// Only on a video call: what passes between the call and the desk.
    pub call: Option<Arc<crate::call::CallLink>>,
    /// Where each chapter starts, as the decoder announced them.
    pub chapters: Mutex<Vec<u64>>,
    /// What a DVD holds, read from the disc as it opens.
    pub titles: Mutex<Vec<crate::dvd::Title>>,
    children: Mutex<Vec<Child>>,
}

impl InputRt {
    pub(crate) fn new(with_audio: bool, playing: bool) -> Arc<Self> {
        Self::build(with_audio.then(|| Ring::new(1.0)), playing, None)
    }

    /// A video call's: it always runs, and passes sound both ways.
    pub(crate) fn for_call() -> Arc<Self> {
        // A conversation cannot wait: the sound loop keeps the guest's
        // sound near its margin, and sound that falls further behind than
        // the ring holds is dropped rather than heard late.
        Self::build(Some(Ring::new(0.3)), true, Some(Arc::default()))
    }

    fn build(audio: Option<Ring>, playing: bool, call: Option<Arc<crate::call::CallLink>>) -> Arc<Self> {
        Arc::new(Self {
            frame: Mutex::new(None),
            seq: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            status: Mutex::new(None),
            playing: AtomicBool::new(playing),
            pos_ms: AtomicU64::new(0),
            dur_ms: AtomicU64::new(0),
            seek_ms: AtomicI64::new(-1),
            select: AtomicI64::new(-1),
            item: AtomicU64::new(0),
            items: AtomicU64::new(0),
            showing: AtomicBool::new(true),
            end_ms: AtomicU64::new(0),
            completions: AtomicU64::new(0),
            audio: audio.map(Arc::new),
            peak: AtomicU32::new(0),
            replay: Mutex::new(None),
            strokes: Mutex::new(Vec::new()),
            strokes_gen: AtomicU64::new(0),
            launches: AtomicU64::new(0),
            hardware: AtomicBool::new(false),
            call,
            chapters: Mutex::new(Vec::new()),
            titles: Mutex::new(Vec::new()),
            children: Mutex::new(Vec::new()),
        })
    }

    pub fn latest(&self) -> Option<Arc<Frame>> {
        self.frame.lock().unwrap().clone()
    }

    pub fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.peak.load(Ordering::Relaxed))
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn status(&self) -> Option<String> {
        self.status.lock().unwrap().clone()
    }

    pub(crate) fn set_status(&self, s: impl Into<String>) {
        *self.status.lock().unwrap() = Some(s.into());
    }

    pub(crate) fn clear_status(&self) {
        *self.status.lock().unwrap() = None;
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Shows a picture made elsewhere, as a Video Delay's: nothing changes,
    /// and nothing is composed again, while it is the same one.
    pub fn show(&self, f: Option<Arc<Frame>>) {
        let mut slot = self.frame.lock().unwrap();
        let same = match (&*slot, &f) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            *slot = f;
            self.seq.fetch_add(1, Ordering::Release);
        }
    }

    /// Returns the buffer it replaced when nobody else still uses it.
    pub fn publish(&self, f: Frame) -> Option<Frame> {
        let old = self.frame.lock().unwrap().replace(Arc::new(f));
        self.seq.fetch_add(1, Ordering::Release);
        old.and_then(|a| Arc::try_unwrap(a).ok())
    }

    /// Time left, up to the out point if there is one.
    pub fn remaining_ms(&self) -> u64 {
        let end = self.end_ms.load(Ordering::Relaxed);
        let end = if end > 0 { end } else { self.dur_ms.load(Ordering::Relaxed) };
        end.saturating_sub(self.pos_ms.load(Ordering::Relaxed))
    }

    /// Where this input stands, for a replacement source to carry on from.
    pub fn resume(&self) -> Resume {
        Resume {
            playing: self.is_playing(),
            pos_ms: self.pos_ms.load(Ordering::Relaxed),
            item: self.item.load(Ordering::Relaxed),
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.kill_children();
    }

    pub(crate) fn adopt(&self, child: Child) {
        self.launches.fetch_add(1, Ordering::Relaxed);
        self.children.lock().unwrap().push(child);
    }

    /// Whether the child with this id stopped with an error. A child that has
    /// closed its output exits right after, so this waits only briefly: one
    /// still running after that is hung (a stuck driver) and counts as bad.
    pub(crate) fn ended_badly(&self, pid: u32) -> bool {
        self.ended_badly_within(pid, Duration::from_secs(2))
    }

    fn ended_badly_within(&self, pid: u32, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(c) = self.children.lock().unwrap().iter_mut().find(|c| c.id() == pid) {
                match c.try_wait() {
                    Ok(Some(status)) => return !status.success(),
                    Ok(None) => {}
                    Err(_) => return false,
                }
            } else {
                return false;
            }
            if Instant::now() > deadline {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Process ids of the running decoders, for `--selftest` to break them.
    pub(crate) fn child_ids(&self) -> Vec<u32> {
        self.children.lock().unwrap().iter().map(Child::id).collect()
    }

    pub(crate) fn kill_children(&self) {
        for mut c in self.children.lock().unwrap().drain(..) {
            thread::spawn(move || {
                crate::platform::end_process_tree(&mut c);
                let _ = c.wait();
            });
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Resume {
    pub playing: bool,
    pub pos_ms: u64,
    pub item: u64,
}

pub fn ffmpeg() -> Command {
    let mut c = Command::new(crate::ffmpeg::program("ffmpeg"));
    c.args(["-hide_banner", "-nostats"]);
    crate::platform::prepare_child(&mut c);
    c
}

pub(crate) fn fit_filter(w: usize, h: usize, fps: u32) -> String {
    format!("fps={fps},{}", fit_scale(w, h))
}

/// Fits a picture into `w`×`h` without touching its timing.
pub(crate) fn fit_scale(w: usize, h: usize) -> String {
    format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
         format=rgba,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black@0"
    )
}

/// `hardware` allows decoding on the graphics card where it pays off.
pub fn start(input: &Input, w: usize, h: usize, fps: u32, hardware: bool) -> Arc<InputRt> {
    start_seeded(input, w, h, fps, hardware, None, None)
}

/// Like `start`, showing `seed` until the source has its first picture, and
/// carrying on from `resume` when it replaces a source that was running.
pub fn start_seeded(
    input: &Input,
    w: usize,
    h: usize,
    fps: u32,
    hardware: bool,
    seed: Option<Arc<Frame>>,
    resume: Option<Resume>,
) -> Arc<InputRt> {
    // A delay's sound is made in the sound loop, from its source's.
    let has_audio = input.kind.has_audio() && !matches!(input.kind, Kind::VideoDelay { .. });
    // Files and countdowns wait until something starts them.
    let countdown = matches!(input.kind, Kind::Title { style: TitleStyle::Countdown, .. });
    let waits = input.kind.has_timeline() || countdown;
    let rt = if let Kind::VideoCall { .. } = input.kind {
        InputRt::for_call()
    } else {
        InputRt::new(has_audio, !waits)
    };
    *rt.frame.lock().unwrap() = seed;
    if let Some(r) = resume {
        if waits {
            rt.playing.store(r.playing, Ordering::Relaxed);
            rt.pos_ms.store(r.pos_ms, Ordering::Relaxed);
        }
        // A presentation stays on its slide when its source is started again.
        if waits || matches!(input.kind, Kind::PowerPoint { .. }) {
            rt.item.store(r.item, Ordering::Relaxed);
        }
    }
    let kind = input.kind.clone();
    let worker = rt.clone();
    thread::spawn(move || run(worker, kind, w, h, fps, hardware));
    rt
}

fn run(rt: Arc<InputRt>, kind: Kind, w: usize, h: usize, fps: u32, hardware: bool) {
    let card = hardware.then_some(decode::CARD).flatten();
    match kind {
        Kind::Bars => {
            rt.publish(titles::test_card(w, h));
        }
        Kind::Solid { color } => {
            rt.publish(Frame::solid(w, h, color));
        }
        // These are built by the mixer, which sees all the inputs.
        Kind::Scene | Kind::Mix { .. } | Kind::VirtualSet { .. } | Kind::VideoDelay { .. } => {}
        Kind::Tone => run_tone(&rt),
        Kind::SystemAudio => run_system_audio(&rt),
        Kind::Motion => run_motion(&rt, w, h, fps),
        Kind::Clock => run_clock(&rt, w, h),
        Kind::Image { path } => match titles::load_image(&path, w, h) {
            Ok(f) => {
                rt.publish(f);
            }
            Err(e) => rt.set_status(t!("sources.unreadable_image", error = e)),
        },
        Kind::Photos { folder, seconds } => run_photos(&rt, &folder, seconds, w, h),
        Kind::PowerPoint { path } => crate::slides::run(&rt, &path, w, h),
        Kind::Title { text, sub, style, color, accent, ticker_speed, countdown_ms, font, size, .. } => {
            match style {
                TitleStyle::Ticker => run_ticker(&rt, &text, color, accent, ticker_speed, w, h, fps),
                TitleStyle::Countdown => run_countdown(&rt, countdown_ms, color, w, h),
                TitleStyle::LowerThird => {
                    rt.publish(titles::lower_third(&text, &sub, color, accent, w, h));
                }
                TitleStyle::Centered => {
                    rt.publish(titles::centered(&text, &sub, color, &font, size, w, h));
                }
            }
        }
        Kind::Designed { objects, .. } => run_designed(&rt, &objects, w, h),
        Kind::Video { path, looped, mark_in, mark_out, rate } => {
            rt.end_ms.store(mark_out, Ordering::Relaxed);
            let spec = playback::Spec::file(path, looped, mark_in, mark_out, rate, true);
            playback::run_file(&rt, spec, w, h, fps, card);
        }
        Kind::ImageSequence { first, fps: seq_fps, looped } => {
            match playback::Spec::sequence(&first, seq_fps, looped) {
                Some(spec) => playback::run_file(&rt, spec, w, h, fps, None),
                None => rt.set_status(t!("sources.sequence_needs_number")),
            }
        }
        Kind::AudioFile { path, looped } => playback::run_audio_file(&rt, &path, looped),
        Kind::Dvd { path, title } => playback::run_dvd(&rt, &path, title, w, h, fps),
        Kind::List { items, auto_next, looped, shuffle, .. } => {
            let enabled: Vec<ListItem> = items.into_iter().filter(|i| i.enabled).collect();
            playback::run_list(&rt, enabled, auto_next, looped, shuffle, w, h, fps, card);
        }
        Kind::Camera { device, .. } => {
            run_capture(&rt, crate::platform::camera_input(&device), w, h, fps, None)
        }
        Kind::Network { url, buffer_ms } => {
            let mut args: Vec<String> = Vec::new();
            if url.starts_with("rtsp://") {
                args.extend(["-rtsp_transport".into(), "tcp".into()]);
            }
            if buffer_ms == 0 {
                args.extend(["-fflags".into(), "nobuffer".into(), "-flags".into(), "low_delay".into()]);
            }
            args.extend(["-i".into(), url]);
            run_capture(&rt, args, w, h, fps, card);
        }
        Kind::Ndi { source } => netvideo::run_input(&rt, Net::Ndi, &source, w, h),
        Kind::Omt { source } => netvideo::run_input(&rt, Net::Omt, &source, w, h),
        Kind::Screen => match crate::platform::screen_input(fps) {
            Ok(args) => run_capture(&rt, args, w, h, fps, None),
            Err(why) => rt.set_status(why),
        },
        Kind::Microphone { device } => run_audio_capture(
            &rt,
            || crate::platform::microphone_input(&device),
            |why| t!("sources.mic_lost", reason = why),
        ),
        Kind::Replay => playback::run_replay(&rt, w, h, fps),
        Kind::Browser { url, alpha } => crate::browser::run_browser(&rt, &url, alpha, w, h, fps),
        Kind::Telestrator { .. } => run_telestrator(&rt, w, h),
        Kind::VideoCall { stun, turn, turn_user, turn_password, .. } => {
            let ice = crate::call::ice_servers(&stun, &turn, &turn_user, &turn_password);
            crate::call::run_call(&rt, &ice, w, h, fps);
        }
    }
}

/// A steady 1 kHz tone at -20 dB, for checking levels.
fn run_tone(rt: &InputRt) {
    let ring = rt.audio.as_ref().unwrap();
    let step = 1000.0 * std::f32::consts::TAU / AUDIO_RATE as f32;
    let mut phase = 0f32;
    let mut block = [0f32; 1920];
    while !rt.stopped() {
        if ring.room() < block.len() {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        for pair in block.as_chunks_mut::<2>().0 {
            let v = phase.sin() * 0.1;
            pair[0] = v;
            pair[1] = v;
            phase = (phase + step) % std::f32::consts::TAU;
        }
        ring.push(&block);
    }
}

/// Everything the computer plays: from the default output's monitor where
/// the system offers one, else from the default output device.
fn run_system_audio(rt: &Arc<InputRt>) {
    if let Some(args) = crate::platform::system_audio_input() {
        return run_audio_capture(rt, || args.clone(), |why| t!("sources.system_audio_lost", reason = why));
    }
    let opened = cpal::default_host().default_output_device().and_then(|device| {
        let config: cpal::StreamConfig = device.default_output_config().ok()?.into();
        let channels = config.channels as usize;
        let step = config.sample_rate as f64 / AUDIO_RATE as f64;
        let ring = rt.audio.clone()?;
        let mut phase = 0f64;
        let stream = device
            .build_input_stream(
                config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let mut out = Vec::with_capacity(data.len() * 2 / channels.max(1));
                    let frames = data.len() / channels.max(1);
                    while (phase as usize) < frames {
                        let i = phase as usize * channels;
                        out.push(data[i]);
                        out.push(data[i + (channels > 1) as usize]);
                        phase += step;
                    }
                    phase -= frames as f64;
                    ring.push(&out);
                },
                |_| {},
                None,
            )
            .ok()?;
        stream.play().ok()?;
        Some(stream)
    });
    if opened.is_none() {
        rt.set_status(t!("sources.system_audio_unavailable"));
    }
    while !rt.stopped() {
        thread::sleep(Duration::from_millis(100));
    }
}

fn run_motion(rt: &InputRt, w: usize, h: usize, fps: u32) {
    let mut base = Frame::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
            base.data[i] = (14.0 + 26.0 * u) as u8;
            base.data[i + 1] = (42.0 + 34.0 * (1.0 - v)) as u8;
            base.data[i + 2] = (42.0 + 30.0 * v) as u8;
            base.data[i + 3] = 255;
        }
    }
    let t0 = Instant::now();
    let period = Duration::from_secs_f32(2.0 / fps as f32);
    let mut buf = Some(base.clone());
    while !rt.stopped() {
        let mut f = buf.take().unwrap_or_else(|| base.clone());
        f.copy_from(&base);
        let secs = t0.elapsed().as_secs_f32();
        let band_w = w / 10;
        let span = (w + band_w) as f32;
        let bx = (secs * span / 4.0) % span - band_w as f32;
        // A faint full-height sweep shows the picture is alive.
        let (x0, x1) = (bx.max(0.0) as usize, ((bx + band_w as f32).max(0.0) as usize).min(w));
        for y in 0..h {
            for c in &mut f.data[(y * w + x0) * 4..(y * w + x1) * 4] {
                *c = c.saturating_add(9);
            }
            for x in x0..x1 {
                f.data[(y * w + x) * 4 + 3] = 255;
            }
        }
        let stamp = format!("{:02}:{:02}", (secs / 60.0) as u32, secs as u32 % 60);
        let px = h as f32 * 0.04;
        let tw = text::measure(&stamp, px);
        text::draw(&mut f, &stamp, w as f32 - tw - px, h as f32 - px * 2.0, px, [150, 190, 190], false);
        buf = rt.publish(f);
        thread::sleep(period);
    }
}

fn run_clock(rt: &InputRt, w: usize, h: usize) {
    let mut shown = String::new();
    while !rt.stopped() {
        let now = chrono::Local::now().format("%H:%M:%S").to_string();
        if now != shown {
            let mut f = Frame::solid(w, h, [14, 16, 22]);
            let px = h as f32 * 0.26;
            let tw = text::measure(&now, px);
            text::draw(&mut f, &now, (w as f32 - tw) / 2.0, (h as f32 - px) / 2.2, px, [255, 255, 255], true);
            rt.publish(f);
            shown = now;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Orders names as a person would: img2 before img10.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let split = |s: &str| {
        let mut parts: Vec<(String, u64)> = Vec::new();
        let mut text = String::new();
        let mut digits = String::new();
        for c in s.to_lowercase().chars() {
            if c.is_ascii_digit() {
                digits.push(c);
            } else {
                if !digits.is_empty() {
                    parts.push((std::mem::take(&mut text), digits.parse().unwrap_or(u64::MAX)));
                    digits.clear();
                }
                text.push(c);
            }
        }
        let number = digits.parse().unwrap_or(0);
        parts.push((text, number));
        parts
    };
    split(a).cmp(&split(b))
}

fn run_photos(rt: &InputRt, folder: &str, seconds: f32, w: usize, h: usize) {
    let mut files: Vec<_> =
        std::fs::read_dir(folder).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    files.retain(|p: &std::path::PathBuf| {
        let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase());
        matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg" | "webp" | "bmp"))
    });
    files.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    if files.is_empty() {
        rt.set_status(t!("sources.no_photos"));
        return;
    }
    rt.items.store(files.len() as u64, Ordering::Relaxed);
    let mut index = 0usize;
    let mut shown = usize::MAX;
    let mut since = Instant::now();
    while !rt.stopped() {
        let jump = rt.select.swap(-1, Ordering::Relaxed);
        if jump >= 0 {
            index = jump as usize % files.len();
            since = Instant::now();
        }
        if seconds > 0.0 && since.elapsed().as_secs_f32() >= seconds {
            index = (index + 1) % files.len();
            since = Instant::now();
        }
        if index != shown {
            shown = index;
            rt.item.store(index as u64, Ordering::Relaxed);
            match titles::load_image(&files[index].to_string_lossy(), w, h) {
                Ok(f) => {
                    rt.publish(f);
                }
                Err(e) => rt.set_status(t!("sources.unreadable_photo", error = e)),
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_ticker(
    rt: &InputRt,
    msg: &str,
    color: [u8; 3],
    accent: [u8; 3],
    speed: f32,
    w: usize,
    h: usize,
    fps: u32,
) {
    let band = (h as f32 * 0.075) as usize;
    let px = band as f32 * 0.6;
    let gap = w as f32 * 0.25;
    let strip_w = ((text::measure(msg, px) + gap) as usize).max(w);
    let mut strip = Frame::solid(strip_w, band, accent);
    text::draw(&mut strip, msg, gap / 2.0, band as f32 * 0.14, px, color, true);
    let top = h - band - (h as f32 * 0.04) as usize;
    let per_second = speed.max(0.1) * fps as f32;
    let t0 = Instant::now();
    let period = Duration::from_secs_f32(1.0 / fps as f32);
    let mut buf = None;
    while !rt.stopped() {
        let mut f = buf.take().unwrap_or_else(|| Frame::new(w, h));
        let off = (t0.elapsed().as_secs_f32() * per_second) as usize % strip_w;
        for row in 0..band {
            let src = &strip.data[row * strip_w * 4..(row + 1) * strip_w * 4];
            let dst = &mut f.data[(top + row) * w * 4..(top + row + 1) * w * 4];
            let first = (strip_w - off).min(w);
            dst[..first * 4].copy_from_slice(&src[off * 4..(off + first) * 4]);
            dst[first * 4..].copy_from_slice(&src[..(w - first) * 4]);
        }
        buf = rt.publish(f);
        thread::sleep(period);
    }
}

/// Counts down while `playing`. `pos_ms` holds the elapsed time, `dur_ms` the
/// total, so remote control and triggers read it like a timeline.
fn run_countdown(rt: &InputRt, total_ms: u64, color: [u8; 3], w: usize, h: usize) {
    rt.dur_ms.store(total_ms, Ordering::Relaxed);
    let mut last = Instant::now();
    let mut shown = u64::MAX;
    let mut was_playing = false;
    while !rt.stopped() {
        let now = Instant::now();
        let dt = now.duration_since(last).as_millis() as u64;
        last = now;
        let dur = rt.dur_ms.load(Ordering::Relaxed);
        let seek = rt.seek_ms.swap(-1, Ordering::Relaxed);
        if seek >= 0 {
            rt.pos_ms.store((seek as u64).min(dur), Ordering::Relaxed);
        }
        let mut pos = rt.pos_ms.load(Ordering::Relaxed).min(dur);
        let playing = rt.is_playing();
        // Start on a finished countdown runs it again.
        if playing && !was_playing && pos >= dur {
            pos = 0;
        }
        was_playing = playing;
        if playing {
            pos = (pos + dt).min(dur);
            if pos >= dur {
                rt.playing.store(false, Ordering::Relaxed);
                was_playing = false;
                rt.completions.fetch_add(1, Ordering::Relaxed);
            }
        }
        rt.pos_ms.store(pos, Ordering::Relaxed);
        let left = dur.saturating_sub(pos);
        let left_s = left.div_ceil(1000);
        if left_s != shown {
            shown = left_s;
            rt.publish(titles::countdown(left, color, w, h));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn run_designed(rt: &InputRt, objects: &[TitleObject], w: usize, h: usize) {
    rt.publish(titles::designed(objects, w, h));
}

fn run_telestrator(rt: &InputRt, w: usize, h: usize) {
    let mut drawn = u64::MAX;
    while !rt.stopped() {
        let gen_now = rt.strokes_gen.load(Ordering::Acquire);
        if gen_now != drawn {
            drawn = gen_now;
            let strokes = rt.strokes.lock().unwrap().clone();
            rt.publish(titles::draw_strokes(&strokes, w, h));
        }
        thread::sleep(Duration::from_millis(16));
    }
}

/// Reads ffmpeg's log on the side: keeps the file length, its chapters and
/// the last line.
pub(crate) fn watch_log(rt: &Arc<InputRt>, child: &mut Child) -> Arc<Mutex<String>> {
    watch_log_noting(rt, child, |_| {}).0
}

/// Like `watch_log`, also showing every line to `note` as it arrives. The
/// reader's handle tells when ffmpeg's last line has been seen: the log
/// closes after the pictures do, so a decision made from a noted line waits
/// for it with `log_read_to_end`.
pub(crate) fn watch_log_noting(
    rt: &Arc<InputRt>,
    child: &mut Child,
    note: impl Fn(&str) + Send + 'static,
) -> (Arc<Mutex<String>>, Option<thread::JoinHandle<()>>) {
    let last = Arc::new(Mutex::new(String::new()));
    let mut reader = None;
    if let Some(err) = child.stderr.take() {
        let (rt, sink) = (rt.clone(), last.clone());
        reader = Some(thread::spawn(move || {
            // The output is described too, with chapters shifted by any seek.
            let mut in_output = false;
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                if let Some(ms) = parse_duration(&line) {
                    rt.dur_ms.store(ms, Ordering::Relaxed);
                }
                note(&line);
                in_output |= line.starts_with("Output #");
                if let (false, Some((n, ms))) = (in_output, parse_chapter(&line)) {
                    let mut chapters = rt.chapters.lock().unwrap();
                    if n == 0 {
                        chapters.clear();
                    }
                    if n == chapters.len() {
                        chapters.push(ms);
                    }
                }
                *sink.lock().unwrap() = line;
            }
        }));
    }
    (last, reader)
}

/// Waits until a log reader has seen ffmpeg's last line, at most `limit`: the
/// process is being ended, so its log closes soon after.
pub(crate) fn log_read_to_end(reader: Option<thread::JoinHandle<()>>, limit: Duration) {
    let Some(reader) = reader else { return };
    let deadline = Instant::now() + limit;
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
}

/// ffmpeg's answer when the sound output was given a map that matched nothing:
/// the stream has no sound. The output is empty, and an empty output is fatal.
pub(crate) fn lacks_audio_stream(line: &str) -> bool {
    line.contains("[out#1/") && line.contains("does not contain any stream")
}

/// `Chapter #0:2: start 3.800000, end 6.000000` gives (2, 3800).
pub(crate) fn parse_chapter(line: &str) -> Option<(usize, u64)> {
    let rest = line.trim_start().strip_prefix("Chapter #")?;
    let (_, rest) = rest.split_once(':')?;
    let (n, rest) = rest.split_once(':')?;
    let start = rest.trim_start().strip_prefix("start ")?.split(',').next()?;
    Some((n.parse().ok()?, (start.trim().parse::<f64>().ok()? * 1000.0).round() as u64))
}

pub(crate) fn parse_duration(line: &str) -> Option<u64> {
    let rest = line.trim_start().strip_prefix("Duration: ")?;
    let stamp = rest.split(',').next()?;
    let mut p = stamp.split(':');
    let h: f64 = p.next()?.parse().ok()?;
    let m: f64 = p.next()?.parse().ok()?;
    let s: f64 = p.next()?.parse().ok()?;
    Some(((h * 3600.0 + m * 60.0 + s) * 1000.0) as u64)
}

/// How long a stream on the graphics card may show nothing before the card is
/// blamed. A decoder failing there can go quiet instead of ending ffmpeg.
const CARD_STALL: Duration = Duration::from_secs(5);

/// Ends the session when pictures stop for too long while ffmpeg still runs.
/// Returns whether that happened.
fn stall_guard(rt: &Arc<InputRt>, over: Arc<AtomicBool>) -> Arc<AtomicBool> {
    let stalled = Arc::new(AtomicBool::new(false));
    let (rt, flag) = (rt.clone(), stalled.clone());
    thread::spawn(move || {
        let mut seq = rt.seq();
        let (mut seen, mut since) = (false, Instant::now());
        while !over.load(Ordering::Relaxed) && !rt.stopped() {
            thread::sleep(Duration::from_millis(100));
            if rt.seq() != seq {
                (seq, seen, since) = (rt.seq(), true, Instant::now());
            } else if seen && since.elapsed() > CARD_STALL {
                flag.store(true, Ordering::Relaxed);
                rt.kill_children();
                return;
            }
        }
    });
    stalled
}

/// Where a network input stands between the card and software.
///
/// A stream that shows nothing on the card is tried once in software at once.
/// If software shows nothing either, the stream is unreachable and the card
/// was not to blame: from then on there is one try per round, with a growing
/// wait, instead of two. A card whose session goes quiet is handed to
/// software for that round; it is blamed for the whole run only when that
/// happens twice in a row, as one quiet spell may just be the sender.
struct CardState {
    on_card: bool,
    /// The session running is software standing in for the card.
    trial: bool,
    stalls: u32,
    unreachable: bool,
    misses: u32,
}

/// What to do after a session ended.
#[derive(Debug, PartialEq)]
enum Next {
    Now,
    After(Duration),
}

impl CardState {
    fn new(card: bool) -> Self {
        Self { on_card: card, trial: false, stalls: 0, unreachable: false, misses: 0 }
    }

    fn backoff(&self) -> Duration {
        Duration::from_secs(2u64 << self.misses.min(4))
    }

    fn after(&mut self, ran_on_card: bool, got_any: bool, stalled: bool) -> Next {
        let wait = Next::After(Duration::from_secs(2));
        if got_any {
            (self.unreachable, self.misses) = (false, 0);
        }
        if ran_on_card {
            if stalled {
                self.stalls += 1;
                (self.on_card, self.trial) = (false, true);
                Next::Now
            } else if got_any {
                self.stalls = 0;
                wait
            } else if self.unreachable {
                self.misses += 1;
                Next::After(self.backoff())
            } else {
                (self.on_card, self.trial) = (false, true);
                Next::Now
            }
        } else if self.trial {
            self.trial = false;
            if got_any {
                self.on_card = self.stalls < 2;
                wait
            } else {
                (self.on_card, self.unreachable) = (true, true);
                self.misses += 1;
                Next::After(self.backoff())
            }
        } else {
            wait
        }
    }
}

pub(crate) fn run_capture(
    rt: &Arc<InputRt>,
    input_args: Vec<String>,
    w: usize,
    h: usize,
    fps: u32,
    card: Option<Hardware>,
) {
    let size = w * h * 4;
    let mut state = CardState::new(card.is_some());
    // Set once a stream proves to carry no sound. It is kept until the input
    // starts again, which is when the URL or source may have changed. A stream
    // whose sound starts later than ffmpeg's probe also counts as silent, and
    // stays so until then.
    let mut no_audio = false;
    while !rt.stopped() {
        let session_card = card.filter(|_| state.on_card);
        let mut cmd = ffmpeg();
        cmd.args(session_card.unwrap_or_default());
        rt.hardware.store(session_card.is_some(), Ordering::Relaxed);
        cmd.args(&input_args);
        cmd.args(["-map", "0:v:0", "-vf", &fit_filter(w, h, fps)]);
        cmd.args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]);
        // Sound leaves over a local socket: stdout already carries pictures.
        let audio_port =
            if rt.audio.is_some() && !no_audio { TcpListener::bind("127.0.0.1:0").ok() } else { None };
        let sends_audio = audio_port.is_some();
        if let Some(port) = audio_port.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.port()) {
            cmd.args(["-map", "0:a:0?", "-f", "s16le", "-ar", "48000", "-ac", "2"]);
            cmd.arg(format!("tcp://127.0.0.1:{port}"));
        }
        let spawned = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(_) => {
                rt.set_status(ffmpeg_missing());
                return;
            }
        };
        let no_audio_seen = Arc::new(AtomicBool::new(false));
        let seen = no_audio_seen.clone();
        let (log, reader) = watch_log_noting(rt, &mut child, move |line| {
            if lacks_audio_stream(line) {
                seen.store(true, Ordering::Relaxed);
            }
        });
        let mut out = child.stdout.take().unwrap();
        rt.adopt(child);
        let over = Arc::new(AtomicBool::new(false));
        let stalled = session_card.map(|_| stall_guard(rt, over.clone()));
        if let Some(listener) = audio_port {
            let worker = rt.clone();
            thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                let deadline = Instant::now() + Duration::from_secs(20);
                while Instant::now() < deadline && !worker.stopped() {
                    match listener.accept() {
                        Ok((sock, _)) => {
                            let _ = sock.set_nonblocking(false);
                            pump_audio(&worker, sock, None);
                            return;
                        }
                        Err(_) => thread::sleep(Duration::from_millis(50)),
                    }
                }
            });
        }
        let mut buf = Frame::new(w, h);
        let mut got_any = false;
        while !rt.stopped() {
            if out.read_exact(&mut buf.data[..size]).is_err() {
                break;
            }
            if !got_any {
                got_any = true;
                rt.clear_status();
            }
            buf = rt.publish(buf).unwrap_or_else(|| Frame::new(w, h));
        }
        over.store(true, Ordering::Relaxed);
        rt.kill_children();
        if rt.stopped() {
            return;
        }
        // The refusal is a line of the log, read on its own thread: the
        // pictures can end before that thread has seen it.
        if sends_audio {
            log_read_to_end(reader, Duration::from_secs(3));
        }
        if sends_audio && no_audio_seen.load(Ordering::Relaxed) {
            // The sound output was refused, so this session never sent a
            // picture. Start again with pictures alone. This is not a fault
            // of the card or the stream, so the card state is left as it is.
            no_audio = true;
            continue;
        }
        let stalled = stalled.is_some_and(|s| s.load(Ordering::Relaxed));
        let next = state.after(session_card.is_some(), got_any, stalled);
        if next == Next::Now {
            continue;
        }
        let why = log.lock().unwrap().clone();
        rt.set_status(t!("sources.source_lost", reason = why));
        if let Next::After(wait) = next {
            thread::sleep(wait);
        }
    }
}

/// Sound from a device through ffmpeg, started again when it is lost. The
/// arguments are asked for at each start, as the device may have moved.
fn run_audio_capture(rt: &Arc<InputRt>, input: impl Fn() -> Vec<String>, lost: impl Fn(String) -> String) {
    while !rt.stopped() {
        let spawned = ffmpeg()
            .args(input())
            .args(audio_out_args())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(_) => {
                rt.set_status(ffmpeg_missing());
                return;
            }
        };
        let log = watch_log(rt, &mut child);
        let out = child.stdout.take().unwrap();
        rt.adopt(child);
        pump_audio(rt, out, None);
        rt.kill_children();
        if rt.stopped() {
            return;
        }
        rt.set_status(lost(log.lock().unwrap().to_string()));
        thread::sleep(Duration::from_secs(2));
    }
}

pub(crate) fn audio_out_args() -> [&'static str; 8] {
    ["-vn", "-f", "s16le", "-ar", "48000", "-ac", "2", "pipe:1"]
}

/// Moves samples from a pipe to the ring. Waits when the ring is full, so a
/// paused file holds ffmpeg back instead of losing sound.
pub(crate) fn pump_audio(rt: &InputRt, mut out: impl Read, session_stop: Option<&AtomicBool>) {
    let ring = rt.audio.as_ref().unwrap();
    let mut bytes = [0u8; 3840];
    let mut samples = Vec::with_capacity(1920);
    let done = || rt.stopped() || session_stop.is_some_and(|s| s.load(Ordering::Relaxed));
    let mut filled = 0;
    while !done() {
        match out.read(&mut bytes[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => filled += n,
        }
        let whole = filled & !1;
        samples.clear();
        samples.extend(
            bytes[..whole]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
        );
        bytes.copy_within(whole..filled, 0);
        filled -= whole;
        while ring.room() < samples.len() {
            if done() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        ring.push(&samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Next {
        Next::After(Duration::from_secs(s))
    }

    #[test]
    fn an_unreachable_stream_costs_one_try_per_round() {
        let mut c = CardState::new(true);
        assert_eq!(c.after(true, false, false), Next::Now, "nothing on the card: software at once");
        assert!(!c.on_card);
        assert_eq!(c.after(false, false, false), secs(4), "nothing in software either: wait");
        assert!(c.on_card, "the card was not to blame");
        // From now on one try per round, waiting longer each time.
        assert_eq!(c.after(true, false, false), secs(8));
        assert!(c.on_card, "no second software try in the same round");
        assert_eq!(c.after(true, false, false), secs(16));
        for _ in 0..5 {
            c.after(true, false, false);
        }
        assert_eq!(c.after(true, false, false), secs(32), "growth stops");
        // The stream shows up on the card: back to the normal rhythm.
        assert_eq!(c.after(true, true, false), secs(2));
        assert_eq!(c.after(true, false, false), Next::Now, "a lost stream is checked in software once");
    }

    #[test]
    fn one_quiet_spell_does_not_blame_the_card_for_good() {
        let mut c = CardState::new(true);
        assert_eq!(c.after(true, true, true), Next::Now, "stall: software takes over");
        assert!(!c.on_card);
        // Software got pictures, then the stream was lost: the card is tried again.
        assert_eq!(c.after(false, true, false), secs(2));
        assert!(c.on_card, "a single stall is not held against the card");
        // The card then runs well for a while.
        assert_eq!(c.after(true, true, false), secs(2));
        assert_eq!(c.stalls, 0);
        // Two stalls in a row: the card is blamed for the run.
        c.after(true, true, true);
        c.after(false, true, false);
        assert!(c.on_card);
        c.after(true, true, true);
        assert_eq!(c.after(false, true, false), secs(2));
        assert!(!c.on_card, "stalling twice in a row blames the card");
        assert_eq!(c.after(false, true, false), secs(2));
        assert!(!c.on_card, "and software stays");
    }

    // Uses `cmd` and `ping`.
    #[cfg(windows)]
    #[test]
    fn a_decoder_that_hangs_or_fails_after_its_pipe_closed_is_bad() {
        let rt = InputRt::new(false, false);
        let spawn = |args: &[&str]| {
            let child = Command::new(args[0]).args(&args[1..]).stdout(Stdio::null()).spawn().unwrap();
            let pid = child.id();
            rt.adopt(child);
            pid
        };
        let failed = spawn(&["cmd", "/c", "exit", "3"]);
        assert!(rt.ended_badly_within(failed, Duration::from_secs(30)), "exit code 3");
        let fine = spawn(&["cmd", "/c", "exit", "0"]);
        assert!(!rt.ended_badly_within(fine, Duration::from_secs(30)), "clean exit");
        let hung = spawn(&["ping", "-n", "60", "127.0.0.1"]);
        assert!(rt.ended_badly_within(hung, Duration::from_millis(300)), "still running: hung");
        rt.shutdown();
    }

    #[test]
    fn reads_file_length_from_log() {
        assert_eq!(parse_duration("  Duration: 00:01:02.50, start: 0.000000, bitrate: 1 kb/s"), Some(62_500));
        assert_eq!(parse_duration("Stream #0:0: Video"), None);
    }

    #[test]
    fn reads_chapter_starts_from_log() {
        assert_eq!(parse_chapter("    Chapter #0:2: start 3.800000, end 6.000000"), Some((2, 3800)));
        assert_eq!(parse_chapter("  Chapters:"), None);
        assert_eq!(parse_chapter("Stream #0:0: Video"), None);
    }

    #[test]
    fn photos_sort_the_way_people_count() {
        let mut v = vec!["img10.png", "img2.png", "img1.png"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["img1.png", "img2.png", "img10.png"]);
    }

    #[test]
    fn time_left_stops_at_the_out_point() {
        let rt = InputRt::new(false, false);
        rt.dur_ms.store(60_000, Ordering::Relaxed);
        rt.pos_ms.store(4_000, Ordering::Relaxed);
        assert_eq!(rt.remaining_ms(), 56_000);
        rt.end_ms.store(10_000, Ordering::Relaxed);
        assert_eq!(rt.remaining_ms(), 6_000);
    }

    #[test]
    fn ring_pads_with_silence_and_drops_oldest() {
        let r = Ring::new(0.0001); // 9 samples
        r.push(&[1.0; 20]);
        let mut out = [5.0; 12];
        r.pull(&mut out);
        assert_eq!(out[0], 1.0);
        assert_eq!(out[11], 0.0);
    }

    #[test]
    fn a_refused_sound_output_is_recognised_in_the_log() {
        assert!(lacks_audio_stream(
            "[out#1/s16le @ 000001e6fb8414c0] Output file does not contain any stream"
        ));
        assert!(!lacks_audio_stream("[out#0/rawvideo @ 0x1] Output file does not contain any stream"));
        assert!(!lacks_audio_stream("Error opening output files: Invalid argument"));
        assert!(!lacks_audio_stream("  Stream #0:0: Video: h264, 1920x1080, 25 fps"));
    }

    /// The tests that run ffmpeg skip without it, as on the CI runners.
    fn have_ffmpeg() -> bool {
        let found = ffmpeg().arg("-version").stdout(Stdio::null()).status().is_ok_and(|s| s.success());
        if !found {
            eprintln!("ignoré : pas de ffmpeg");
        }
        found
    }

    /// A three-second test file with a picture and optionally a tone, made by
    /// ffmpeg. The input loop reads it as it would a network stream, and starts
    /// it again at its end.
    fn local_stream(with_sound: bool) -> std::path::PathBuf {
        // One file per call: tests run side by side and remove theirs.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("livecraft-test-{}-{n}-{with_sound}.ts", std::process::id());
        let path = std::env::temp_dir().join(name);
        let mut cmd = ffmpeg();
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        cmd.args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=3"]);
        if with_sound {
            cmd.args(["-f", "lavfi", "-i", "sine=frequency=440:d=3", "-c:a", "aac"]);
        }
        cmd.args(["-c:v", "mpeg2video", "-f", "mpegts"]).arg(&path);
        cmd.stdin(Stdio::null());
        assert!(cmd.status().expect("ffmpeg for the test stream").success());
        path
    }

    fn wait_until(limit: Duration, mut ok: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if ok() {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        ok()
    }

    /// Runs the real input loop on `url` until pictures (and sound, when
    /// `want_sound`) have arrived, then stops it.
    fn run_on(url: &str, want_sound: bool) -> (Arc<InputRt>, bool, bool) {
        run_with(url, want_sound, None)
    }

    fn run_with(url: &str, want_sound: bool, card: Option<Hardware>) -> (Arc<InputRt>, bool, bool) {
        let rt = InputRt::new(true, true);
        let worker = rt.clone();
        let args = vec!["-i".to_string(), url.to_string()];
        let run = thread::spawn(move || run_capture(&worker, args, 320, 240, 25, card));
        let pictures = wait_until(Duration::from_secs(20), || rt.latest().is_some());
        let sound = !want_sound
            || wait_until(Duration::from_secs(10), || rt.audio.as_ref().is_some_and(|a| a.queued() > 4_800));
        rt.shutdown();
        run.join().unwrap();
        (rt, pictures, sound)
    }

    #[test]
    fn a_video_only_stream_gives_pictures() {
        if !have_ffmpeg() {
            return;
        }
        let path = local_stream(false);
        let (rt, pictures, _) = run_on(path.to_str().unwrap(), false);
        let _ = std::fs::remove_file(&path);
        assert!(pictures, "a stream with no sound showed nothing");
        assert!(
            rt.launches.load(Ordering::Relaxed) >= 2,
            "the refused sound output should have cost one restart"
        );
    }

    /// The refused sound output is no fault of the card: the input stays on
    /// it. The refusal is read from the log on another thread, so the check
    /// must wait for that thread; run a few times, as a lost race is rare.
    /// `-hwaccel none` stands for a card, so this runs on any machine.
    #[test]
    fn a_video_only_stream_leaves_the_card_state_alone() {
        if !have_ffmpeg() {
            return;
        }
        const CARD: Hardware = &["-hwaccel", "none"];
        let path = local_stream(false);
        for round in 0..5 {
            let (rt, pictures, _) = run_with(path.to_str().unwrap(), false, Some(CARD));
            assert!(pictures, "round {round}: a stream with no sound showed nothing");
            assert!(
                rt.hardware.load(Ordering::Relaxed),
                "round {round}: the refused sound output moved the input off the card"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// A slow reader of the log is still waited for.
    #[test]
    fn the_log_is_read_to_its_end_before_it_is_judged() {
        if !have_ffmpeg() {
            return;
        }
        let path = local_stream(false);
        let rt = InputRt::new(true, true);
        let mut child = ffmpeg()
            .args(["-i", path.to_str().unwrap(), "-map", "0:v:0", "-f", "null", "-"])
            .args(["-map", "0:a:0?", "-f", "s16le", "tcp://127.0.0.1:9"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ffmpeg on the path");
        let seen = Arc::new(AtomicBool::new(false));
        let mark = seen.clone();
        let (_, reader) = watch_log_noting(&rt, &mut child, move |line| {
            if lacks_audio_stream(line) {
                thread::sleep(Duration::from_millis(300));
                mark.store(true, Ordering::Relaxed);
            }
        });
        let _ = child.wait();
        log_read_to_end(reader, Duration::from_secs(3));
        let _ = std::fs::remove_file(&path);
        assert!(seen.load(Ordering::Relaxed), "the refusal was judged before it was read");
    }

    #[test]
    fn a_stream_with_sound_still_gives_pictures_and_sound() {
        if !have_ffmpeg() {
            return;
        }
        let path = local_stream(true);
        let (_rt, pictures, sound) = run_on(path.to_str().unwrap(), true);
        let _ = std::fs::remove_file(&path);
        assert!(pictures, "a stream with sound showed nothing");
        assert!(sound, "a stream with sound gave no sound");
    }
}

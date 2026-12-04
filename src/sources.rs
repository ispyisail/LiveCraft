//! Live inputs. Each runs on its own thread and publishes its latest frame;
//! nothing waits on a slow source. Files, cameras, the screen and microphones
//! are decoded by an ffmpeg process that already scales to the output size.

use crate::decode::{self, Hardware};
use crate::deinterlace::{self, Origin};
use crate::frame::Frame;
use crate::model::{Deinterlace, Input, Kind, ListItem, TitleObject, TitleStyle};
use crate::netvideo::{self, Net};
use crate::nv12::{Matrix, Nv12};
use crate::playout::{self, Playout};
use crate::titles::{self, Stroke};
use crate::{playback, text};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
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
    /// Stereo frames pushed and taken out since the last `clear`, so the
    /// place of the next one in the stream is known (see `playout`).
    counts: [AtomicU64; 2],
}

impl Ring {
    pub fn new(seconds: f32) -> Self {
        let cap = (AUDIO_RATE as f32 * 2.0 * seconds) as usize;
        Self { q: Mutex::new(VecDeque::with_capacity(cap)), cap, counts: Default::default() }
    }

    /// Frames pushed in all, and frames that left it (pulled, discarded or dropped).
    pub fn pushed(&self) -> u64 {
        self.counts[0].load(Ordering::Relaxed)
    }

    pub fn left(&self) -> u64 {
        self.counts[1].load(Ordering::Relaxed)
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
        self.counts[1].fetch_add(n as u64 / 2, Ordering::Relaxed);
    }

    /// Adds samples, dropping the oldest if the reader fell behind.
    pub fn push(&self, s: &[f32]) {
        let mut q = self.q.lock().unwrap();
        q.extend(s.iter().copied());
        let extra = q.len().saturating_sub(self.cap);
        q.drain(..extra);
        self.counts[0].fetch_add(s.len() as u64 / 2, Ordering::Relaxed);
        self.counts[1].fetch_add(extra as u64 / 2, Ordering::Relaxed);
    }

    /// Fills `out`, padding with silence on underrun.
    pub fn pull(&self, out: &mut [f32]) {
        let mut q = self.q.lock().unwrap();
        let n = out.len().min(q.len());
        for v in out.iter_mut() {
            *v = q.pop_front().unwrap_or(0.0);
        }
        self.counts[1].fetch_add(n as u64 / 2, Ordering::Relaxed);
    }

    pub fn clear(&self) {
        let mut q = self.q.lock().unwrap();
        q.clear();
        self.counts.iter().for_each(|c| c.store(0, Ordering::Relaxed));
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

/// What `InputRt::matrix` holds: the log has not said yet, or BT.709, or BT.601.
const MATRIX_UNKNOWN: u8 = 0;
const MATRIX_BT709: u8 = 1;
const MATRIX_BT601: u8 = 2;

/// An input's latest picture, as its source made it. A decoder's ffmpeg pipes
/// NV12 (see `Pipe`), which the mixer turns into RGBA where it is drawn:
/// on the card, or once per picture on the processor. Everything else is RGBA.
#[derive(Clone)]
pub enum InputPicture {
    Rgba(Arc<Frame>),
    Nv12(Arc<Nv12>),
}

impl InputPicture {
    /// Bytes of picture data held.
    pub fn bytes(&self) -> usize {
        match self {
            Self::Rgba(f) => f.data.len(),
            Self::Nv12(n) => n.data.len(),
        }
    }
}

/// Running state of one input, shared with the mixer and the UI.
pub struct InputRt {
    pub frame: Mutex<Option<InputPicture>>,
    /// The matrix the decoder's pictures are in, as one of `MATRIX_*`: read
    /// from ffmpeg's log as it opens the source.
    matrix: AtomicU8,
    /// The source's size as the log gave it, width and height in the two
    /// halves, 0 until it has.
    source_size: AtomicU64,
    /// The mixer composes on the card: what a decoder started now pipes. See `Pipe`.
    pub(crate) on_card: AtomicBool,
    /// The input's `Deinterlace` setting, as `deinterlace()` reads it.
    deinterlace: AtomicU8,
    /// The RGBA made of the NV12 picture last asked for, for those who need it.
    converted: Mutex<Option<(Weak<Nv12>, Arc<Frame>)>>,
    pub seq: AtomicU64,
    pub stop: AtomicBool,
    pub status: Mutex<Option<String>>,
    /// Something worth knowing about a source that works, such as the mode a
    /// camera was opened in when it is not the show's.
    pub note: Mutex<Option<String>>,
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
    /// When a new picture last arrived, in milliseconds on `clock_ms`.
    last_pic_ms: AtomicU64,
    /// The input is one that should be moving right now, as the mixer last
    /// judged it. Lets "no signal" count only from when it should have moved.
    signal_watched: AtomicBool,
    children: Mutex<Vec<Child>>,
    /// Only a live network input: its picture and sound are played by stream
    /// time rather than as they arrive. `latest` and `seq` then follow it.
    pub(crate) playout: Option<Mutex<Playout>>,
}

/// How long a watched input may send no new picture before it counts as
/// having no signal. Long enough for a slow frame rate and a network hiccup,
/// short enough to be seen before an operator cuts to it.
pub const NO_SIGNAL_AFTER_MS: u64 = 2_000;

/// Watches when a session's pictures arrive, to tell a source that is still
/// sending from one that went quiet and then closed. When a stream dies, ffmpeg
/// waits for its own timeout and then flushes the last picture again on the
/// way out; that late picture must not count as the signal coming back.
struct QuietTail {
    last: Option<u64>,
    /// When the last picture before the latest quiet spell arrived.
    before_quiet: Option<u64>,
    since_quiet: u32,
}

/// A gap this long between two pictures is a quiet spell, not jitter.
const QUIET_GAP_MS: u64 = 1_000;

impl QuietTail {
    fn new() -> Self {
        Self { last: None, before_quiet: None, since_quiet: 0 }
    }

    fn picture(&mut self, now: u64) {
        if let Some(last) = self.last.filter(|&l| now.saturating_sub(l) >= QUIET_GAP_MS) {
            (self.before_quiet, self.since_quiet) = (Some(last), 0);
        }
        self.since_quiet += 1;
        self.last = Some(now);
    }

    /// Once the session has ended: when its pictures really stopped, if all it
    /// sent after its last quiet spell was less than a second of pictures.
    fn stopped_at(&self, fps: u32) -> Option<u64> {
        self.before_quiet.filter(|_| self.since_quiet <= fps.max(1))
    }
}

/// Milliseconds on a clock that never goes back. It starts an hour in, so a
/// stamp can always be set further in the past than the process has run.
fn clock_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    3_600_000 + START.get_or_init(Instant::now).elapsed().as_millis() as u64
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
            matrix: AtomicU8::new(MATRIX_UNKNOWN),
            source_size: AtomicU64::new(0),
            on_card: AtomicBool::new(ON_CARD.load(Ordering::Relaxed)),
            deinterlace: AtomicU8::new(0),
            converted: Mutex::new(None),
            seq: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            status: Mutex::new(None),
            note: Mutex::new(None),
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
            last_pic_ms: AtomicU64::new(clock_ms()),
            signal_watched: AtomicBool::new(false),
            children: Mutex::new(Vec::new()),
            playout: None,
        })
    }

    /// A live network input, played by stream time. Its ring holds more than
    /// others', for the latency it may need (`playout`).
    pub(crate) fn for_network(fps: u32, buffer_ms: u32) -> Arc<Self> {
        let mut rt = Self::build(Some(Ring::new(2.5)), true, None);
        Arc::get_mut(&mut rt).unwrap().playout = Some(Mutex::new(Playout::new(fps, buffer_ms)));
        rt
    }

    /// The latest picture as RGBA, whatever the source made it as. An NV12
    /// one is converted once and kept while it is the latest asked for.
    pub fn latest(&self) -> Option<Arc<Frame>> {
        match self.latest_picture()? {
            InputPicture::Rgba(f) => Some(f),
            InputPicture::Nv12(n) => Some(self.rgba_of(&n)),
        }
    }

    /// The latest picture in the form it came in.
    pub fn latest_picture(&self) -> Option<InputPicture> {
        // A network input played by stream time shows the picture due now.
        // Before the first picture reaches `P` there is none shown; then
        // `frame` is only what the input was seeded with (a placeholder), as
        // `publish` never writes it for a played-out input.
        if let Some(p) = &self.playout
            && let Some(shown) = Playout::locked(p, |p| p.shown(playout::clock()))
        {
            return Some(shown);
        }
        self.frame.lock().unwrap().clone()
    }

    /// `n` as RGBA on the processor, made once however many ask.
    pub fn rgba_of(&self, n: &Arc<Nv12>) -> Arc<Frame> {
        let mut slot = self.converted.lock().unwrap();
        if let Some((from, f)) = &*slot
            && std::ptr::eq(from.as_ptr(), Arc::as_ptr(n))
        {
            return f.clone();
        }
        let mut f = Frame::for_overwrite(n.w, n.h);
        n.to_rgba(&mut f);
        let f = Arc::new(f);
        *slot = Some((Arc::downgrade(n), f.clone()));
        f
    }

    /// What the decoder said its pictures are in, once it has.
    pub(crate) fn set_matrix(&self, m: Matrix) {
        self.matrix.store(if m == Matrix::Bt601 { MATRIX_BT601 } else { MATRIX_BT709 }, Ordering::Relaxed);
    }

    /// The matrix to read the decoder's pictures in: what it said, and BT.709
    /// for the first pictures if its log is late.
    fn matrix(&self) -> Matrix {
        if self.matrix.load(Ordering::Relaxed) == MATRIX_BT601 { Matrix::Bt601 } else { Matrix::Bt709 }
    }

    pub(crate) fn set_deinterlace(&self, d: Deinterlace) {
        let n = match d {
            Deinterlace::Auto => 0,
            Deinterlace::On => 1,
            Deinterlace::Off => 2,
        };
        self.deinterlace.store(n, Ordering::Relaxed);
    }

    /// What the input's setting was when its source started.
    pub(crate) fn deinterlace(&self) -> Deinterlace {
        match self.deinterlace.load(Ordering::Relaxed) {
            1 => Deinterlace::On,
            2 => Deinterlace::Off,
            _ => Deinterlace::Auto,
        }
    }

    pub fn seq(&self) -> u64 {
        let own = self.seq.load(Ordering::Acquire);
        own + self.playout.as_ref().map_or(0, |p| Playout::locked(p, |p| p.changes(playout::clock())))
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

    pub fn note(&self) -> Option<String> {
        self.note.lock().unwrap().clone()
    }

    pub(crate) fn set_note(&self, note: Option<String>) {
        *self.note.lock().unwrap() = note;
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
            (Some(InputPicture::Rgba(a)), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            *slot = f.map(InputPicture::Rgba);
            self.seq.fetch_add(1, Ordering::Release);
            self.last_pic_ms.store(clock_ms(), Ordering::Relaxed);
        }
    }

    /// Told by the mixer, each tick, whether this input should be sending
    /// pictures now (a live source, or a file that is playing). The wait
    /// starts when it becomes so: a clip resumed after a long pause is not
    /// late, and neither is a source nobody expected anything from.
    pub fn watch_signal(&self, watched: bool) {
        self.watch_signal_at(watched, clock_ms());
    }

    fn watch_signal_at(&self, watched: bool, now: u64) {
        if self.signal_watched.swap(watched, Ordering::Relaxed) != watched && watched {
            self.last_pic_ms.fetch_max(now, Ordering::Relaxed);
        }
    }

    /// Puts the last new picture back to `ms`, for a session that has ended:
    /// what it sent after going quiet was its last picture repeated as it
    /// closed, not a sign of life.
    fn picture_lost_at(&self, ms: u64) {
        self.last_pic_ms.fetch_min(ms, Ordering::Relaxed);
    }

    /// For tests: makes the last picture `ms` older than it is.
    #[cfg(test)]
    pub(crate) fn age_picture(&self, ms: u64) {
        let was = self.last_pic_ms.load(Ordering::Relaxed);
        self.last_pic_ms.store(was.saturating_sub(ms), Ordering::Relaxed);
    }

    /// For tests: whether the mixer has judged this input one to watch.
    #[cfg(test)]
    pub(crate) fn signal_is_watched(&self) -> bool {
        self.signal_watched.load(Ordering::Relaxed)
    }

    /// Whole seconds without a new picture, once that is long enough to
    /// matter and the input is one that should be moving. The last picture
    /// stays in place: this only says it is no longer fresh.
    pub fn no_signal_secs(&self) -> Option<u64> {
        self.no_signal_secs_at(clock_ms())
    }

    fn no_signal_secs_at(&self, now: u64) -> Option<u64> {
        if !self.signal_watched.load(Ordering::Relaxed) {
            return None;
        }
        let quiet = now.saturating_sub(self.last_pic_ms.load(Ordering::Relaxed));
        (quiet >= NO_SIGNAL_AFTER_MS).then_some(quiet / 1000)
    }

    /// Returns the buffer it replaced when nobody else still uses it.
    pub fn publish(&self, f: Frame) -> Option<Frame> {
        self.last_pic_ms.store(clock_ms(), Ordering::Relaxed);
        if let Some(p) = &self.playout {
            return Playout::locked(p, |p| p.picture(playout::clock(), InputPicture::Rgba(Arc::new(f))));
        }
        let old = self.frame.lock().unwrap().replace(InputPicture::Rgba(Arc::new(f)));
        self.seq.fetch_add(1, Ordering::Release);
        match old {
            Some(InputPicture::Rgba(a)) => Arc::try_unwrap(a).ok(),
            _ => None,
        }
    }

    /// `publish` for a picture the decoder piped as NV12, read in the matrix
    /// its log named.
    pub(crate) fn publish_nv12(&self, mut n: Nv12) -> Option<Nv12> {
        self.last_pic_ms.store(clock_ms(), Ordering::Relaxed);
        n.matrix = self.matrix();
        let size = self.source_size.load(Ordering::Relaxed);
        if size != 0 {
            n.fit = crate::nv12::fitted((size >> 32) as usize, (size & 0xffff_ffff) as usize, n.w, n.h);
        }
        if let Some(p) = &self.playout {
            // The playout keeps RGBA buffers for reuse only; an NV12 one is
            // made anew, which costs an allocation, not a copy.
            Playout::locked(p, |p| p.picture(playout::clock(), InputPicture::Nv12(Arc::new(n))));
            return None;
        }
        let old = self.frame.lock().unwrap().replace(InputPicture::Nv12(Arc::new(n)));
        self.seq.fetch_add(1, Ordering::Release);
        match old {
            Some(InputPicture::Nv12(a)) => Arc::try_unwrap(a).ok(),
            _ => None,
        }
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

    /// How the decoders stand, for the log: exit status, or "still running".
    pub(crate) fn exit_note(&self) -> String {
        let mut children = self.children.lock().unwrap();
        let notes: Vec<String> = children
            .iter_mut()
            .map(|c| match c.try_wait() {
                Ok(Some(status)) => format!("exited, {status}"),
                Ok(None) => "still running".into(),
                Err(e) => format!("state unknown: {e}"),
            })
            .collect();
        if notes.is_empty() { "no process".into() } else { notes.join(", ") }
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

/// How long ffmpeg may analyse a live network stream before it gives it.
/// Left to its 5 s, it held back the first picture that long and then gave
/// all the sound it had read at once. The stream's own description still
/// has to be read, so the probe is shortened, not skipped: with too few
/// bytes ffmpeg does not find the sound's rate at all. A stream that has
/// sent no key picture yet is still waited for.
fn live_probe() -> [&'static str; 2] {
    ["-analyzeduration", "500000"]
}

/// What an input's ffmpeg pipes: RGBA is 4 bytes a pixel and costs ffmpeg a
/// conversion on the processor, NV12 is 1.5 bytes and no conversion at all
/// (the mixer makes the RGBA where it draws, see `InputPicture`). The choice
/// is made here, for every input that has a decoder:
///
/// - NV12 only while the mixer composes on the graphics card (`on_card`):
///   the processor's compositor works on RGBA, so with no card, or a lost
///   one, inputs started from then on pipe RGBA as before. A source already
///   running when the card is lost keeps piping NV12 until it restarts, and
///   is converted on the processor meanwhile.
/// - NV12 when the picture has no alpha. A source that does not fill the
///   picture (a 4:3 camera in a 16:9 project) leaves bars, which are
///   transparent as in the RGBA chain: the picture carries where it lies
///   (`Nv12::fit`, worked out from the size in ffmpeg's log).
/// - RGBA for everything else: a file with an alpha channel (or one not
///   known yet), image sequences, DVDs, replays.
///
/// Pictures without whole chroma blocks (an odd size) stay RGBA.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pipe {
    Rgba,
    Nv12,
}

/// Whether the mixer composes on the card, for inputs started before it
/// has said otherwise: the processor is assumed until the mixer says it is
/// the card (its first tick), so a PC with no card never pipes NV12. A live
/// capture started on the assumption restarts then (see `run_capture`).
static ON_CARD: AtomicBool = AtomicBool::new(false);

/// The mixer's word on whether it composes on the card, for the inputs
/// started from now on and (see `InputRt::on_card`) those running.
pub(crate) fn composing_on_card(on: bool, rts: impl IntoIterator<Item = Arc<InputRt>>) {
    ON_CARD.store(on, Ordering::Relaxed);
    tell_inputs(on, rts);
}

/// `composing_on_card` for the inputs alone, leaving what later ones start with.
fn tell_inputs(on: bool, rts: impl IntoIterator<Item = Arc<InputRt>>) {
    for rt in rts {
        rt.on_card.store(on, Ordering::Relaxed);
    }
}

impl Pipe {
    /// A camera, stream or screen: no alpha.
    pub fn live(on_card: bool, w: usize, h: usize) -> Pipe {
        if on_card && w.is_multiple_of(2) && h.is_multiple_of(2) && w >= 2 && h >= 2 {
            Pipe::Nv12
        } else {
            Pipe::Rgba
        }
    }

    /// A file, once ffprobe has said what it holds: a picture with no alpha.
    pub fn file(on_card: bool, look: Option<&decode::Look>, w: usize, h: usize) -> Pipe {
        match look {
            Some(l) if l.opaque => Pipe::live(on_card, w, h),
            _ => Pipe::Rgba,
        }
    }

    pub fn pix_fmt(self) -> &'static str {
        match self {
            Pipe::Rgba => "rgba",
            Pipe::Nv12 => "nv12",
        }
    }

    pub fn bytes(self, w: usize, h: usize) -> usize {
        match self {
            Pipe::Rgba => w * h * 4,
            Pipe::Nv12 => w * h + w * h / 2,
        }
    }
}

/// The buffer a pipe is read into, then handed to the input.
pub(crate) enum Slot {
    Rgba(Frame),
    Nv12(Nv12),
}

impl Slot {
    pub fn new(pipe: Pipe, w: usize, h: usize) -> Slot {
        match pipe {
            Pipe::Rgba => Slot::Rgba(Frame::new(w, h)),
            Pipe::Nv12 => Slot::Nv12(Nv12::for_overwrite(w, h)),
        }
    }

    /// Where the next picture is read to.
    pub fn bytes(&mut self) -> &mut [u8] {
        match self {
            Slot::Rgba(f) => &mut f.data,
            Slot::Nv12(n) => &mut n.data,
        }
    }

    /// Shows the picture, and returns what is free to be read into next.
    pub fn publish(self, rt: &InputRt, w: usize, h: usize) -> Slot {
        match self {
            Slot::Rgba(f) => Slot::Rgba(rt.publish(f).unwrap_or_else(|| Frame::new(w, h))),
            Slot::Nv12(n) => Slot::Nv12(rt.publish_nv12(n).unwrap_or_else(|| Nv12::for_overwrite(w, h))),
        }
    }
}

pub(crate) fn fit_filter(w: usize, h: usize, fps: u32, pipe: Pipe) -> String {
    format!("fps={fps},{}", fit_scale(w, h, pipe))
}

/// What an input's ffmpeg does to a picture: deinterlaces it when the
/// input's setting and its source (`origin`) call for it, then fits it as
/// `fit_filter` does. The deinterlacer comes first, as it needs the
/// source's own fields: scaling or changing the rate would blur them.
pub(crate) fn input_filter(
    w: usize,
    h: usize,
    fps: u32,
    pipe: Pipe,
    setting: Deinterlace,
    origin: Option<Origin>,
) -> String {
    with_deinterlace(fit_filter(w, h, fps, pipe), fps, setting, origin)
}

/// `fit` with the deinterlacer the setting asks for in front of it.
pub(crate) fn with_deinterlace(
    fit: String,
    fps: u32,
    setting: Deinterlace,
    origin: Option<Origin>,
) -> String {
    match origin.and_then(|o| deinterlace::filter(setting, o, fps)) {
        Some(d) => format!("{d},{fit}"),
        None => fit,
    }
}

/// Fits a picture into `w`×`h` without touching its timing. NV12 stays in
/// the matrix of the source (read from the log, see `Matrix`), brought to
/// limited range: ffmpeg then only repacks it, where a conversion to another
/// matrix costs it more than the RGBA chain did.
pub(crate) fn fit_scale(w: usize, h: usize, pipe: Pipe) -> String {
    match pipe {
        Pipe::Rgba => format!(
            "scale={w}:{h}:force_original_aspect_ratio=decrease:flags=fast_bilinear,\
             format=rgba,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black@0"
        ),
        Pipe::Nv12 => format!(
            "scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:\
             flags=fast_bilinear:out_range=tv,format=nv12,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2"
        ),
    }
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
    } else if let Kind::Network { url, buffer_ms } = &input.kind
        && !crate::audio::may_run_ahead(url)
    {
        InputRt::for_network(fps, *buffer_ms)
    } else {
        InputRt::new(has_audio, !waits)
    };
    rt.set_deinterlace(input.deinterlace);
    *rt.frame.lock().unwrap() = seed.map(InputPicture::Rgba);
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
        Kind::Camera { device, mode, .. } => run_camera(&rt, &device, &mode, w, h, fps),
        Kind::Network { url, buffer_ms } => {
            let mut args: Vec<String> = Vec::new();
            if url.starts_with("rtsp://") {
                args.extend(["-rtsp_transport".into(), "tcp".into()]);
            }
            if buffer_ms == 0 {
                args.extend(["-fflags".into(), "nobuffer".into(), "-flags".into(), "low_delay".into()]);
            }
            args.extend(live_probe().map(String::from));
            args.extend(["-i".into(), url]);
            run_capture_as(&rt, args, w, h, fps, card, Some(Origin::Stream));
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
    // A new process may open another source: its log says again.
    rt.matrix.store(MATRIX_UNKNOWN, Ordering::Relaxed);
    rt.source_size.store(0, Ordering::Relaxed);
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
                // The first picture stream opened tells what the pipe's NV12 is in.
                if !in_output
                    && rt.matrix.load(Ordering::Relaxed) == MATRIX_UNKNOWN
                    && let Some(m) = Matrix::from_stream_line(&line)
                {
                    rt.set_matrix(m);
                    if let Some((sw, sh)) = crate::nv12::stream_size(&line) {
                        rt.source_size.store(((sw as u64) << 32) | sh as u64, Ordering::Relaxed);
                    }
                }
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

/// Why a session ended, for the log: a restart should never be a mystery.
fn restart_reason(stalled: bool, got_any: bool, exit: &str) -> String {
    if stalled {
        format!("no new picture for {} s (stall guard)", CARD_STALL.as_secs())
    } else if got_any {
        format!("the decoder closed its output ({exit})")
    } else {
        format!("the decoder ended before any picture ({exit})")
    }
}

/// An ffmpeg log line without a passphrase in it.
fn plain_line(line: &str) -> String {
    let mut out = String::new();
    let mut rest = line;
    while let Some(i) = rest.find("passphrase=") {
        out.push_str(&rest[..i]);
        out.push_str("passphrase=***");
        let tail = &rest[i..];
        rest = tail.find(['&', ' ', '\'', '"']).map_or("", |j| &tail[j..]);
    }
    out.push_str(rest);
    out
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

/// A camera, opened at the show's size and rate when it offers them. The
/// device is asked what it can do here, on the input's own thread: the mixer
/// never waits for it.
fn run_camera(rt: &Arc<InputRt>, device: &str, mode: &str, w: usize, h: usize, fps: u32) {
    let plain = crate::platform::camera_input(device);
    // Only DirectShow lists modes; elsewhere the device is opened as before.
    if !cfg!(windows) {
        return run_capture(rt, plain, w, h, fps, None);
    }
    rt.set_status(t!("sources.reading_modes"));
    let modes = crate::capture_mode::modes(device);
    rt.clear_status();
    if rt.stopped() {
        return;
    }
    let want = crate::capture_mode::Want { w: w as u32, h: h as u32, fps: fps as f64 };
    let plan = crate::capture_mode::plan(&modes, want, mode);
    let with_mode = crate::capture_mode::with_options(&plain, &plan.options);
    run_capture_with(rt, with_mode, Some(plain), plan.note, w, h, fps, None, Some(Origin::Capture));
}

pub(crate) fn run_capture(
    rt: &Arc<InputRt>,
    input_args: Vec<String>,
    w: usize,
    h: usize,
    fps: u32,
    card: Option<Hardware>,
) {
    run_capture_as(rt, input_args, w, h, fps, card, None);
}

/// `run_capture` for a source that may be interlaced: `origin` says how
/// its pictures can be told so (see `deinterlace`); none leaves them alone.
pub(crate) fn run_capture_as(
    rt: &Arc<InputRt>,
    input_args: Vec<String>,
    w: usize,
    h: usize,
    fps: u32,
    card: Option<Hardware>,
    origin: Option<Origin>,
) {
    run_capture_with(rt, input_args, None, None, w, h, fps, card, origin);
}

/// `fallback` is tried at once, once, when a session with `input_args` ends
/// before any picture; `note` is shown while `input_args` are in use.
#[allow(clippy::too_many_arguments)]
fn run_capture_with(
    rt: &Arc<InputRt>,
    input_args: Vec<String>,
    fallback: Option<Vec<String>>,
    note: Option<String>,
    w: usize,
    h: usize,
    fps: u32,
    card: Option<Hardware>,
    origin: Option<Origin>,
) {
    let mut state = CardState::new(card.is_some());
    let mut tries = crate::capture_mode::Fallback::new(fallback.is_some());
    // Set once a stream proves to carry no sound. It is kept until the input
    // starts again, which is when the URL or source may have changed. A stream
    // whose sound starts later than ffmpeg's probe also counts as silent, and
    // stays so until then.
    let mut no_audio = false;
    while !rt.stopped() {
        let pipe = Pipe::live(rt.on_card.load(Ordering::Relaxed), w, h);
        let size = pipe.bytes(w, h);
        let session_card = card.filter(|_| state.on_card);
        let plain = tries.plain();
        let input_args = match (&fallback, plain) {
            (Some(plain_args), true) => plain_args,
            _ => &input_args,
        };
        rt.set_note(if plain { Some(t!("sources.camera_mode_default").to_string()) } else { note.clone() });
        let mut cmd = ffmpeg();
        cmd.args(session_card.unwrap_or_default());
        rt.hardware.store(session_card.is_some(), Ordering::Relaxed);
        cmd.args(input_args);
        // A network input played by stream time (`playout`) has its pictures
        // and sound laid on one clock from zero, gaps filled: picture n is
        // at n / fps and sound frame m at m / 48000, whatever the sender's
        // muxing, which is what the play position steers by.
        let timed = rt.playout.is_some();
        if let Some(p) = &rt.playout {
            // Together: the ring's counts and the playout's are one position.
            Playout::locked(p, |p| p.reset());
            if let Some(r) = &rt.audio {
                r.clear();
            }
        }
        let vf = if timed {
            let fit = format!("fps={fps}:start_time=0,{}", fit_scale(w, h, pipe));
            with_deinterlace(fit, fps, rt.deinterlace(), origin)
        } else {
            input_filter(w, h, fps, pipe, rt.deinterlace(), origin)
        };
        cmd.args(["-map", "0:v:0", "-vf", &vf]);
        if timed {
            cmd.args(["-fps_mode", "cfr"]);
        }
        cmd.args(["-f", "rawvideo", "-pix_fmt", pipe.pix_fmt(), "pipe:1"]);
        // Sound leaves over a local socket: stdout already carries pictures.
        let audio_port =
            if rt.audio.is_some() && !no_audio { TcpListener::bind("127.0.0.1:0").ok() } else { None };
        let sends_audio = audio_port.is_some();
        if let Some(port) = audio_port.as_ref().and_then(|l| l.local_addr().ok()).map(|a| a.port()) {
            cmd.args(["-map", "0:a:0?"]);
            if timed {
                cmd.args(["-af", "aresample=async=1:first_pts=0"]);
            }
            cmd.args(["-f", "s16le", "-ar", "48000", "-ac", "2"]);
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
        let began = Instant::now();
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
        let mut buf = Slot::new(pipe, w, h);
        let (mut got_any, mut switched) = (false, false);
        let mut tail = QuietTail::new();
        while !rt.stopped() {
            if out.read_exact(&mut buf.bytes()[..size]).is_err() {
                break;
            }
            if !got_any {
                got_any = true;
                rt.clear_status();
            }
            tail.picture(clock_ms());
            buf = buf.publish(rt, w, h);
            // The mixer found the card after this started on RGBA: start
            // again to pipe NV12, which is no loss of the source.
            if pipe == Pipe::Rgba && Pipe::live(rt.on_card.load(Ordering::Relaxed), w, h) == Pipe::Nv12 {
                switched = true;
                break;
            }
        }
        over.store(true, Ordering::Relaxed);
        let exit = rt.exit_note();
        rt.kill_children();
        if rt.stopped() {
            return;
        }
        if let Some(at) = tail.stopped_at(fps) {
            rt.picture_lost_at(at);
        }
        if switched {
            continue;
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
        if tries.after(got_any) {
            continue;
        }
        let stalled = stalled.is_some_and(|s| s.load(Ordering::Relaxed));
        let next = state.after(session_card.is_some(), got_any, stalled);
        eprintln!(
            "input restart (start #{}): {} (on card: {}, ran {:.1} s, next: {:?}); last ffmpeg line: {}",
            rt.launches.load(Ordering::Relaxed),
            restart_reason(stalled, got_any, &exit),
            session_card.is_some(),
            began.elapsed().as_secs_f32(),
            next,
            plain_line(&log.lock().unwrap()),
        );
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
        if let Some(p) = &rt.playout {
            Playout::locked(p, |p| p.sound(playout::clock(), ring.pushed()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An input that sends pictures, as the mixer has judged it, and the
    /// moment its last one arrived on `clock_ms`.
    fn watched_input() -> (Arc<InputRt>, u64) {
        let rt = InputRt::new(false, true);
        rt.watch_signal(true);
        rt.publish(Frame::solid(2, 2, [9, 9, 9]));
        let at = rt.last_pic_ms.load(Ordering::Relaxed);
        (rt, at)
    }

    #[test]
    fn a_live_input_has_no_signal_after_two_quiet_seconds_and_recovers() {
        let (rt, at) = watched_input();
        assert_eq!(rt.no_signal_secs_at(at), None);
        assert_eq!(rt.no_signal_secs_at(at + NO_SIGNAL_AFTER_MS - 1), None, "not yet");
        assert_eq!(rt.no_signal_secs_at(at + NO_SIGNAL_AFTER_MS), Some(2));
        assert_eq!(rt.no_signal_secs_at(at + 12_700), Some(12), "counts whole seconds");
        assert!(rt.latest().is_some(), "the last picture stays");
        // The next picture clears it, however long the silence was.
        rt.age_picture(90_000);
        assert!(rt.no_signal_secs().is_some());
        rt.publish(Frame::solid(2, 2, [1, 1, 1]));
        assert_eq!(rt.no_signal_secs(), None);
    }

    #[test]
    fn a_picture_flushed_as_a_dead_stream_closes_does_not_bring_the_signal_back() {
        let (rt, at) = watched_input();
        // 25 fps for 2 s, then the sender dies; ffmpeg times out 5 s later
        // and flushes the last picture once more as it closes.
        let start = at - 10_000;
        let mut tail = QuietTail::new();
        for i in 0..50 {
            tail.picture(start + i * 40);
        }
        let last_real = start + 49 * 40;
        tail.picture(last_real + 5_000);
        rt.publish(Frame::solid(2, 2, [9, 9, 9]));
        assert_eq!(tail.stopped_at(25), Some(last_real));
        rt.picture_lost_at(last_real);
        assert_eq!(rt.no_signal_secs_at(last_real + 6_000), Some(6), "still no signal");
    }

    #[test]
    fn a_stream_that_came_back_after_a_hiccup_keeps_its_signal() {
        let mut tail = QuietTail::new();
        for i in 0..25 {
            tail.picture(1_000 + i * 40);
        }
        // A 3 s hiccup, then two more seconds of pictures before it ends.
        for i in 0..50 {
            tail.picture(5_000 + i * 40);
        }
        assert_eq!(tail.stopped_at(25), None);
        // A session that never went quiet has nothing to take back either.
        let mut steady = QuietTail::new();
        (0..100).for_each(|i| steady.picture(i * 40));
        assert_eq!(steady.stopped_at(25), None);
    }

    #[test]
    fn a_picture_shown_from_elsewhere_counts_as_a_new_one() {
        let (rt, at) = watched_input();
        rt.age_picture(5_000);
        assert!(rt.no_signal_secs_at(at).is_some());
        rt.show(Some(Arc::new(Frame::solid(2, 2, [3, 3, 3]))));
        assert_eq!(rt.no_signal_secs(), None);
    }

    #[test]
    fn an_input_nobody_expects_pictures_from_never_has_no_signal() {
        // A still image, a title, a paused or finished clip: the mixer does not watch them.
        let rt = InputRt::new(false, false);
        rt.publish(Frame::solid(2, 2, [9, 9, 9]));
        rt.age_picture(600_000);
        rt.watch_signal(false);
        assert_eq!(rt.no_signal_secs_at(clock_ms() + 600_000), None);
    }

    #[test]
    fn a_clip_resumed_after_a_long_pause_is_not_late() {
        let (rt, at) = watched_input();
        rt.watch_signal_at(false, at + 1_000); // paused
        assert_eq!(rt.no_signal_secs_at(at + 60_000), None);
        rt.watch_signal_at(true, at + 60_000); // played again
        assert_eq!(rt.no_signal_secs_at(at + 60_500), None, "the wait starts at the resume");
        assert_eq!(rt.no_signal_secs_at(at + 62_000), Some(2));
    }

    #[test]
    fn what_should_be_moving_is_live_feeds_and_files() {
        let net = Kind::Network { url: String::new(), buffer_ms: 0 };
        let cam = Kind::Camera { device: String::new(), ptz_host: String::new(), mode: String::new() };
        for k in [
            &net,
            &cam,
            &Kind::Screen,
            &Kind::Ndi { source: String::new() },
            &Kind::Omt { source: String::new() },
        ] {
            assert!(k.is_live_feed(), "{}", k.label());
        }
        let file = Kind::Video { path: String::new(), looped: false, mark_in: 0, mark_out: 0, rate: 1.0 };
        assert!(file.is_file_video() && !file.is_live_feed());
        for k in [
            Kind::Bars,
            Kind::Image { path: String::new() },
            Kind::Scene,
            Kind::Replay,
            Kind::Browser { url: String::new(), alpha: false },
        ] {
            assert!(!k.is_live_feed() && !k.is_file_video(), "{}", k.label());
        }
    }

    fn secs(s: u64) -> Next {
        Next::After(Duration::from_secs(s))
    }

    fn have_ffmpeg() -> bool {
        let found = ffmpeg().arg("-version").stdout(Stdio::null()).status().is_ok_and(|s| s.success());
        if !found {
            eprintln!("test sauté : pas de ffmpeg");
        }
        found
    }

    /// Has ffprobe's word on `file` in before it is played: a file starting
    /// only waits a moment for it, and on a busy PC (the full test run) that
    /// moment is too short, which leaves the picture as RGBA.
    fn warm_look(file: &str) {
        decode::ask_ahead(vec![file.to_string()]);
        wait_for("ffprobe's word on the file", || decode::look(file).is_some());
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < until, "{what}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The colour of a source (BT.709 here, as the log of a generated colour
    /// says) comes through a live capture as NV12 and is the colour asked for.
    #[test]
    fn a_live_source_arrives_as_nv12_and_reads_as_its_colour() {
        if !have_ffmpeg() {
            return;
        }
        let rt = InputRt::new(false, true);
        rt.on_card.store(true, Ordering::Relaxed);
        let worker = rt.clone();
        // 1280x720 untagged: HD, so BT.709 by the size. A colour made in 709.
        let args = [
            "-f",
            "lavfi",
            "-i",
            "color=c=0xBF4020:s=1280x720:r=30,format=rgb24,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
        ];
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        thread::spawn(move || run_capture(&worker, args, 640, 360, 30, None));
        wait_for("pictures from the capture", || rt.seq() >= 3);
        let Some(InputPicture::Nv12(n)) = rt.latest_picture() else { panic!("not NV12") };
        assert_eq!((n.w, n.h, n.data.len()), (640, 360, 640 * 360 * 3 / 2));
        assert_eq!(n.matrix, Matrix::Bt709);
        let rgba = rt.rgba_of(&n);
        let mid = (180 * 640 + 320) * 4;
        for (got, want) in rgba.data[mid..mid + 3].iter().zip([0xBF, 0x40, 0x20]) {
            assert!((*got as i32 - want).abs() <= 3, "{:?}", &rgba.data[mid..mid + 3]);
        }
        assert!(Arc::ptr_eq(&rgba, &rt.rgba_of(&n)), "converted once however many ask");
        rt.shutdown();
    }

    /// What is piped follows what composes: NV12 only on the card, and only
    /// for even sizes. A running source is told when that changes.
    /// How much a picture's lines disagree with their neighbours: what combing adds.
    fn comb(n: &Nv12) -> f64 {
        let y = &n.data[..n.w * n.h];
        let mut sum = 0u64;
        for r in 1..n.h - 1 {
            for x in 0..n.w {
                let (a, b, c) =
                    (y[(r - 1) * n.w + x] as i32, y[r * n.w + x] as i32, y[(r + 1) * n.w + x] as i32);
                sum += (2 * b - a - c).unsigned_abs() as u64;
            }
        }
        sum as f64 / ((n.h - 2) * n.w) as f64
    }

    /// The combing of a picture from a camera that gives interlaced pictures with no flag
    /// (as DirectShow does), through the real capture loop.
    fn camera_comb(setting: Deinterlace) -> f64 {
        let rt = InputRt::new(false, true);
        rt.on_card.store(true, Ordering::Relaxed);
        rt.set_deinterlace(setting);
        let worker = rt.clone();
        let source = "testsrc2=s=640x360:r=50,tinterlace=mode=interleave_top,setfield=mode=prog";
        let args = ["-f", "lavfi", "-i", source].iter().map(|s| s.to_string()).collect();
        thread::spawn(move || run_capture_as(&worker, args, 640, 360, 25, None, Some(Origin::Capture)));
        wait_for("pictures from the camera", || rt.seq() >= 30);
        let Some(InputPicture::Nv12(n)) = rt.latest_picture() else { panic!("not NV12") };
        let c = comb(&n);
        rt.shutdown();
        c
    }

    /// An interlaced camera shows combs unless deinterlaced, and the setting is read when its
    /// source starts.
    #[test]
    fn a_camera_input_is_deinterlaced_by_its_setting() {
        if !have_ffmpeg() {
            return;
        }
        let (off, auto, on) =
            (camera_comb(Deinterlace::Off), camera_comb(Deinterlace::Auto), camera_comb(Deinterlace::On));
        eprintln!("comb: off {off:.2}, auto {auto:.2}, on {on:.2}");
        assert!(auto < 0.6 * off, "auto {auto} against off {off}");
        assert!(on < 0.6 * off, "on {on} against off {off}");
    }

    #[test]
    fn nv12_is_piped_only_while_the_card_composes() {
        assert_eq!(Pipe::live(true, 1920, 1080), Pipe::Nv12);
        assert_eq!(Pipe::live(false, 1920, 1080), Pipe::Rgba, "the processor composes RGBA");
        assert_eq!(Pipe::live(true, 1921, 1080), Pipe::Rgba, "no whole chroma blocks");
        let opaque = decode::Look { opaque: true, order: crate::deinterlace::FieldOrder::Unknown, fps: None };
        let alpha = decode::Look { opaque: false, order: crate::deinterlace::FieldOrder::Unknown, fps: None };
        assert_eq!(Pipe::file(true, Some(&opaque), 640, 360), Pipe::Nv12);
        assert_eq!(Pipe::file(false, Some(&opaque), 640, 360), Pipe::Rgba);
        assert_eq!(Pipe::file(true, Some(&alpha), 640, 360), Pipe::Rgba);
        assert_eq!(Pipe::file(true, None, 640, 360), Pipe::Rgba, "unknown is safe");
        let rt = InputRt::new(false, true);
        tell_inputs(false, [rt.clone()]);
        assert!(!rt.on_card.load(Ordering::Relaxed));
        tell_inputs(true, [rt.clone()]);
        assert!(rt.on_card.load(Ordering::Relaxed));
    }

    /// A screen is RGB (`bgr0` from gdigrab): the scaler makes it YUV in
    /// BT.601, which the reader must take it for even at 720 lines and up.
    #[test]
    fn an_rgb_live_source_keeps_its_colour_as_nv12() {
        if !have_ffmpeg() {
            return;
        }
        for colour in ["0xBF4020", "red", "0x2080E0"] {
            let rt = InputRt::new(false, true);
            rt.on_card.store(true, Ordering::Relaxed);
            let worker = rt.clone();
            let args = ["-f", "lavfi", "-i", &format!("color=c={colour}:s=1280x720:r=30,format=bgr0")];
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            thread::spawn(move || run_capture(&worker, args, 640, 360, 30, None));
            wait_for("pictures from the capture", || rt.seq() >= 3);
            let Some(InputPicture::Nv12(n)) = rt.latest_picture() else { panic!("not NV12") };
            assert_eq!(n.matrix, Matrix::Bt601, "{colour}: RGB comes out of the scaler in BT.601");
            let rgba = rt.rgba_of(&n);
            let mid = (180 * 640 + 320) * 4;
            let want = {
                // What the same colour is as RGBA, from the RGBA chain.
                let rt = InputRt::new(false, true);
                let worker = rt.clone();
                let args = ["-f", "lavfi", "-i", &format!("color=c={colour}:s=1280x720:r=30,format=bgr0")];
                let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
                thread::spawn(move || run_capture(&worker, args, 640, 360, 30, None));
                wait_for("pictures from the RGBA chain", || rt.seq() >= 3);
                let f = rt.latest().unwrap();
                rt.shutdown();
                f.data[mid..mid + 3].to_vec()
            };
            for (got, want) in rgba.data[mid..mid + 3].iter().zip(&want) {
                assert!(
                    (*got as i32 - *want as i32).abs() <= 4,
                    "{colour}: {:?} for {want:?}",
                    &rgba.data[mid..mid + 3]
                );
            }
            rt.shutdown();
        }
    }

    /// A capture started before the mixer said it composes on the card is
    /// piped as RGBA, and starts again as NV12 when it does.
    #[test]
    fn a_capture_started_before_the_card_is_known_switches_to_nv12() {
        if !have_ffmpeg() {
            return;
        }
        let rt = InputRt::new(false, true);
        rt.on_card.store(false, Ordering::Relaxed);
        let worker = rt.clone();
        let args = ["-f", "lavfi", "-i", "testsrc2=s=640x360:r=30"];
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        thread::spawn(move || run_capture(&worker, args, 640, 360, 30, None));
        wait_for("pictures from the capture", || rt.seq() >= 3);
        assert!(matches!(rt.latest_picture(), Some(InputPicture::Rgba(_))), "no card: RGBA");
        let launches = rt.launches.load(Ordering::Relaxed);
        tell_inputs(true, [rt.clone()]);
        wait_for("NV12 after the card is found", || {
            matches!(rt.latest_picture(), Some(InputPicture::Nv12(_)))
        });
        assert_eq!(rt.launches.load(Ordering::Relaxed), launches + 1, "restarted once");
        // And once on NV12 it is left alone.
        let seq = rt.seq();
        wait_for("more pictures", || rt.seq() >= seq + 10);
        assert_eq!(rt.launches.load(Ordering::Relaxed), launches + 1);
        rt.shutdown();
    }

    /// A 4:3 picture in a 16:9 output has see-through bars on NV12 as it has
    /// on RGBA, in the same place (to the chroma's even offset), live and from
    /// a file.
    #[test]
    fn the_bars_of_a_picture_that_does_not_fill_the_output_are_clear_on_nv12() {
        if !have_ffmpeg() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-bars-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("boxed.mp4").to_string_lossy().into_owned();
        let made = ffmpeg()
            .args(["-y", "-f", "lavfi", "-i", "testsrc2=s=480x360:r=25:d=1"])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", &file])
            .output()
            .unwrap();
        assert!(made.status.success());
        warm_look(&file);
        let (w, h) = (640, 360);
        // The columns left clear in the middle row.
        let clear =
            |f: &Frame| -> Vec<bool> { (0..w).map(|x| f.data[(h / 2 * w + x) * 4 + 3] == 0).collect() };
        let run = |nv12: bool, live: bool| {
            let rt = InputRt::new(false, true);
            rt.on_card.store(nv12, Ordering::Relaxed);
            let worker = rt.clone();
            let name = file.clone();
            if live {
                let args = vec!["-i".to_string(), name];
                thread::spawn(move || run_capture(&worker, args, w, h, 25, None));
            } else {
                let spec = playback::Spec::file(name, true, 0, 0, 1.0, false);
                thread::spawn(move || playback::run_file(&worker, spec, w, h, 25, None));
            }
            wait_for("pictures", || rt.seq() >= 8);
            // Once the log has been read, which comes before a few pictures.
            let picture = rt.latest_picture();
            assert_eq!(matches!(picture, Some(InputPicture::Nv12(_))), nv12);
            let f = rt.latest().unwrap();
            rt.shutdown();
            f
        };
        let reference = clear(&run(false, true));
        assert!(reference[0] && reference[79] && !reference[81] && !reference[w - 81] && reference[w - 1]);
        for live in [true, false] {
            let bars = clear(&run(true, live));
            let off = bars.iter().zip(&reference).filter(|(a, b)| a != b).count();
            assert!(off <= 2, "live {live}: {off} columns differ from the RGBA chain's bars");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file with alpha stays RGBA, and the pipe really is what the choice says.
    #[test]
    fn a_file_is_piped_as_nv12_only_without_alpha() {
        if !have_ffmpeg() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-pipe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, size: &str, codec: &[&str]| {
            let file = dir.join(name).to_string_lossy().into_owned();
            let made = ffmpeg()
                .args(["-y", "-f", "lavfi", "-i", &format!("testsrc2=s={size}:r=25:d=1")])
                .args(codec)
                .arg(&file)
                .output()
                .unwrap();
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
            file
        };
        let plain = make("plain.mp4", "640x360", &["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
        let boxed = make("boxed.mp4", "480x360", &["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
        let alpha = make(
            "alpha.mov",
            "640x360",
            &["-c:v", "prores_ks", "-profile:v", "4444", "-pix_fmt", "yuva444p10le"],
        );
        for f in [&plain, &boxed, &alpha] {
            warm_look(f);
        }
        let pipe = |file: &str| {
            playback::Spec::file(file.to_string(), false, 0, 0, 1.0, false).pipe_for_test(true, 640, 360)
        };
        assert_eq!(pipe(&plain), Pipe::Nv12);
        assert_eq!(pipe(&boxed), Pipe::Nv12, "its bars are clear, see `Nv12::fit`");
        assert_eq!(pipe(&alpha), Pipe::Rgba, "it has alpha");
        assert_eq!(pipe(&dir.join("missing.mp4").to_string_lossy()), Pipe::Rgba, "unknown is safe");
        // And the file plays, as NV12, through the real player.
        let rt = InputRt::new(false, true);
        rt.on_card.store(true, Ordering::Relaxed);
        let worker = rt.clone();
        let spec = playback::Spec::file(plain, true, 0, 0, 1.0, false);
        thread::spawn(move || playback::run_file(&worker, spec, 640, 360, 25, None));
        wait_for("pictures from the file", || rt.seq() >= 3);
        assert!(matches!(rt.latest_picture(), Some(InputPicture::Nv12(_))));
        rt.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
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
    fn the_reason_for_a_restart_is_stated_and_secrets_are_left_out() {
        assert!(restart_reason(true, true, "x").contains("no new picture"));
        assert!(restart_reason(false, true, "exited, code 1").contains("exited, code 1"));
        assert!(restart_reason(false, false, "x").contains("before any picture"));
        assert_eq!(
            plain_line("Input from srt://h:9?passphrase=hunter2&latency=120 failed"),
            "Input from srt://h:9?passphrase=***&latency=120 failed"
        );
        assert_eq!(
            plain_line("srt://h:9?mode=caller&passphrase=abc"),
            "srt://h:9?mode=caller&passphrase=***"
        );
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

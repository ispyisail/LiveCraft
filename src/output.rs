//! Recording and streaming. One ffmpeg process per output takes raw pictures on
//! stdin and raw sound over a local socket, because stdin is its only pipe.
//! Several destinations at the same quality share one encode through ffmpeg's
//! tee muxer, which costs one encoder instead of five.

use crate::clock::{self, FrameLine, SampleLine};
use crate::frame::Frame;
use crate::hwenc::{self, Use};
use crate::model::AudioPick;
use crate::nv12::{self, Nv12};
use crate::platform::end_process_tree;
use crate::replay::FrameLog;
use crate::sources::{AUDIO_RATE, ffmpeg};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub enum Target {
    /// `split_minutes` above 0 rolls to a new numbered file.
    File {
        path: String,
        split_minutes: u32,
    },
    Rtmp(Vec<String>),
    Srt(String),
    /// A file meant to be read while it is still growing.
    Growing(String),
}

#[derive(Clone)]
pub struct Spec {
    pub label: String,
    pub target: Target,
    pub codec: String,
    /// The output's own size and rate, which may be below the project's.
    pub w: usize,
    pub h: usize,
    pub fps: u32,
    /// Of the pictures fed, one in this many is taken: the project's rate
    /// over `fps`. See `Encoder::due`.
    pub every: u32,
    pub kbps: u32,
    /// A recording may ask for a picture quality (0 to 100) instead of `kbps`.
    /// Only a file takes it: a stream keeps its constant bitrate.
    pub quality: Option<u32>,
    pub audio_kbps: u32,
    pub audio: AudioPick,
}

/// A picture on its way to the pipe, in the format the encoder was started for.
enum Picture {
    Rgba(Arc<Frame>),
    Nv12(Arc<Nv12>),
}

impl Picture {
    fn bytes(&self) -> &[u8] {
        match self {
            Picture::Rgba(f) => &f.data,
            Picture::Nv12(n) => &n.data,
        }
    }
}

pub struct Encoder {
    video: Option<SyncSender<(u64, Picture)>>,
    /// The pipe takes NV12 and ffmpeg is told so: see `Encoder::start_program`.
    nv12: bool,
    /// NV12 pictures made here, kept to be written over once ffmpeg is done
    /// with them: see `push_video`.
    spare: Mutex<Vec<Arc<Nv12>>>,
    audio: Option<SyncSender<(u64, Vec<i16>)>>,
    writers: Option<(JoinHandle<Option<PictureTail>>, JoinHandle<Option<SoundTail>>)>,
    size: (usize, usize),
    fps: u32,
    /// Take one picture fed in this many, and how many were fed.
    every: u32,
    fed: AtomicU64,
    channels: usize,
    pub label: String,
    /// Which destination group of a stream this encoder carries, so that a
    /// restart brings back that group alone.
    pub slot: usize,
    /// The encoder that runs, "automatic" resolved.
    pub codec: String,
    pub pick: AudioPick,
    pub dropped: AtomicU64,
    pub sent: AtomicU64,
    /// Sound per channel, in samples, taken in and refused for lack of room:
    /// set against `sent`, they show picture and sound drifting apart.
    pub audio_sent: AtomicU64,
    pub audio_dropped: Arc<AtomicU64>,
    /// Pictures written again for periods no new one arrived in time for.
    pub repeated: Arc<AtomicU64>,
    /// Pictures in the file so far, repeats included, and sound frames per
    /// channel, silence included: what the file holds, whereas `sent` and
    /// `audio_sent` count what was handed over, and so fall apart from it
    /// as ticks go missing.
    pub video_written: Arc<AtomicU64>,
    pub audio_written: Arc<AtomicU64>,
    /// Pictures of a stream cut after a long stall, with as much sound.
    pub cut: Arc<AtomicU64>,
    /// What finishing added for picture and sound to end together.
    pub padded: Arc<Mutex<Option<Padding>>>,
    failed: Arc<AtomicBool>,
    log: Arc<Mutex<String>>,
    warning: Arc<Mutex<Option<String>>>,
    child: Arc<Mutex<Option<Child>>>,
    pictures: Arc<Mutex<FrameLog>>,
    /// Where the file starts on the shared clock, `NOT_YET` until its first
    /// picture: the file's first picture and first sound frame are both that
    /// moment.
    began: Arc<AtomicU64>,
    end: Arc<End>,
    /// Where the latest sound sent ends on the clock. Sending holds it, so
    /// that a stop sees everything sent before it.
    sound_until: Mutex<u64>,
    /// How to start this output again without its hardware encoder, which is
    /// kept only for one that has such an encoder.
    retry: Option<Spec>,
    /// ffmpeg said its hardware encoder could not start.
    hardware_fault: Arc<AtomicBool>,
    /// ffmpeg's messages are all read: its last words are in `log`.
    log_done: Arc<AtomicBool>,
    began_at: Instant,
    /// The file it writes, and the minutes it is split at, for a recording.
    file: Option<(String, u32)>,
    /// When it was first seen to have failed, for `last_words_in`.
    failed_seen: Mutex<Option<Instant>>,
}

/// How soon after starting an output its hardware encoder may still be found
/// at fault: a later end is the destination's, or a driver that went away
/// with the file half written, which starting over would overwrite.
const FALLBACK_WINDOW: Duration = Duration::from_secs(20);

/// How long an output that failed is left for ffmpeg to finish saying why.
const LAST_WORDS_WAIT: Duration = Duration::from_secs(5);

/// Pictures and sound frames added at the end of a file, and where its
/// picture and sound ended before, in seconds. A stopped file is fed both up
/// to the same picture boundary, so anything added means one of them did not
/// arrive in time.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Padding {
    pub pictures: u64,
    pub samples: u64,
    pub picture_end: f64,
    pub sound_end: f64,
}

/// The most sound kept while a file waits for its first picture, in frames.
/// What comes before that picture is thrown away by its stamp, so a couple of
/// seconds is more than enough, and a mixer that never sends one cannot make
/// it grow without end.
const WAITING_SOUND: usize = 2 * AUDIO_RATE;

/// Keeps `block` for when the file starts, letting the oldest sound go beyond
/// `WAITING_SOUND` frames. `held` is the frames in `waiting`. Returns the
/// frames let go, which are counted as dropped.
fn hold_sound(
    waiting: &mut VecDeque<(u64, Vec<i16>)>,
    held: &mut usize,
    block: (u64, Vec<i16>),
    channels: usize,
) -> u64 {
    *held += block.1.len() / channels;
    waiting.push_back(block);
    let mut gone = 0;
    while *held > WAITING_SOUND {
        let Some((_, old)) = waiting.pop_front() else { break };
        let frames = old.len() / channels;
        *held -= frames;
        gone += frames as u64;
    }
    gone
}

/// Where a file starts, or ends, on the shared clock until it is known.
const NOT_YET: u64 = u64::MAX;

/// Where a stopped output ends. The sound loop makes each block at the start
/// of the time it stands for, the picture loop each picture after composing
/// it, so at any moment the sound is ahead: cut off there, a file had up to
/// two pictures repeated at its end for sound already written. A stopped
/// output keeps being fed instead, until both have reached its end.
struct End {
    /// On the clock: the file's last picture boundary is the first at or after it.
    at: AtomicU64,
    pictures: AtomicBool,
    sound: AtomicBool,
}

impl End {
    fn new() -> Self {
        Self { at: AtomicU64::new(NOT_YET), pictures: AtomicBool::new(false), sound: AtomicBool::new(false) }
    }
}

/// Writes `frames` of silence a second at a time at most: after the machine
/// slept or a virtual machine was paused, the gap can be hours long.
fn write_silence(out: &mut impl Write, frames: u64, channels: usize) -> std::io::Result<()> {
    let chunk = vec![0u8; (frames as usize).min(AUDIO_RATE) * channels * 2];
    let mut left = frames as usize * channels * 2;
    while left > 0 {
        let n = left.min(chunk.len());
        out.write_all(&chunk[..n])?;
        left -= n;
    }
    Ok(())
}

/// What a writer hands back once its queue is empty, so that sound and
/// picture can be brought to the same end before the pipes close.
struct PictureTail {
    pipe: ChildStdin,
    /// The last picture written and the time on the clock it stands for.
    last: Option<(u64, Picture)>,
    frames: u64,
    log: Arc<Mutex<FrameLog>>,
}

struct SoundTail {
    sock: TcpStream,
    samples: u64,
}

/// A writer's result, or `Err` while it is still stuck on its pipe at `deadline`.
fn join_by<T>(job: JoinHandle<Option<T>>, deadline: Instant) -> Result<Option<T>, ()> {
    while !job.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if job.is_finished() { Ok(job.join().ok().flatten()) } else { Err(()) }
}

/// What the shorter of picture and sound lacks to end with the other, once
/// there is a picture to repeat.
fn padding(p: &PictureTail, s: &SoundTail, fps: u32) -> Option<Padding> {
    p.last.as_ref()?;
    let (frames, samples) = clock::even_end(p.frames, s.samples, fps);
    Some(Padding {
        pictures: frames - p.frames,
        samples: samples - s.samples,
        picture_end: p.frames as f64 / fps.max(1) as f64,
        sound_end: s.samples as f64 / AUDIO_RATE as f64,
    })
}

/// Pads the shorter of picture and sound to the end of the other: a file
/// ends with both, not with one of them missing for its last moment.
fn even_ends(mut p: PictureTail, mut s: SoundTail, pad: Padding, channels: usize) {
    let Some((at, last)) = p.last.take() else { return };
    for _ in 0..pad.pictures {
        if p.pipe.write_all(last.bytes()).is_err() {
            return;
        }
        p.log.lock().unwrap().push(clock::instant(at));
    }
    let _ = write_silence(&mut s.sock, pad.samples, channels);
}

/// The BT.709 an editor reads HD pictures as: swscale's own default for RGB
/// to YUV is BT.601, so the conversion and the tags both say 709.
const BT709: [&str; 8] = [
    "-vf",
    "scale=out_color_matrix=bt709:out_range=tv,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv",
    "-colorspace",
    "bt709",
    "-color_primaries",
    "bt709",
    "-color_trc",
    "bt709",
];

/// `BT709` for pictures that already are NV12 made as BT.709 on the card and
/// go to an encoder that takes NV12: nothing to convert, only to say what they are.
const BT709_NV12: [&str; 8] = [
    "-vf",
    "setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv",
    BT709[2],
    BT709[3],
    BT709[4],
    BT709[5],
    BT709[6],
    BT709[7],
];

/// Whether the encoder belongs to a recording profile for editing.
fn is_editing(codec: &str) -> bool {
    matches!(codec, "prores_ks" | "dnxhd" | "magicyuv")
}

/// Recording profiles for editing: intra-only pictures and uncompressed sound,
/// so no bitrate. The container is chosen by the file's extension.
fn add_editing(cmd: &mut Command, codec: &str) -> bool {
    match codec {
        // 4:2:2 10 bit, profile 3 is 422 HQ; the vendor tag makes editors accept it.
        "prores_ks" => {
            cmd.args(["-c:v", "prores_ks", "-profile:v", "3", "-vendor", "apl0", "-pix_fmt", "yuv422p10le"])
                .args(BT709)
                .args(["-c:a", "pcm_s24le"]);
        }
        // DNxHR HQ takes 8 bit 4:2:2 at any size and rate; MXF carries 24 bit PCM.
        "dnxhd" => {
            cmd.args(["-c:v", "dnxhd", "-profile:v", "dnxhr_hq", "-pix_fmt", "yuv422p"])
                .args(BT709)
                .args(["-c:a", "pcm_s24le"]);
        }
        // Lossless: planar RGB keeps every value of the picture; AVI wants 16 bit PCM.
        "magicyuv" => {
            cmd.args(["-c:v", "magicyuv", "-pix_fmt", "gbrp"]).args(["-c:a", "pcm_s16le"]);
        }
        _ => return false,
    }
    true
}

/// `nv12_in`: the pipe carries NV12, so a hardware encoder gets it as it is.
fn add_quality(cmd: &mut Command, s: &Spec, nv12_in: bool) {
    if add_editing(cmd, &s.codec) {
        return;
    }
    let kbps = s.kbps.max(100);
    let keyframes = (s.fps * 2).to_string();
    let live = matches!(s.target, Target::Srt(_) | Target::Growing(_));
    let usage = if matches!(s.target, Target::File { .. }) { Use::Recording } else { Use::Stream };
    let audio = ["-c:a", "aac", "-b:a", &format!("{}k", s.audio_kbps.max(32))].map(String::from);
    // Only a file may ask for a quality; a stream is always at its bitrate.
    let quality = if usage == Use::Recording { s.quality } else { None };
    // The encoders of the card take NV12, and are set for what the output
    // is for: a constant rate for a stream, room to spend for a file.
    let card = quality
        .and_then(|q| hwenc::quality_args(&s.codec, q))
        .or_else(|| hwenc::video_args(&s.codec, usage, kbps));
    if let Some(video) = card {
        let tags = if nv12_in { &BT709_NV12 } else { &BT709 };
        cmd.args(["-c:v", &s.codec, "-pix_fmt", "nv12"])
            .args(tags)
            .args(["-g", &keyframes])
            .args(video)
            .args(audio);
        return;
    }
    // Delivery pictures are HD: converted and tagged as BT.709, as editing ones are.
    cmd.args(["-c:v", &s.codec, "-pix_fmt", "yuv420p"]).args(BT709).args(["-g", &keyframes]);
    match s.codec.as_str() {
        "libx264" | "libx265" => {
            cmd.args(["-preset", "veryfast"]);
            if live {
                cmd.args(["-tune", "zerolatency"]);
            }
        }
        "libsvtav1" => {
            cmd.args(["-preset", "10"]);
        }
        _ => {}
    }
    match quality.and_then(|q| hwenc::software_crf(&s.codec, q)) {
        Some(crf) => cmd.args(["-crf", &crf.to_string()]),
        None => cmd
            .args(["-b:v", &format!("{kbps}k"), "-maxrate", &format!("{kbps}k")])
            .args(["-bufsize", &format!("{}k", kbps * 2)]),
    };
    cmd.args(audio);
}

/// Buses are separate mixes, not surround: each stereo pair gets its own track.
pub fn audio_maps(tracks: usize) -> Vec<String> {
    if tracks <= 1 {
        return vec!["-map".into(), "0:a".into()];
    }
    let graph: Vec<String> =
        (0..tracks).map(|n| format!("[0:a]pan=stereo|c0=c{}|c1=c{}[a{n}]", n * 2, n * 2 + 1)).collect();
    let mut args = vec!["-filter_complex".to_string(), graph.join(";")];
    for n in 0..tracks {
        args.push("-map".into());
        args.push(format!("[a{n}]"));
    }
    args
}

/// A file killed mid-way stays playable: pieces are complete as they go.
///
/// Every picture of an editing profile is a keyframe, so fragments there are
/// cut every second, not at every keyframe.
/// The file a recording writes first: its path, or the first part of a split one.
fn file_names(path: &str, split_minutes: u32) -> Vec<String> {
    if split_minutes == 0 {
        return vec![path.to_string()];
    }
    let (stem, ext) = path.rsplit_once('.').unwrap_or((path, "mp4"));
    vec![format!("{stem}-000.{ext}")]
}

fn add_file_target(cmd: &mut Command, path: &str, split_minutes: u32, editing: bool) {
    let (stem, ext) = path.rsplit_once('.').unwrap_or((path, "mp4"));
    let fragmented = matches!(ext, "mp4" | "mov");
    // Pictures reordered by the encoder (B-frames) start after their sound,
    // and a fragmented file has no edit list to say so: players showed the
    // picture 80 to 120 ms late. Editing profiles never reorder.
    if fragmented && !editing {
        cmd.args(["-bf", "0"]);
    }
    if split_minutes > 0 {
        let seconds = (split_minutes * 60).to_string();
        cmd.args(["-f", "segment", "-segment_time", &seconds, "-reset_timestamps", "1"]);
        if fragmented {
            let options = if editing {
                "movflags=+empty_moov+default_base_moof:frag_duration=1000000"
            } else {
                "movflags=+frag_keyframe+empty_moov"
            };
            cmd.args(["-segment_format_options", options]);
        }
        // The pattern is read by ffmpeg, so a % in a folder name must be doubled.
        cmd.arg(format!("{}-%03d.{ext}", stem.replace('%', "%%")));
    } else {
        if fragmented {
            if editing {
                cmd.args(["-movflags", "+empty_moov+default_base_moof", "-frag_duration", "1000000"]);
            } else {
                cmd.args(["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]);
            }
        }
        cmd.arg(path);
    }
}

/// Tee addresses need their own separators protected.
pub fn tee_list(urls: &[String]) -> String {
    urls.iter()
        .map(|u| {
            let safe = u.replace('\\', "\\\\").replace('|', "\\|");
            format!("[f=flv:onfail=ignore:flvflags=no_duration_filesize]{safe}")
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// The line worth showing: ffmpeg ends a failure with a generic one, so the
/// first line naming the problem beats the last.
fn is_cause(line: &str) -> bool {
    // ffmpeg's description of a stream is never the problem, though an NV12
    // pipe's says "nv12(tv, bt709/unknown/unknown)".
    if line.trim_start().starts_with("Stream #") {
        return false;
    }
    let l = line.to_lowercase();
    ["error", "invalid", "unknown", "failed", "refused", "not found", "denied", "unable"]
        .iter()
        .any(|w| l.contains(w))
        && !l.contains("conversion failed")
}

/// ffmpeg's "Error while opening encoder" only guesses at a cause; the
/// encoder says the real one on the line before, which may have none of the
/// words `is_cause` looks for, as with "Driver does not support the required
/// nvenc API version".
fn cause_of(line: &str, previous: &str) -> String {
    if line.to_lowercase().contains("error while opening encoder") && !previous.trim().is_empty() {
        previous.to_string()
    } else {
        line.to_string()
    }
}

impl Encoder {
    pub fn start(s: Spec) -> Result<Self, String> {
        Self::start_as(s, false)
    }

    /// For the program's own recordings and streams. Composed on the card
    /// (`on_card`), they are fed NV12 converted once there, where the others
    /// are fed RGBA and ffmpeg converts each. Composed on the processor they
    /// are fed RGBA as well: converting here would only move the work from
    /// ffmpeg onto the picture loop. Decided once, as the encoder starts, and
    /// told to ffmpeg then. Not for editing profiles, which convert in their
    /// own way, nor for sizes the card cannot pack.
    pub fn start_program(s: Spec, on_card: bool) -> Result<Self, String> {
        let nv12 = on_card && !is_editing(&s.codec) && nv12::fits(s.w, s.h);
        Self::start_as(s, nv12)
    }

    fn start_as(mut s: Spec, nv12: bool) -> Result<Self, String> {
        // "Automatic" becomes the card's encoder or libx264 here, once, so
        // that everything below, and what is shown, names the one that runs.
        s.codec = hwenc::resolve(&s.codec);
        let retry = hwenc::is_hardware(&s.codec).then(|| s.clone());
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let tracks = s.audio.count.max(1) as usize;
        let channels = tracks * 2;
        // Sound is opened first: ffmpeg reads an input before opening the next,
        // and pictures only start once the sound socket is connected. Its
        // format is all given here, so it is not probed: analysing it, ffmpeg
        // read 4 s of live sound before the first picture, and every output
        // began with that long a stall.
        let mut cmd = ffmpeg();
        cmd.args(["-y", "-probesize", "32"])
            .args(["-f", "s16le", "-ar", "48000", "-ac", &channels.to_string(), "-i"])
            .arg(format!("tcp://127.0.0.1:{port}"))
            .args(["-f", "rawvideo", "-pix_fmt", if nv12 { "nv12" } else { "rgba" }]);
        // Made as BT.709 on the card: said so, so that the conversion to
        // BT.709 in `BT709` finds nothing to change.
        if nv12 {
            cmd.args(["-colorspace", "bt709", "-color_range", "tv"]);
        }
        cmd.args(["-s"])
            .arg(format!("{}x{}", s.w, s.h))
            .args(["-r", &s.fps.to_string(), "-i", "pipe:0"])
            .args(["-map", "1:v"])
            .args(audio_maps(tracks));
        add_quality(&mut cmd, &s, nv12);
        match &s.target {
            Target::File { path, split_minutes } => {
                add_file_target(&mut cmd, path, *split_minutes, is_editing(&s.codec))
            }
            Target::Rtmp(urls) if urls.len() == 1 => {
                cmd.args(["-f", "flv", "-flvflags", "no_duration_filesize"]).arg(&urls[0]);
            }
            Target::Rtmp(urls) => {
                cmd.args(["-flags", "+global_header", "-f", "tee"]).arg(tee_list(urls));
            }
            Target::Srt(url) => {
                cmd.args(["-f", "mpegts"]).arg(url);
            }
            Target::Growing(path) => {
                // Read while it grows: held back in a buffer, the latest
                // seconds would not exist yet for a replay.
                cmd.args(["-flush_packets", "1", "-f", "mpegts"]).arg(path);
            }
        }
        let file = match &s.target {
            Target::File { path, split_minutes } => Some((path.clone(), *split_minutes)),
            _ => None,
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| t!("output.ffmpeg_missing").to_string())?;

        let failed = Arc::new(AtomicBool::new(false));
        let log = Arc::new(Mutex::new(String::new()));
        let warning = Arc::new(Mutex::new(None));
        let hardware_fault = Arc::new(AtomicBool::new(false));
        let log_done = Arc::new(AtomicBool::new(false));
        if let Some(err) = child.stderr.take() {
            let (sink, warn, fault, done) =
                (log.clone(), warning.clone(), hardware_fault.clone(), log_done.clone());
            let hardware = retry.is_some();
            thread::spawn(move || {
                let mut found_cause = false;
                let mut previous = String::new();
                for line in BufReader::new(err).lines().map_while(Result::ok) {
                    // The first line that names the fault is the one to show.
                    if hardware && hwenc::is_encoder_fault(&line) && !fault.swap(true, Ordering::Relaxed) {
                        found_cause = true;
                        *sink.lock().unwrap() = line.clone();
                    }
                    // One tee destination dropping out leaves the others running.
                    if line.contains("Slave") && line.to_lowercase().contains("fail") {
                        *warn.lock().unwrap() = Some(t!("output.destination_not_responding").to_string());
                    }
                    if is_cause(&line) && !found_cause {
                        found_cause = true;
                        *sink.lock().unwrap() = cause_of(&line, &previous);
                    } else if !found_cause {
                        *sink.lock().unwrap() = line.clone();
                    }
                    previous = line;
                }
                done.store(true, Ordering::Release);
            });
        }

        // The file starts once ffmpeg has both inputs open. From then on each
        // picture and each block of sound goes where its stamp says: counted
        // as they come, a picture lost to a full queue would move every later
        // one a frame earlier than its sound.
        let began = Arc::new(AtomicU64::new(NOT_YET));
        // When ffmpeg took the sound connection, `NOT_YET` before: nothing
        // made earlier can be in the file.
        let connected = Arc::new(AtomicU64::new(NOT_YET));
        let repeated = Arc::new(AtomicU64::new(0));
        let video_written = Arc::new(AtomicU64::new(0));
        let audio_written = Arc::new(AtomicU64::new(0));
        let cut = Arc::new(AtomicU64::new(0));
        // Time cut from a stream's pictures, which its sound loses as well.
        let cut_ns = Arc::new(AtomicU64::new(0));
        let pictures = Arc::new(Mutex::new(FrameLog::new(s.fps)));
        // After a long stall, a stream repeats half a second at most and
        // drops the rest of the gap: thousands of repeated pictures would
        // only push it further behind. A file keeps every repeat, so that
        // its sound stays whole.
        let most = match s.target {
            Target::Rtmp(_) | Target::Srt(_) => (s.fps / 2).max(1) as u64,
            Target::File { .. } | Target::Growing(_) => u64::MAX,
        };
        let mut pipe = child.stdin.take().unwrap();
        let (vtx, vrx) = sync_channel::<(u64, Picture)>(6);
        let (fail, start, again, fps) = (failed.clone(), began.clone(), repeated.clone(), s.fps);
        let ready = connected.clone();
        let (taken, dropped_time, cut_count) = (pictures.clone(), cut_ns.clone(), cut.clone());
        let in_file = video_written.clone();
        let end = Arc::new(End::new());
        let ending = end.clone();
        let picture_writer = thread::spawn(move || {
            let mut line: Option<FrameLine> = None;
            let mut last: Option<(u64, Picture)> = None;
            while let Ok((at, f)) = vrx.recv() {
                let ready_at = ready.load(Ordering::Acquire);
                if ready_at == NOT_YET || at < ready_at || ending.pictures.load(Ordering::Relaxed) {
                    continue;
                }
                // Stopped before the file began: a picture stamped at or
                // after the stop is not in it, and must not set where it
                // starts. Such a stop has already ended the output.
                if start.load(Ordering::Acquire) == NOT_YET && at >= ending.at.load(Ordering::Acquire) {
                    continue;
                }
                // The file starts on its first picture, as the picture ticks
                // stand on the clock: counted from any other moment, a
                // picture would sit up to half a period from its time, a
                // different amount at every start, while sound is placed to
                // the sample.
                let mut origin = start.load(Ordering::Acquire);
                if origin == NOT_YET {
                    origin = at;
                    start.store(origin, Ordering::Release);
                }
                let line = line.get_or_insert_with(|| FrameLine::new(origin, fps));
                // The first picture past the end closes the line, in place of
                // being written.
                let stop = ending.at.load(Ordering::Acquire);
                let closing = if stop == NOT_YET { None } else { line.close(at, line.end_at(stop)) };
                let gap = match closing {
                    Some(gap) => gap,
                    None => {
                        let before = line.cut();
                        let Some(gap) = line.place_within(at, most) else {
                            continue;
                        };
                        if line.cut() > before {
                            cut_count.store(line.cut(), Ordering::Relaxed);
                            dropped_time.store(line.cut_ns(), Ordering::Release);
                        }
                        gap
                    }
                };
                // A copy shows the picture before it, and is logged as taken
                // when that one was: a replay finds pictures by that moment.
                let (fill_at, fill) = last.as_ref().map_or((at, &f), |(t, p)| (*t, p));
                for _ in 0..gap {
                    if pipe.write_all(fill.bytes()).is_err() {
                        fail.store(true, Ordering::Relaxed);
                        return None;
                    }
                    taken.lock().unwrap().push(clock::instant(fill_at));
                }
                again.fetch_add(gap, Ordering::Relaxed);
                in_file.store(line.written(), Ordering::Relaxed);
                if closing.is_some() {
                    ending.pictures.store(true, Ordering::Release);
                    continue;
                }
                if pipe.write_all(f.bytes()).is_err() {
                    fail.store(true, Ordering::Relaxed);
                    return None;
                }
                taken.lock().unwrap().push(clock::instant(at));
                last = Some((at, f));
            }
            Some(PictureTail { pipe, last, frames: line.map_or(0, |l| l.written()), log: taken })
        });

        let audio_dropped = Arc::new(AtomicU64::new(0));
        let (atx, arx) = sync_channel::<(u64, Vec<i16>)>(100);
        let (fail, start, dropped_time, ending) =
            (failed.clone(), began.clone(), cut_ns.clone(), end.clone());
        let in_file = audio_written.clone();
        let lost = audio_dropped.clone();
        let ready = connected.clone();
        let sound = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut sock = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    // Stopped before ffmpeg was ready: there is no file to end.
                    Err(_) if matches!(arx.try_recv(), Err(TryRecvError::Disconnected)) => return None,
                    Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                    Err(_) => {
                        fail.store(true, Ordering::Relaxed);
                        return None;
                    }
                }
            };
            let _ = sock.set_nonblocking(false);
            ready.store(clock::now(), Ordering::Release);
            // Sound waits for the first picture to say where the file starts,
            // keeping what comes meanwhile: the sound before that is not
            // wanted, and is left out by its stamp.
            let mut waiting = VecDeque::new();
            let mut held = 0;
            let origin = loop {
                match start.load(Ordering::Acquire) {
                    NOT_YET => match arx.recv_timeout(Duration::from_millis(2)) {
                        Ok(block) => {
                            let gone = hold_sound(&mut waiting, &mut held, block, channels);
                            lost.fetch_add(gone, Ordering::Relaxed);
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        // Stopped before a picture came: there is no file to end.
                        Err(RecvTimeoutError::Disconnected) => return Some(SoundTail { sock, samples: 0 }),
                    },
                    origin => break origin,
                }
            };
            let mut line = SampleLine::new(origin);
            let mut bytes = Vec::new();
            while let Some((at, block)) = waiting.pop_front().or_else(|| arx.recv().ok()) {
                let cut = dropped_time.load(Ordering::Acquire);
                let at = at.saturating_sub(cut);
                // The sound ends on the picture line's last boundary.
                let stop = ending.at.load(Ordering::Acquire);
                let limit = if stop == NOT_YET {
                    u64::MAX
                } else {
                    clock::samples_to(clock::end_slot(origin, stop.saturating_sub(cut), fps), fps)
                };
                let fit = line.place_before(at, block.len() / channels, limit);
                bytes.clear();
                let kept = &block[fit.skip * channels..(fit.skip + fit.take) * channels];
                bytes.extend(kept.iter().flat_map(|v| v.to_le_bytes()));
                if write_silence(&mut sock, fit.silence, channels)
                    .and_then(|()| sock.write_all(&bytes))
                    .is_err()
                {
                    fail.store(true, Ordering::Relaxed);
                    return None;
                }
                in_file.store(line.written(), Ordering::Relaxed);
                if line.written() >= limit {
                    ending.sound.store(true, Ordering::Release);
                }
            }
            Some(SoundTail { sock, samples: line.written() })
        });

        Ok(Self {
            video: Some(vtx),
            nv12,
            spare: Mutex::default(),
            audio: Some(atx),
            writers: Some((picture_writer, sound)),
            size: (s.w, s.h),
            fps: s.fps,
            every: s.every.max(1),
            fed: AtomicU64::new(0),
            channels,
            label: s.label,
            slot: 0,
            codec: s.codec,
            pick: s.audio,
            dropped: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            audio_sent: AtomicU64::new(0),
            audio_dropped,
            repeated,
            video_written,
            audio_written,
            cut,
            padded: Arc::new(Mutex::new(None)),
            failed,
            log,
            warning,
            child: Arc::new(Mutex::new(Some(child))),
            pictures,
            began,
            end,
            sound_until: Mutex::new(0),
            retry,
            hardware_fault,
            log_done,
            began_at: Instant::now(),
            file,
            failed_seen: Mutex::new(None),
        })
    }

    /// Removes the file of a recording that ended without writing anything:
    /// ffmpeg makes the file before it opens the encoder, so a codec that
    /// will not start leaves an empty one behind. Only an empty file is
    /// removed, and only once ffmpeg has exited. Returns the paths removed.
    /// Another encoder now writes this one's file (a hardware encoder that
    /// would not start, replaced by libx264): finishing must leave it alone.
    pub(crate) fn hand_over_file(&mut self) {
        self.file = None;
    }

    fn remove_empty_file(&self) -> Vec<String> {
        let exited = self.child.lock().unwrap().as_mut().is_none_or(|c| matches!(c.try_wait(), Ok(Some(_))));
        let Some((path, split)) = self.file.as_ref().filter(|_| exited) else { return Vec::new() };
        file_names(path, *split)
            .into_iter()
            .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == 0))
            .filter(|p| std::fs::remove_file(p).is_ok())
            .collect()
    }

    /// When each picture in the file was taken, which places a moment of the
    /// show in the file even after pictures were lost on the way.
    pub fn pictures(&self) -> Arc<Mutex<FrameLog>> {
        self.pictures.clone()
    }

    /// The size this output is made at, and the pictures it must be fed.
    pub fn size(&self) -> (usize, usize) {
        self.size
    }

    /// Whether this tick's picture is one this output takes. Asked once for
    /// each picture the project makes: at half the rate every second one is
    /// taken, so they are dropped evenly, the first one included.
    pub fn due(&self) -> bool {
        self.every <= 1 || self.fed.fetch_add(1, Ordering::Relaxed).is_multiple_of(self.every as u64)
    }

    /// `at` is the time on the shared clock the picture stands for: the file
    /// places it, and its log notes it, by that time.
    pub fn push_video(&self, f: Arc<Frame>, at: u64) {
        // A frame of another size would scramble the raw stream.
        if (f.w, f.h) != self.size {
            return;
        }
        if self.nv12 {
            // Not the usual way in, which is `push_nv12`: right, though slower.
            let mut spare = self.spare.lock().unwrap();
            spare.retain(|a| (a.w, a.h) == self.size);
            let mut n = spare
                .iter()
                .position(|a| Arc::strong_count(a) == 1)
                .and_then(|i| Arc::try_unwrap(spare.swap_remove(i)).ok())
                .unwrap_or_else(|| Nv12::new(self.size.0, self.size.1));
            Nv12::from_rgba(&f, &mut n);
            let n = Arc::new(n);
            spare.push(n.clone());
            spare.truncate(4);
            drop(spare);
            return self.send(Picture::Nv12(n), at);
        }
        self.send(Picture::Rgba(f), at);
    }

    /// Whether this encoder is fed with `push_nv12`.
    pub fn takes_nv12(&self) -> bool {
        self.nv12
    }

    /// `push_video` for an encoder that `takes_nv12`; others ignore it.
    pub fn push_nv12(&self, n: Arc<Nv12>, at: u64) {
        if self.nv12 && (n.w, n.h) == self.size {
            self.send(Picture::Nv12(n), at);
        }
    }

    fn send(&self, f: Picture, at: u64) {
        // Held while sending, so that a stop comes before or after this picture.
        let _sending = self.sound_until.lock().unwrap();
        if self.end.pictures.load(Ordering::Relaxed) {
            return;
        }
        if let Some(tx) = &self.video {
            match tx.try_send((at, f)) {
                Ok(()) => {
                    self.sent.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Full(_)) => {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(TrySendError::Disconnected(_)) => self.failed.store(true, Ordering::Relaxed),
            }
        }
    }

    /// `at` is the time on the shared clock of the block's first frame.
    pub fn push_audio(&self, s: Vec<i16>, at: u64) {
        let mut until = self.sound_until.lock().unwrap();
        if self.end.sound.load(Ordering::Relaxed) {
            return;
        }
        if let Some(tx) = &self.audio {
            let samples = (s.len() / (self.pick.count.max(1) as usize * 2)) as u64;
            let counter = if tx.try_send((at, s)).is_ok() {
                *until = (*until).max(at + samples * clock::NS / AUDIO_RATE as u64);
                &self.audio_sent
            } else {
                &self.audio_dropped
            };
            counter.fetch_add(samples, Ordering::Relaxed);
        }
    }

    /// Ends the file on the first picture boundary after the stop, the
    /// picture under way included, and after any sound it already has. The
    /// loops keep feeding it until `ended`.
    pub fn stop(&self) {
        let until = self.sound_until.lock().unwrap();
        if self.end.at.load(Ordering::Relaxed) == NOT_YET {
            // Everything sent so far was made by now, and a picture made now
            // ends within a period.
            let picture = clock::now() + clock::NS / self.fps.max(1) as u64;
            self.end.at.store(picture.max(*until), Ordering::Release);
        }
    }

    /// Stopped, and picture and sound have both reached the end, or there is
    /// no file to end.
    pub fn ended(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
            || self.began.load(Ordering::Acquire) == NOT_YET
            || (self.end.pictures.load(Ordering::Acquire) && self.end.sound.load(Ordering::Acquire))
    }

    /// The error to show, once the process gave up.
    pub fn failure(&self) -> Option<String> {
        let exited = self.child.lock().unwrap().as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(Some(_))));
        (exited || self.failed.load(Ordering::Relaxed)).then(|| self.log.lock().unwrap().clone())
    }

    /// Whether ffmpeg's last words have all been read, already say whose
    /// fault the end is, or long enough has passed since it failed to stop
    /// waiting for them. Its input pipe can break while it is still saying
    /// why (a stream whose receiver went away takes a moment over its
    /// connection), and what is shown, and whether the card is blamed, both
    /// come from those words. Only an output with a hardware encoder waits:
    /// nothing else is judged by them, so the others are reported at once.
    pub fn last_words_in(&self) -> bool {
        if self.retry.is_none() || self.log_done.load(Ordering::Acquire) {
            return true;
        }
        // Already clear either way: nothing later would change the verdict,
        // and a stream waiting on it would reconnect that much later.
        let said = self.hardware_fault.load(Ordering::Relaxed);
        if said || hwenc::blames_destination(&self.log.lock().unwrap()) {
            return true;
        }
        let mut seen = self.failed_seen.lock().unwrap();
        seen.get_or_insert_with(Instant::now).elapsed() >= LAST_WORDS_WAIT
    }

    /// What to start in place of this output, which has ended, if its hardware
    /// encoder is why: the same output with libx264, and the reason. Only soon
    /// after the start, and once: what it gives uses no hardware encoder, so
    /// it is not asked for again. Also tells "automatic" to leave that encoder
    /// alone for a while.
    pub fn fallback(&self) -> Option<(Spec, String)> {
        let spec = self.retry.as_ref()?;
        self.failure()?;
        // Its last words may still be on their way from the pipe.
        for _ in 0..20 {
            if self.log_done.load(Ordering::Acquire) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let reason = self.failure()?;
        let early = self.began_at.elapsed() < FALLBACK_WINDOW;
        // An early end that blames neither the encoder nor the destination is
        // taken for the encoder: it did not get as far as saying what failed.
        let fault = self.hardware_fault.load(Ordering::Relaxed) || !hwenc::blames_destination(&reason);
        if !early || !fault {
            return None;
        }
        hwenc::rest(&spec.codec);
        Some((Spec { codec: hwenc::SOFTWARE.into(), ..spec.clone() }, reason))
    }

    /// Something went wrong without stopping this output.
    pub fn take_warning(&self) -> Option<String> {
        self.warning.lock().unwrap().take()
    }

    /// Closes the pipes so ffmpeg finishes the file. Returns once it has, or
    /// after `patience`, in which case it is stopped.
    pub fn finish(mut self, patience: Duration) -> bool {
        let finished = self.finish_process(patience);
        // ffmpeg has exited by now, so the file is no longer being made.
        self.remove_empty_file();
        finished
    }

    fn finish_process(&mut self, patience: Duration) -> bool {
        self.video = None;
        self.audio = None;
        let Some(mut child) = self.child.lock().unwrap().take() else { return false };
        // The writers empty their queues and the ends are evened within the
        // patience. One still stuck on its pipe then means ffmpeg stopped
        // reading: it cannot finish the file, and waiting longer would hold
        // the stop, and closing the program, for good.
        let deadline = Instant::now() + patience;
        let closed = match self.writers.take() {
            Some((pictures, sound)) => match (join_by(pictures, deadline), join_by(sound, deadline)) {
                (Ok(Some(p)), Ok(Some(s))) => match padding(&p, &s, self.fps) {
                    Some(pad) => {
                        *self.padded.lock().unwrap() = Some(pad);
                        let channels = self.channels;
                        let job = thread::spawn(move || {
                            even_ends(p, s, pad, channels);
                            Some(())
                        });
                        join_by(job, deadline).is_ok()
                    }
                    None => true,
                },
                // A writer that gave up has dropped its pipe already.
                (p, s) => p.is_ok() && s.is_ok(),
            },
            None => true,
        };
        // With its inputs closed, ffmpeg writes the end of the file, which
        // gets its own patience: killed in the middle, an mp4 does not play.
        let waiting = Instant::now() + patience;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if closed && Instant::now() < waiting => thread::sleep(Duration::from_millis(25)),
                _ => {
                    end_process_tree(&mut child);
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
}

/// Encoders this ffmpeg offers and starts, software ones first. Asks ffmpeg
/// the first time, so not from the interface thread.
pub fn list_encoders() -> Vec<String> {
    crate::ffmpeg::capabilities().encoders.clone()
}

/// A stopped encoder around a process that never reads, whose picture and
/// sound never reach the end.
#[cfg(test)]
pub(crate) fn never_ending() -> Encoder {
    let encoder = tests::finishing(tests::idle_process(30), Duration::ZERO, 0);
    encoder.stop();
    encoder
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_encoder_that_will_not_open_is_explained_by_the_line_before() {
        let generic = "[vost#0:0/h264_nvenc @ 0x1] [enc:h264_nvenc @ 0x2] Error while opening encoder - maybe incorrect parameters such as bit_rate, rate, width or height.";
        let real = "[h264_nvenc @ 0x2] Driver does not support the required nvenc API version. Required: 13.1 Found: 13.0";
        assert_eq!(cause_of(generic, real), real);
        assert_eq!(cause_of(generic, ""), generic, "nothing better to show");
        let plain = "[out#0/mp4 @ 0x3] Error opening output C:/rec/x.mp4: Permission denied";
        assert_eq!(cause_of(plain, "anything"), plain);
    }

    #[test]
    fn the_first_file_of_a_split_recording_is_its_first_part() {
        assert_eq!(file_names("C:/rec/show.mp4", 0), ["C:/rec/show.mp4"]);
        assert_eq!(file_names("C:/rec/show.mp4", 30), ["C:/rec/show-000.mp4"]);
        assert_eq!(file_names("C:/rec/show.v2.mkv", 30), ["C:/rec/show.v2-000.mkv"]);
    }

    #[test]
    fn a_streams_description_is_never_the_cause_shown() {
        let nv12 =
            "  Stream #1:0: Video: rawvideo (NV12 / 0x3231564E), nv12(tv, bt709/unknown/unknown), 1920x1080";
        assert!(!is_cause(nv12));
        assert!(is_cause(
            "[aost#0:1/aac @ 0] Error submitting a packet to the muxer: Error number -10054 occurred"
        ));
        assert!(is_cause("[vost#0:0 @ 0] Unknown encoder 'nothing_nvenc'"));
        assert!(!is_cause("Conversion failed!"));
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

    fn arguments(codec: &str, path: &str, split: u32) -> Vec<String> {
        let spec = Spec {
            label: String::new(),
            target: Target::File { path: path.into(), split_minutes: split },
            codec: codec.into(),
            w: 1920,
            h: 1080,
            fps: 30,
            every: 1,
            kbps: 25000,
            quality: None,
            audio_kbps: 192,
            audio: AudioPick::MASTER,
        };
        let mut cmd = Command::new("ffmpeg");
        add_quality(&mut cmd, &spec, true);
        add_file_target(&mut cmd, path, split, is_editing(codec));
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn has(args: &[String], pair: [&str; 2]) -> bool {
        args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1])
    }

    #[test]
    fn prores_is_422_hq_with_24_bit_sound() {
        let a = arguments("prores_ks", "out.mov", 0);
        for pair in
            [["-c:v", "prores_ks"], ["-profile:v", "3"], ["-pix_fmt", "yuv422p10le"], ["-c:a", "pcm_s24le"]]
        {
            assert!(has(&a, pair), "{pair:?} in {a:?}");
        }
        assert!(
            has(
                &a,
                [
                    "-vf",
                    "scale=out_color_matrix=bt709:out_range=tv,setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv"
                ]
            ) && has(&a, ["-colorspace", "bt709"])
        );
        assert!(
            has(&a, ["-frag_duration", "1000000"]) && !a.iter().any(|x| x.contains("frag_keyframe")),
            "{a:?}"
        );
        assert!(!a.iter().any(|x| x == "-b:v" || x == "aac"), "no bitrate, no compressed sound: {a:?}");
        assert_eq!(a.last().unwrap(), "out.mov");
    }

    #[test]
    fn dnxhr_is_hq_422_with_pcm_in_mxf() {
        let a = arguments("dnxhd", "out.mxf", 0);
        for pair in
            [["-c:v", "dnxhd"], ["-profile:v", "dnxhr_hq"], ["-pix_fmt", "yuv422p"], ["-c:a", "pcm_s24le"]]
        {
            assert!(has(&a, pair), "{pair:?} in {a:?}");
        }
        assert!(!a.iter().any(|x| x == "-movflags"), "mxf is not fragmented: {a:?}");
    }

    #[test]
    fn magicyuv_is_lossless_rgb_with_pcm_in_avi() {
        let a = arguments("magicyuv", "out.avi", 0);
        for pair in [["-c:v", "magicyuv"], ["-pix_fmt", "gbrp"], ["-c:a", "pcm_s16le"]] {
            assert!(has(&a, pair), "{pair:?} in {a:?}");
        }
        assert!(!a.iter().any(|x| x == "-movflags"), "{a:?}");
    }

    #[test]
    fn streaming_codecs_keep_their_arguments() {
        let a = arguments("libx264", "out.mp4", 0);
        assert!(has(&a, ["-c:a", "aac"]) && has(&a, ["-pix_fmt", "yuv420p"]), "{a:?}");
    }

    #[test]
    fn fragmented_files_do_not_reorder_pictures() {
        for (codec, path, split) in [
            ("libx264", "out.mp4", 0),
            ("h264_nvenc", "out.mov", 0),
            ("libx264", "dir/out.mp4", 10),
            ("hevc_nvenc", "dir/out.mov", 10),
        ] {
            let a = arguments(codec, path, split);
            assert!(has(&a, ["-bf", "0"]), "{codec} {path} {split}: {a:?}");
        }
        for (codec, path) in [("libx264", "out.mkv"), ("prores_ks", "out.mov"), ("dnxhd", "out.mxf")] {
            let a = arguments(codec, path, 0);
            assert!(!a.iter().any(|x| x == "-bf"), "{codec} {path}: {a:?}");
        }
    }

    #[test]
    fn delivery_codecs_convert_and_tag_as_bt709() {
        for codec in ["libx264", "hevc_nvenc", "libx265", "libsvtav1"] {
            let a = arguments(codec, "out.mp4", 0);
            assert!(has(&a, ["-pix_fmt", "yuv420p"]), "{codec}: {a:?}");
            assert!(has(&a, [BT709[0], BT709[1]]), "{codec}: {a:?}");
            for pair in [["-colorspace", "bt709"], ["-color_primaries", "bt709"], ["-color_trc", "bt709"]] {
                assert!(has(&a, pair), "{codec}: {pair:?} in {a:?}");
            }
            assert_eq!(a.iter().filter(|x| *x == "-vf").count(), 1, "one filter chain: {a:?}");
        }
    }

    fn quality_for(codec: &str, target: Target, nv12_in: bool) -> Vec<String> {
        let spec = Spec {
            label: String::new(),
            target,
            codec: codec.into(),
            w: 1920,
            h: 1080,
            fps: 50,
            every: 1,
            kbps: 6000,
            quality: None,
            audio_kbps: 160,
            audio: AudioPick::MASTER,
        };
        let mut cmd = Command::new("ffmpeg");
        add_quality(&mut cmd, &spec, nv12_in);
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn rtmp() -> Target {
        Target::Rtmp(vec!["rtmp://a/live/k".into()])
    }

    fn file() -> Target {
        Target::File { path: "out.mp4".into(), split_minutes: 0 }
    }

    fn with_quality(codec: &str, target: Target, quality: Option<u32>) -> Vec<String> {
        let spec = Spec {
            every: 1,
            label: String::new(),
            target,
            codec: codec.into(),
            w: 1920,
            h: 1080,
            fps: 50,
            kbps: 6000,
            quality,
            audio_kbps: 160,
            audio: AudioPick::MASTER,
        };
        let mut cmd = Command::new("ffmpeg");
        add_quality(&mut cmd, &spec, true);
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn absent(args: &[String], flag: &str) -> bool {
        !args.iter().any(|x| x == flag)
    }

    #[test]
    fn only_a_recording_takes_a_quality_and_streams_keep_their_bitrate() {
        let x = with_quality("libx264", file(), Some(70));
        assert!(has(&x, ["-crf", "20"]) && has(&x, ["-preset", "veryfast"]), "{x:?}");
        assert!(absent(&x, "-b:v") && absent(&x, "-maxrate") && absent(&x, "-bufsize"), "{x:?}");
        let n = with_quality("h264_nvenc", file(), Some(70));
        assert!(has(&n, ["-cq", "25"]) && has(&n, ["-b:v", "0"]) && absent(&n, "-maxrate"), "{n:?}");
        // Without a quality, a file is at its bitrate as before.
        let b = with_quality("libx264", file(), None);
        assert!(has(&b, ["-b:v", "6000k"]) && has(&b, ["-maxrate", "6000k"]) && absent(&b, "-crf"), "{b:?}");
        // Streams never take one, whatever the Spec says.
        let s = with_quality("libx264", rtmp(), Some(70));
        assert!(has(&s, ["-b:v", "6000k"]) && absent(&s, "-crf"), "{s:?}");
        let s = with_quality("h264_nvenc", rtmp(), Some(70));
        assert!(has(&s, ["-rc", "cbr"]) && has(&s, ["-b:v", "6000k"]) && absent(&s, "-cq"), "{s:?}");
        // A replay buffer is a stream for this purpose too.
        let r = with_quality("libx264", Target::Growing("replay.ts".into()), Some(70));
        assert!(has(&r, ["-b:v", "6000k"]) && absent(&r, "-crf"), "{r:?}");
        // An encoder with no quality control keeps its bitrate.
        let v = with_quality("libsvtav1", file(), Some(70));
        assert!(has(&v, ["-b:v", "6000k"]) && absent(&v, "-crf"), "{v:?}");
    }

    /// Needs ffmpeg: a short real libx264 encode at quality 70, with the
    /// arguments a recording uses, read back with ffprobe.
    #[test]
    fn a_quality_recording_really_encodes_with_libx264() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-quality-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("clip.mp4");
        let spec = Spec {
            every: 1,
            label: String::new(),
            target: Target::File { path: out.to_string_lossy().into_owned(), split_minutes: 0 },
            codec: "libx264".into(),
            w: 1920,
            h: 1080,
            fps: 50,
            kbps: 8000,
            quality: Some(70),
            audio_kbps: 160,
            audio: AudioPick::MASTER,
        };
        let mut cmd = crate::sources::ffmpeg();
        cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=1920x1080:r=50:d=2"]);
        add_quality(&mut cmd, &spec, false);
        let done = cmd.arg(&out).output().expect("ffmpeg starts");
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        let mut probe = Command::new(crate::ffmpeg::program("ffprobe"));
        probe
            .args(["-v", "error", "-select_streams", "v:0", "-count_frames"])
            .args(["-show_entries", "stream=codec_name,profile,width,height,pix_fmt,nb_read_frames"])
            .args(["-of", "csv=p=0"])
            .arg(&out);
        let said = String::from_utf8_lossy(&probe.output().unwrap().stdout).trim().to_string();
        assert_eq!(said, "h264,High,1920,1080,yuv420p,100");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_card_encoder_gets_nv12_untouched_and_tagged_as_bt709() {
        for codec in ["h264_nvenc", "h264_amf", "h264_qsv"] {
            let a = quality_for(codec, rtmp(), true);
            assert!(has(&a, ["-c:v", codec]) && has(&a, ["-pix_fmt", "nv12"]), "{codec}: {a:?}");
            assert!(has(&a, ["-vf", BT709_NV12[1]]), "only said, not converted: {a:?}");
            assert!(!a.iter().any(|x| x.contains("scale=")), "{a:?}");
            for pair in [["-colorspace", "bt709"], ["-color_primaries", "bt709"], ["-color_trc", "bt709"]] {
                assert!(has(&a, pair), "{codec}: {pair:?} in {a:?}");
            }
            // Two seconds between keyframes, and sound as for any other.
            assert!(has(&a, ["-g", "100"]) && has(&a, ["-c:a", "aac"]) && has(&a, ["-b:a", "160k"]), "{a:?}");
            assert_eq!(a.iter().filter(|x| *x == "-vf").count(), 1, "one filter chain: {a:?}");
        }
    }

    #[test]
    fn a_card_encoder_fed_rgba_converts_with_the_bt709_matrix() {
        let a = quality_for("h264_nvenc", rtmp(), false);
        assert!(has(&a, ["-pix_fmt", "nv12"]) && has(&a, [BT709[0], BT709[1]]), "{a:?}");
    }

    #[test]
    fn each_output_kind_sets_its_card_encoder_for_what_it_is_for() {
        let s = quality_for("h264_nvenc", rtmp(), true);
        assert!(
            has(&s, ["-rc", "cbr"]) && has(&s, ["-tune", "ll"]) && has(&s, ["-bufsize", "6000k"]),
            "{s:?}"
        );
        let f = quality_for("h264_nvenc", file(), true);
        assert!(
            has(&f, ["-rc", "vbr"]) && has(&f, ["-maxrate", "9000k"]) && has(&f, ["-bufsize", "12000k"]),
            "{f:?}"
        );
        // The local growing file and SRT are live as well.
        let g = quality_for("h264_nvenc", Target::Growing("a.ts".into()), true);
        assert!(has(&g, ["-rc", "cbr"]), "{g:?}");
        let amf = quality_for("h264_amf", rtmp(), true);
        assert!(has(&amf, ["-usage", "lowlatency"]) && has(&amf, ["-rc", "cbr"]), "{amf:?}");
        let qsv = quality_for("h264_qsv", file(), true);
        assert!(has(&qsv, ["-preset", "medium"]) && has(&qsv, ["-b:v", "6000k"]), "{qsv:?}");
    }

    #[test]
    fn software_encoders_keep_their_arguments_whatever_feeds_them() {
        for nv12_in in [true, false] {
            let a = quality_for("libx264", rtmp(), nv12_in);
            assert!(has(&a, ["-preset", "veryfast"]) && has(&a, ["-pix_fmt", "yuv420p"]), "{a:?}");
            assert!(has(&a, ["-bufsize", "12000k"]) && !a.iter().any(|x| x == "-tune"), "{a:?}");
            let srt = quality_for("libx264", Target::Srt("srt://x".into()), nv12_in);
            assert!(has(&srt, ["-tune", "zerolatency"]), "{srt:?}");
        }
    }

    /// A card encoder that is not there ends the output at once, as one with
    /// no card or no session left does: it is started again with libx264, only
    /// once, and the card encoder is left alone for a while.
    #[test]
    fn an_output_whose_card_encoder_cannot_start_falls_back_to_software_once() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-fallback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.mp4").to_string_lossy().into_owned();
        let spec = Spec {
            label: "Recording 1".into(),
            target: Target::File { path, split_minutes: 0 },
            codec: "nothing_nvenc".into(),
            w: 320,
            h: 180,
            fps: 25,
            every: 1,
            kbps: 1000,
            quality: None,
            audio_kbps: 64,
            audio: AudioPick::MASTER,
        };
        let enc = Encoder::start(spec).unwrap();
        assert_eq!(enc.codec, "nothing_nvenc", "a chosen encoder is not replaced at the start");
        assert!(enc.fallback().is_none(), "still running: nothing to fall back from");
        let frame = Arc::new(Frame::new(320, 180));
        let until = Instant::now() + Duration::from_secs(20);
        while enc.failure().is_none() && Instant::now() < until {
            enc.push_audio(vec![0; 4800 * 2], clock::now());
            enc.push_video(frame.clone(), clock::now());
            thread::sleep(Duration::from_millis(40));
        }
        let (again, reason) = enc.fallback().expect("it ended soon after the start, by its encoder");
        assert_eq!(again.codec, "libx264");
        assert_eq!(again.label, "Recording 1");
        assert!(reason.to_lowercase().contains("nothing_nvenc"), "{reason}");
        // The software one never asks for the card, so this cannot loop.
        let second = Encoder::start(again).unwrap();
        assert_eq!(second.codec, "libx264");
        assert!(second.fallback().is_none());
        second.finish(Duration::from_secs(1));
        enc.finish(Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Half the rate takes every second picture, the first included, and a
    /// third every third: dropped evenly, not in runs.
    #[test]
    fn pictures_are_dropped_evenly_for_a_division_of_the_rate() {
        for (every, kept) in [(1, 12), (2, 6), (3, 4)] {
            let mut enc = finishing(idle_process(2), Duration::ZERO, 0);
            enc.every = every;
            let taken: Vec<usize> = (0..12).filter(|_| enc.due()).collect();
            assert_eq!(taken.len(), kept, "every {every}");
            let gaps: Vec<usize> = taken.windows(2).map(|w| w[1] - w[0]).collect();
            assert!(gaps.iter().all(|g| *g == every as usize), "every {every}: gaps {gaps:?}");
            assert_eq!(taken[0], 0, "the first picture is taken");
        }
    }

    /// The raw input is told the output's own size and rate, and keyframes
    /// stay two seconds apart at that rate.
    #[test]
    fn an_encoder_is_sized_and_timed_by_its_own_setting() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-enc-size-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = Spec {
            quality: None,
            label: "Stream".into(),
            target: Target::File { path: dir.join("s.mp4").to_string_lossy().into_owned(), split_minutes: 0 },
            codec: "libx264".into(),
            w: 640,
            h: 360,
            fps: 25,
            every: 2,
            kbps: 500,
            audio_kbps: 64,
            audio: AudioPick::MASTER,
        };
        let enc = Encoder::start_program(spec, true).unwrap();
        assert_eq!(enc.size(), (640, 360));
        assert!(enc.takes_nv12());
        // Only its own size gets through; a project-sized picture does not.
        enc.push_video(Arc::new(Frame::new(1280, 720)), clock::now());
        assert_eq!(enc.sent.load(Ordering::Relaxed), 0);
        enc.push_video(Arc::new(Frame::new(640, 360)), clock::now());
        enc.push_nv12(Arc::new(Nv12::new(1280, 720)), clock::now());
        enc.push_nv12(Arc::new(Nv12::new(640, 360)), clock::now());
        assert_eq!(enc.sent.load(Ordering::Relaxed), 2);
        enc.finish(Duration::from_secs(5));
        let a = quality_for_at("libx264", rtmp(), 25);
        assert!(has(&a, ["-g", "50"]), "two seconds at its own 25: {a:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn quality_for_at(codec: &str, target: Target, fps: u32) -> Vec<String> {
        let spec = Spec {
            quality: None,
            label: String::new(),
            target,
            codec: codec.into(),
            w: 1280,
            h: 720,
            fps,
            every: 2,
            kbps: 3000,
            audio_kbps: 128,
            audio: AudioPick::MASTER,
        };
        let mut cmd = Command::new("ffmpeg");
        add_quality(&mut cmd, &spec, true);
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn magicyuv_stays_untagged_rgb() {
        let a = arguments("magicyuv", "out.avi", 0);
        assert!(!a.iter().any(|x| x == "-vf" || x == "-colorspace"), "{a:?}");
    }

    #[test]
    fn prores_split_files_cut_fragments_every_second() {
        let a = arguments("prores_ks", "dir/out.mov", 10);
        assert!(has(
            &a,
            ["-segment_format_options", "movflags=+empty_moov+default_base_moof:frag_duration=1000000"]
        ));
    }

    #[test]
    fn a_split_profile_file_names_its_extension() {
        let a = arguments("dnxhd", "dir/out.mxf", 10);
        assert_eq!(a.last().unwrap(), "dir/out-%03d.mxf");
    }

    #[test]
    fn tee_keeps_every_destination_apart() {
        let urls = ["rtmp://a/live/k1".to_string(), "rtmp://b/live/k|2".to_string()];
        let list = tee_list(&urls);
        assert_eq!(list.matches("[f=flv").count(), 2);
        // One dead destination must not take the others down: every slave
        // carries onfail=ignore, and the options sit inside the brackets.
        assert_eq!(list.matches("onfail=ignore").count(), 2);
        assert!(list.starts_with("[f=flv:onfail=ignore:flvflags=no_duration_filesize]rtmp://a/live/k1|["));
        assert!(list.contains("k\\|2"));
    }

    #[test]
    fn paired_buses_become_separate_tracks() {
        let args = audio_maps(2).join(" ");
        assert!(args.contains("pan=stereo|c0=c0|c1=c1[a0]"));
        assert!(args.contains("pan=stereo|c0=c2|c1=c3[a1]"));
        assert_eq!(args.matches("-map").count(), 2);
    }

    #[test]
    fn the_cause_beats_the_closing_line() {
        assert!(is_cause("Connection to tcp://x failed: Connection refused"));
        assert!(!is_cause("Conversion failed!"));
    }

    /// An encoder of 1080p at 30 fps around `child` in place of ffmpeg, whose
    /// picture writer hands its pipe back after `busy`, `behind` pictures
    /// short of ten seconds of sound.
    pub(super) fn finishing(mut child: Child, busy: Duration, behind: u64) -> Encoder {
        let pipe = child.stdin.take().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut heard, _) = listener.accept().unwrap();
        thread::spawn(move || std::io::copy(&mut heard, &mut std::io::sink()));
        let log = Arc::new(Mutex::new(FrameLog::new(30)));
        let last = Some((0, Picture::Rgba(Arc::new(Frame::new(1920, 1080)))));
        let tail = PictureTail { pipe, last, frames: 300 - behind, log: log.clone() };
        let pictures = thread::spawn(move || {
            thread::sleep(busy);
            Some(tail)
        });
        let sound = thread::spawn(move || Some(SoundTail { sock, samples: 480_000 }));
        Encoder {
            video: None,
            nv12: false,
            spare: Mutex::default(),
            audio: None,
            writers: Some((pictures, sound)),
            size: (1920, 1080),
            fps: 30,
            every: 1,
            fed: AtomicU64::new(0),
            channels: 2,
            label: String::new(),
            slot: 0,
            codec: String::new(),
            pick: AudioPick::MASTER,
            dropped: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            audio_sent: AtomicU64::new(0),
            audio_dropped: Arc::default(),
            repeated: Arc::default(),
            video_written: Arc::default(),
            audio_written: Arc::default(),
            cut: Arc::default(),
            padded: Arc::default(),
            failed: Arc::default(),
            log: Arc::default(),
            warning: Arc::default(),
            child: Arc::new(Mutex::new(Some(child))),
            pictures: log,
            began: Arc::new(AtomicU64::new(0)),
            end: Arc::new(End::new()),
            sound_until: Mutex::new(0),
            retry: None,
            hardware_fault: Arc::default(),
            log_done: Arc::default(),
            began_at: Instant::now(),
            file: None,
            failed_seen: Mutex::new(None),
        }
    }

    /// Runs for about `seconds` and never reads its input.
    pub(super) fn idle_process(seconds: u32) -> Child {
        #[cfg(windows)]
        let mut idle = {
            let mut c = Command::new("ping");
            c.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
            c
        };
        #[cfg(not(windows))]
        let mut idle = {
            let mut c = Command::new("sleep");
            c.arg(seconds.to_string());
            c
        };
        idle.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()
    }

    /// Writers that take most of the patience must not cost ffmpeg its time
    /// to write the end of the file: killed then, an mp4 does not play. One
    /// that never ends is given a whole patience of its own after the writers.
    #[test]
    fn the_end_of_the_file_gets_its_own_patience() {
        let enc = finishing(idle_process(120), Duration::from_secs(3), 0);
        let asked = Instant::now();
        assert!(!enc.finish(Duration::from_secs(8)));
        assert!(asked.elapsed() >= Duration::from_secs(11), "ended after {:?}", asked.elapsed());
    }

    /// An ffmpeg that stopped reading cannot hold the stop, nor closing the
    /// program: evening the ends waits no longer than the patience, where it
    /// used to wait for ffmpeg to go away by itself, here two minutes.
    #[test]
    fn a_stalled_encoder_cannot_hold_the_stop() {
        let enc = finishing(idle_process(120), Duration::ZERO, 30);
        let padded = enc.padded.clone();
        let (done, finished) = std::sync::mpsc::channel();
        thread::spawn(move || done.send(enc.finish(Duration::from_secs(1))));
        assert_eq!(finished.recv_timeout(Duration::from_secs(60)), Ok(false));
        let ends = Padding { pictures: 30, samples: 0, picture_end: 9.0, sound_end: 10.0 };
        assert_eq!(*padded.lock().unwrap(), Some(ends));
    }

    /// The end of each stream of a file, in seconds: (picture, sound).
    fn stream_ends(path: &str) -> (f64, f64) {
        let out = Command::new(crate::ffmpeg::program("ffprobe"))
            .args(["-v", "error", "-show_entries", "packet=stream_index,pts_time,duration_time"])
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        let mut ends = [0.0f64; 2];
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let f: Vec<f64> = line.split(',').filter_map(|v| v.trim().parse().ok()).collect();
            if let [i, pts, dur] = f[..] {
                let end = &mut ends[(i as usize).min(1)];
                *end = end.max(pts + dur);
            }
        }
        (ends[0], ends[1])
    }

    /// What a recording of a show with missed ticks came to.
    struct Recorded {
        /// Sound minus picture, in seconds, in the file's own counters and in
        /// those of what was handed over, sampled twice a second.
        in_file: Vec<f64>,
        handed_over: Vec<f64>,
        /// The end of the file's picture and sound, from ffprobe.
        file: (f64, f64),
        padded: Option<Padding>,
        repeated: u64,
    }

    /// Records `seconds` of a show whose ticks go missing: one stall of
    /// 200 ms and then a single tick now and then.
    fn recording_with_misses(path: &str, seconds: f64) -> Recorded {
        let (w, h, fps) = (160, 90, 30u32);
        let target = Target::File { path: path.into(), split_minutes: 0 };
        let spec = Spec {
            quality: None,
            every: 1,
            label: "test".into(),
            target,
            codec: "libx264".into(),
            w,
            h,
            fps,
            kbps: 1000,
            audio_kbps: 64,
            audio: AudioPick::MASTER,
        };
        let encoder = Encoder::start(spec).unwrap();
        let picture = Arc::new(Frame::new(w, h));
        let block = vec![0i16; 2 * 960];
        let (block_ns, frame_ns) = (clock::NS / 50, clock::NS / fps as u64);
        let begin = clock::now();
        let (mut sound_at, mut tick) = (begin, 0u64);
        let mut ready: Option<u64> = None;
        let gave_up = Instant::now() + Duration::from_secs(30);
        let stall_after = (seconds * 0.4 * fps as f64) as u64;
        let stall_ticks = (0.2 * fps as f64).ceil() as u64;
        let total = (seconds * fps as f64) as u64;
        let (mut in_file, mut handed_over) = (Vec::new(), Vec::new());
        let rate = AUDIO_RATE as f64;
        let mut stopped = false;
        // Ticks go from the start, and nothing is lost before the file begins.
        loop {
            assert!(Instant::now() < gave_up, "ffmpeg never became ready");
            let now = clock::now();
            // Sound is made ahead of its time, as the sound loop does.
            while sound_at <= now + block_ns {
                encoder.push_audio(block.clone(), sound_at);
                sound_at += block_ns;
            }
            let due = begin + tick * frame_ns;
            if now >= due {
                // The show starts losing ticks once the file has caught up with
                // its start, which a busy machine can delay by seconds.
                let video = encoder.video_written.load(Ordering::Relaxed) as f64 / fps as f64;
                let sound = encoder.audio_written.load(Ordering::Relaxed) as f64 / AUDIO_RATE as f64;
                // Sound is made up to one block ahead, so the two settle up to
                // a frame and a block apart.
                let settled = 1.0 / fps as f64 + block_ns as f64 / clock::NS as f64;
                if ready.is_none() && video > 0.0 && (sound - video).abs() < settled {
                    ready = Some(tick);
                }
                let n = ready.map(|from| tick - from);
                if n.is_some_and(|n| n >= total) && !stopped {
                    encoder.stop();
                    stopped = true;
                }
                if stopped && encoder.ended() {
                    break;
                }
                let missed = !stopped
                    && n.is_some_and(|n| (n >= stall_after && n < stall_after + stall_ticks) || n % 37 == 20);
                if !missed {
                    encoder.push_video(picture.clone(), due);
                }
                // From the stall on, every half second until the end.
                if let Some(n) = n
                    && !stopped
                    && n >= stall_after
                    && n % (fps as u64 / 2) == 0
                {
                    let (vw, aw) = (&encoder.video_written, &encoder.audio_written);
                    let (vs, as_) = (&encoder.sent, &encoder.audio_sent);
                    in_file.push(
                        aw.load(Ordering::Relaxed) as f64 / rate
                            - vw.load(Ordering::Relaxed) as f64 / fps as f64,
                    );
                    handed_over.push(
                        as_.load(Ordering::Relaxed) as f64 / rate
                            - vs.load(Ordering::Relaxed) as f64 / fps as f64,
                    );
                }
                tick += 1;
            }
            assert!(Instant::now() < gave_up + Duration::from_secs(60), "the recording never ended");
            thread::sleep(Duration::from_millis(1));
        }
        let (padded, repeated) = (encoder.padded.clone(), encoder.repeated.load(Ordering::Relaxed));
        assert!(encoder.finish(Duration::from_secs(10)));
        let padded = *padded.lock().unwrap();
        Recorded { in_file, handed_over, file: stream_ends(path), padded, repeated }
    }

    /// Ticks that go missing, a long stall and then single ones, are repeated
    /// in the file: the file's picture keeps pace with its sound all through,
    /// and not only once stopping evens them. What was handed over (the
    /// soak's old figures) falls behind by each missed picture, though the
    /// file does not.
    #[test]
    fn a_recording_stays_in_step_through_missed_ticks() {
        let dir = std::env::temp_dir().join("livecraft-sync");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("missed.mp4");
        let r = recording_with_misses(path.to_str().unwrap(), 14.0);
        let frame = 1.0 / 30.0;
        // Sampled from the stall on, every half second until the stop.
        assert!(r.in_file.len() >= 15, "{} samples", r.in_file.len());
        // A starved machine can hold ffmpeg back from reading for a while, which
        // delays the picture without a missed tick being at fault: the last
        // five seconds, long after the stall and many misses on, must be in step.
        let settled = &r.in_file[r.in_file.len() - 10..];
        let worst = settled.iter().fold(0.0f64, |m, g| m.max(g.abs()));
        let (before, after) = (r.handed_over[0], *r.handed_over.last().unwrap());
        eprintln!(
            "sound minus picture: in the file at most {worst:.3} s, over {} samples; handed over {before:.3} s then {after:.3} s; {} pictures repeated; ends {:?}",
            r.in_file.len(),
            r.repeated,
            r.file
        );
        // The counters are read between ticks, with sound made up to one
        // 20 ms block ahead: a frame and a block apart is in step. A lost tick
        // would add a whole frame for each of the misses, and keep growing.
        assert!(
            worst <= frame + 0.020 + 0.001,
            "picture off its sound by {worst:.3} s mid-recording: {:.3?}",
            r.in_file
        );
        assert!(after - before > 2.0 * frame, "the missed ticks did not show in what was handed over");
        let (v, a) = r.file;
        assert!((v - a).abs() <= frame + 0.001, "file picture {v:.3} s, sound {a:.3} s");
        let pad = r.padded.expect("the ends were not evened");
        assert!(pad.pictures <= 1 && pad.samples <= 1600, "stopping had to add {pad:?}");
    }

    /// Where a lit picture and a loud sound first appear in `path`, in
    /// seconds from the start of the file: (picture, sound).
    fn onsets(path: &str, w: usize, h: usize, fps: u32) -> (f64, f64) {
        let probe = Command::new(crate::ffmpeg::program("ffprobe"))
            .args(["-v", "error", "-show_entries", "stream=codec_type,start_time", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .unwrap();
        let (mut video_start, mut sound_start) = (0.0, 0.0);
        for line in String::from_utf8_lossy(&probe.stdout).lines() {
            let mut parts = line.split(',');
            let (start, kind) = (parts.next().and_then(|v| v.parse::<f64>().ok()), parts.next());
            match (start, kind) {
                (Some(s), Some("video")) => video_start = s,
                (Some(s), Some("audio")) => sound_start = s,
                _ => {}
            }
        }
        let decode = |args: &[&str]| {
            Command::new(crate::ffmpeg::program("ffmpeg"))
                .args(["-v", "error", "-i", path])
                .args(args)
                .output()
                .unwrap()
                .stdout
        };
        let pictures =
            decode(&["-map", "0:v", "-fps_mode", "passthrough", "-pix_fmt", "gray", "-f", "rawvideo", "-"]);
        let lit = pictures
            .chunks(w * h)
            .position(|p| p.iter().map(|&v| v as u64).sum::<u64>() / (w * h) as u64 > 128);
        let sound = decode(&["-map", "0:a", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"]);
        let loud = sound.chunks(2).position(|s| i16::from_le_bytes([s[0], s[1]]).abs() > 8000);
        (
            video_start + lit.expect("no lit picture in the file") as f64 / fps as f64,
            sound_start + loud.expect("no sound in the file") as f64 / AUDIO_RATE as f64,
        )
    }

    /// Records one show into a file per entry of `starts` (the time each
    /// encoder is started after the show begins, in milliseconds), all fed the
    /// same pictures and sound from then on. The picture goes from black to white and the sound
    /// from silence to a loud tone at the same moment of the shared clock: the
    /// first white picture's time, which is on the picture grid. Returns, per
    /// file, sound minus picture in milliseconds as the file says.
    fn lip_sync_of(codec: &str, ext: &str, starts: &[u64], fps: u32, lead: u64) -> Vec<f64> {
        let (w, h) = (64, 36);
        let paths: Vec<String> = (0..starts.len())
            .map(|n| {
                let name = format!("livecraft-lipsync-{}-{n}-{}-{fps}.{ext}", std::process::id(), starts[n]);
                std::env::temp_dir().join(name).to_string_lossy().into_owned()
            })
            .collect();
        let mut encoders: Vec<Encoder> = Vec::new();
        let start_one = |n: usize| {
            let spec = Spec {
                label: "lipsync".into(),
                target: Target::File { path: paths[n].clone(), split_minutes: 0 },
                codec: codec.into(),
                w,
                h,
                fps,
                kbps: 1000,
                audio_kbps: 64,
                audio: AudioPick::MASTER,
                every: 1,
                quality: None,
            };
            Encoder::start(spec).unwrap()
        };
        let (block_ns, frame_ns) = (clock::NS / 50, clock::NS / fps as u64);
        let begin = clock::now();
        // ffmpeg reads no picture while it probes the sound, some seconds in
        // which the six places of the picture queue fill and later pictures
        // are lost, as they are with a real stall. The change comes `lead`
        // seconds after every file has taken three seconds of pictures, so
        // that it is not among the lost, and on a picture tick: with the
        // change anywhere else, the first white picture would be stamped up to a
        // period after it, and the file would rightly say so.
        let (mut change_tick, mut change, mut finish) = (u64::MAX, u64::MAX, u64::MAX);
        let dark = Arc::new(Frame::solid(w, h, [0, 0, 0]));
        let bright = Arc::new(Frame::solid(w, h, [255, 255, 255]));
        let (mut sound_at, mut tick) = (begin, 0u64);
        let mut stopped = false;
        let gave_up = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < gave_up, "the recording never ended");
            let now = clock::now();
            // Each starts while the show is under way, so that its first
            // picture lands anywhere against the ticks.
            while encoders.len() < starts.len() && now >= begin + starts[encoders.len()] * 1_000_000 {
                encoders.push(start_one(encoders.len()));
            }
            if change_tick == u64::MAX
                && encoders.len() == starts.len()
                && encoders.iter().all(|e| e.sent.load(Ordering::Relaxed) >= 3 * fps as u64)
            {
                change_tick = tick + lead * fps as u64;
                change = begin + change_tick * frame_ns;
                finish = change + 2 * clock::NS;
            }
            if now >= finish && !stopped {
                encoders.iter().for_each(Encoder::stop);
                stopped = true;
            }
            if stopped && encoders.iter().all(Encoder::ended) {
                break;
            }
            // Both loops keep feeding a stopped output until it has ended.
            while sound_at <= now + block_ns {
                let block: Vec<i16> = (0..AUDIO_RATE / 50)
                    .flat_map(|i| {
                        let t = sound_at + (i as u64 * clock::NS / AUDIO_RATE as u64);
                        let v = if t < change {
                            0
                        // A 1 kHz square wave: a tone at half the rate would
                        // not survive AAC.
                        } else if (i / 24) % 2 == 0 {
                            20000
                        } else {
                            -20000
                        };
                        [v, v]
                    })
                    .collect();
                for e in &encoders {
                    e.push_audio(block.clone(), sound_at);
                }
                sound_at += block_ns;
            }
            let due = begin + tick * frame_ns;
            if now >= due {
                let picture = if tick < change_tick { dark.clone() } else { bright.clone() };
                for e in &encoders {
                    e.push_video(picture.clone(), due);
                }
                tick += 1;
            }
            thread::sleep(Duration::from_millis(1));
        }
        let mut offsets = Vec::new();
        for (e, path) in encoders.into_iter().zip(&paths) {
            assert!(e.finish(Duration::from_secs(10)));
            let (picture, sound) = onsets(path, w, h, fps);
            let _ = std::fs::remove_file(path);
            offsets.push((sound - picture) * 1000.0);
        }
        offsets
    }

    /// Where the file starts against the picture ticks differs at every
    /// start. A picture and a sound stamped with the same moment must land at
    /// the same time in the file whatever it is, at any rate: the true offset
    /// is nil, to within the sound block the detector steps by and a
    /// millisecond.
    #[test]
    #[ignore = "needs FFmpeg and about a minute"]
    fn lip_sync_does_not_depend_on_when_the_output_starts() {
        let mut offsets = Vec::new();
        let mut aac = Vec::new();
        // 30 and 60 fps: periods that are not whole milliseconds, where a
        // rounding to the wrong tick shows most.
        for fps in [30u32, 60] {
            for n in [0u64, 13] {
                offsets.extend(lip_sync_of("magicyuv", "avi", &[n], fps, 2));
                offsets.extend(lip_sync_of("magicyuv", "mkv", &[n], fps, 2));
                // The common case, where B-frames can shift pictures.
                aac.extend(lip_sync_of("libx264", "mp4", &[n], fps, 2));
            }
        }
        eprintln!("sound minus picture per start (ms): {offsets:.2?}");
        let worst = offsets.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(worst <= 1.0, "sound is {worst:.2} ms from its picture: {offsets:.2?}");
        // Decoded, AAC reads one frame of 1024 samples late, the same at
        // every start and in mkv as well: the encoder's delay, not where the
        // file starts. B-frames shift nothing measurable: the file states
        // where its first picture is, and the measure adds that.
        eprintln!("libx264 in mp4, sound minus picture per start (ms): {aac:.2?}");
        let frame = 1024.0 * 1000.0 / AUDIO_RATE as f64;
        let worst = aac.iter().fold(0.0f64, |m, v| m.max((v - frame).abs()));
        assert!(worst <= 1.0, "libx264 in mp4 is {worst:.2} ms from one AAC frame late: {aac:.2?}");
    }

    /// The short case of the two checks below, for every run: a file started
    /// 13 ms into the show, sound and picture changing together
    /// once the file runs. Loaded, the encoder may start late, but both are placed
    /// by their stamps, so the offset stays nil.
    #[test]
    fn lip_sync_holds_for_a_start_between_ticks() {
        if !have_ffmpeg() {
            return;
        }
        let offsets = lip_sync_of("magicyuv", "mkv", &[13], 30, 1);
        assert!(offsets[0].abs() <= 1.0, "sound is {:.2} ms from its picture", offsets[0]);
    }

    /// Stopped before its first picture, an output ends at once, and a
    /// picture stamped after the stop cannot start a file that was never
    /// there.
    #[test]
    fn a_stop_before_the_first_picture_ignores_later_pictures() {
        if !have_ffmpeg() {
            return;
        }
        let path = std::env::temp_dir().join(format!("livecraft-stopfirst-{}.mkv", std::process::id()));
        let spec = Spec {
            label: "stopfirst".into(),
            target: Target::File { path: path.to_string_lossy().into_owned(), split_minutes: 0 },
            codec: "magicyuv".into(),
            w: 64,
            h: 36,
            fps: 30,
            every: 1,
            kbps: 1000,
            quality: None,
            audio_kbps: 64,
            audio: AudioPick::MASTER,
        };
        let enc = Encoder::start(spec).unwrap();
        // ffmpeg takes the sound connection soon after it starts.
        thread::sleep(Duration::from_secs(2));
        enc.stop();
        assert!(enc.ended(), "a stop before any picture has nothing to wait for");
        let stop = enc.end.at.load(Ordering::Acquire);
        let late = Arc::new(Frame::solid(64, 36, [255, 255, 255]));
        for n in 0..3 {
            enc.push_video(late.clone(), stop + n * clock::NS / 30);
        }
        thread::sleep(Duration::from_millis(500));
        assert_eq!(enc.began.load(Ordering::Acquire), NOT_YET, "a picture after the stop set the origin");
        assert!(enc.pictures().lock().unwrap().first().is_none(), "a picture after the stop was written");
        let finished = enc.finish(Duration::from_secs(10));
        let _ = std::fs::remove_file(path);
        assert!(finished, "the encoder did not finish");
    }

    /// Sound waiting for a first picture that never comes is kept to a couple
    /// of seconds, and what is let go is counted.
    #[test]
    fn sound_waiting_for_the_first_picture_is_capped() {
        let mut waiting = VecDeque::new();
        let mut held = 0;
        let mut gone = 0;
        let block = AUDIO_RATE / 50;
        for n in 0..500u64 {
            gone += hold_sound(&mut waiting, &mut held, (n, vec![0i16; block * 2]), 2);
        }
        assert_eq!(held, WAITING_SOUND);
        assert_eq!(waiting.iter().map(|(_, b)| b.len() / 2).sum::<usize>(), held);
        assert_eq!(gone as usize, 500 * block - WAITING_SOUND);
        // The oldest went, the newest stayed.
        assert_eq!(waiting.back().map(|b| b.0), Some(499));
        assert_eq!(waiting.front().map(|b| b.0), Some(500 - (WAITING_SOUND / block) as u64));
    }

    /// A recording and a stream-style second encoder started a few
    /// milliseconds apart from the same feed put sound and picture in the
    /// same place.
    #[test]
    #[ignore = "needs FFmpeg and about a minute"]
    fn a_second_output_started_later_agrees_with_the_first() {
        for fps in [25u32, 30] {
            let offsets = lip_sync_of("magicyuv", "mkv", &[0, 9, 31], fps, 2);
            eprintln!("fps {fps}: sound minus picture per output (ms): {offsets:.2?}");
            let (low, high) = offsets.iter().fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
            assert!(high - low <= 5.0, "outputs disagree, {low:.2} to {high:.2} ms: {offsets:.2?}");
            assert!(low.abs() <= 1.0 && high.abs() <= 1.0, "off the picture: {offsets:.2?}");
        }
    }

    /// Only an output with a hardware encoder waits for ffmpeg's last words,
    /// and even it not when they already say whose fault the end is.
    #[test]
    fn only_a_hardware_output_waits_for_the_last_words() {
        let mut enc = finishing(idle_process(2), Duration::ZERO, 0);
        assert!(enc.last_words_in(), "a software encoder is judged at once");
        enc.retry = Some(Spec {
            label: String::new(),
            target: Target::Srt(String::new()),
            codec: "h264_nvenc".into(),
            w: 1920,
            h: 1080,
            fps: 30,
            every: 1,
            kbps: 6000,
            quality: None,
            audio_kbps: 160,
            audio: AudioPick::MASTER,
        });
        assert!(!enc.last_words_in(), "a hardware one with nothing said yet waits");
        *enc.log.lock().unwrap() = "[flv @ 0] Error number -10054 occurred: Connection reset".into();
        assert!(enc.last_words_in(), "its destination is already blamed");
        *enc.log.lock().unwrap() = String::new();
        enc.hardware_fault.store(true, Ordering::Relaxed);
        assert!(enc.last_words_in(), "and so is the card");
    }
}

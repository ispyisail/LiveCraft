//! Decoding on the graphics card, only where it was measured to pay off.
//!
//! On an RTX 4070 with a Ryzen 7 5800X, decoding and fitting a 4K H.264 or
//! HEVC file to 1080p kept 1.5 to 2.8 cores busy in software and 0.6 to 0.75
//! with D3D11. At 1080p the card saved at most a quarter of a core but made
//! every start and seek 0.2 to 1.5 s slower, which an operator feels on each
//! cue. So files go to the card above 1080p60's worth of pixels; a file not
//! yet measured starts in software while ffprobe is asked on the side. A
//! network stream is opened once and not seeked, so it always goes to the card.
//!
//! What a 1080p file costs in software depends mostly on its bitrate. On a
//! Quadro P2200, decoding and piping a busy 1080p25 H.264 file as NV12 kept
//! 0.71 to 0.82 cores busy in software up to 15 Mbit/s and 0.52 to 0.58 with
//! D3D11, while each start and seek took 0.3 to 0.4 s longer on the card. At
//! 20 Mbit/s it was 1.08 against 0.64 cores, at 35 Mbit/s 1.32 against 0.53
//! (eight such files at once: 7.4 cores against 3.8). So a file of
//! `CARD_BITRATE` or more goes to the card whatever its size.

use crate::deinterlace::FieldOrder;
use std::collections::BTreeMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// What is known of one file: how it looked when asked about (a file that
/// changes is asked about again) and what ffprobe said.
struct Entry {
    stamp: Option<(SystemTime, u64)>,
    state: State,
}

enum State {
    /// ffprobe is reading it.
    Probing,
    Known(bool),
    /// ffprobe could not tell (a share that is down, a locked file). Not
    /// remembered for long: the next question after a while tries again.
    Failed(Instant),
}

static KNOWN: Mutex<BTreeMap<String, Entry>> = Mutex::new(BTreeMap::new());

/// What ffprobe said of each file's picture, as it was when asked: it chooses
/// how the file's pictures are piped (see `sources::Pipe`).
static LOOKS: Mutex<BTreeMap<String, (Option<(SystemTime, u64)>, Look)>> = Mutex::new(BTreeMap::new());

/// How long a file starting waits for what ffprobe says of it, the first
/// time it is asked about. After that, or for a file the lists asked about
/// ahead, there is nothing to wait for.
const LOOK_WAIT: Duration = Duration::from_millis(1500);

/// What a file's picture is like, as far as piping it goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// No alpha channel.
    pub opaque: bool,
    /// How the frames' fields were taken, for deinterlacing.
    pub order: FieldOrder,
    /// Frames a second, when the file says.
    pub fps: Option<f64>,
}

/// Whether a pixel format ffprobe names has no alpha, of the ones known to
/// have none: an unknown one is taken to have it, which only costs speed.
fn opaque(pix_fmt: &str) -> bool {
    const PLAIN: [&str; 12] = [
        "nv12", "nv21", "gray", "gray10le", "gray12le", "rgb24", "bgr24", "uyvy422", "yuyv422", "yvyu422",
        "rgb0", "bgr0",
    ];
    (pix_fmt.starts_with("yuv") && !pix_fmt.starts_with("yuva"))
        || pix_fmt.starts_with("p0")
        || pix_fmt.starts_with("p2")
        || pix_fmt.starts_with("p4")
        || (pix_fmt.starts_with("gbrp") && !pix_fmt.starts_with("gbrap"))
        || PLAIN.contains(&pix_fmt)
}

/// What is known of a file's picture, waiting a moment for ffprobe the first
/// time. `None` when it could not tell in time, or the file has no picture.
pub fn look(path: &str) -> Option<Look> {
    let found = || {
        let known = LOOKS.lock().unwrap();
        known.get(path).filter(|(stamp, _)| *stamp == self::stamp(path)).map(|(_, l)| l.clone())
    };
    if let Some(l) = found() {
        return Some(l);
    }
    ask_ahead(vec![path.to_string()]);
    let until = Instant::now() + LOOK_WAIT;
    while Instant::now() < until {
        if let Some(l) = found() {
            return Some(l);
        }
        if !matches!(KNOWN.lock().unwrap().get(path), Some(Entry { state: State::Probing, .. })) {
            // Answered without a picture, or not at all.
            return found();
        }
        thread::sleep(Duration::from_millis(5));
    }
    None
}

/// How long ffprobe may take, and how long a failed answer is believed.
const PROBE_LIMIT: Duration = Duration::from_secs(10);
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The ffmpeg input options that move decoding to the graphics card.
pub type Hardware = &'static [&'static str];

/// D3D11 is offered by every vendor's driver on Windows. For a codec the card
/// does not know, ffmpeg quietly decodes in software instead. Linux and macOS
/// have no such common name, so decoding stays on the processor there.
#[cfg(windows)]
pub const CARD: Option<Hardware> = Some(&["-hwaccel", "d3d11va"]);
#[cfg(not(windows))]
pub const CARD: Option<Hardware> = None;

/// The most pixels per second still decoded by the processor: 1080p60.
const SOFTWARE_LIMIT: u64 = 1920 * 1080 * 60;

/// The least video bitrate, in bits per second, sent to the card whatever the
/// picture's size: below it the card saved about a fifth of a core per file
/// but cost every cue 0.3 to 0.4 s.
const CARD_BITRATE: u64 = 20_000_000;

/// Codecs D3D11 decodes; anything else would only pay for opening the card.
const CARD_CODECS: [&str; 7] = ["h264", "hevc", "vp9", "av1", "mpeg2video", "vc1", "wmv3"];

/// What the first video stream of a file holds.
#[derive(Clone, Debug, PartialEq)]
struct Picture {
    codec: String,
    width: u64,
    height: u64,
    fps: f64,
    /// Missing when the line did not ask for it.
    pix_fmt: Option<String>,
    /// Missing when the line did not ask for it.
    order: Option<FieldOrder>,
    /// What the container said, `None` when it did not.
    declared_fps: Option<f64>,
    /// Bits per second of the video, or of the whole file where the container
    /// does not say (Matroska); `None` when neither is known.
    bit_rate: Option<u64>,
}

impl Picture {
    /// Reads ffprobe's `codec_name,width,height,pix_fmt,field_order,
    /// avg_frame_rate,bit_rate` line, the pixel format, the field order and
    /// the bitrate being optional.
    fn parse(line: &str) -> Option<Self> {
        let mut f = line.trim().split(',');
        let codec = f.next()?.to_string();
        let width = f.next()?.parse().ok()?;
        let height = f.next()?.parse().ok()?;
        let rest: Vec<&str> = f.filter(|s| !s.is_empty()).collect();
        let bits = |b: &str| b.parse().ok();
        let (pix_fmt, order, rate, bit_rate) = match rest.as_slice() {
            [rate] => (None, None, *rate, None),
            [pix, rate] => (Some(pix.to_string()), None, *rate, None),
            // A rate is a fraction: that tells a missing field order from a
            // missing bitrate.
            [pix, rate, b] if rate.contains('/') => (Some(pix.to_string()), None, *rate, bits(b)),
            [pix, order, rate] => (Some(pix.to_string()), Some(FieldOrder::parse(order)), *rate, None),
            // The bitrate is "N/A" where the container does not say.
            [pix, order, rate, b] => (Some(pix.to_string()), Some(FieldOrder::parse(order)), *rate, bits(b)),
            _ => return None,
        };
        let fps = match rate.split_once('/') {
            Some((n, d)) => {
                n.parse::<f64>().ok()? / d.parse::<f64>().ok().filter(|d| *d > 0.0).unwrap_or(1.0)
            }
            None => 0.0,
        };
        // Some containers do not say; the common rate is the fair guess.
        let declared_fps = (fps > 0.0).then_some(fps);
        let fps = declared_fps.unwrap_or(30.0);
        Some(Self { codec, width, height, fps, pix_fmt, order, declared_fps, bit_rate })
    }

    fn look(&self) -> Option<Look> {
        let pix = self.pix_fmt.as_deref()?;
        Some(Look {
            opaque: opaque(pix),
            order: self.order.unwrap_or(FieldOrder::Unknown),
            fps: self.declared_fps,
        })
    }

    fn worth_the_card(&self) -> bool {
        CARD_CODECS.contains(&self.codec.as_str())
            && ((self.width * self.height) as f64 * self.fps > SOFTWARE_LIMIT as f64 + 1.0
                || self.bit_rate.is_some_and(|b| b >= CARD_BITRATE))
    }
}

/// Runs a command and returns what it printed, or `None` when it could not
/// start, failed, or did not finish within `limit` (its whole tree is then
/// ended, so a dead share cannot leave probes behind).
pub(crate) fn run_limited(mut cmd: Command, limit: Duration) -> Option<String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut text = String::new();
        let mut bytes = Vec::new();
        if out.read_to_end(&mut bytes).is_ok() {
            text.push_str(&String::from_utf8_lossy(&bytes));
            let _ = tx.send(text);
        }
    });
    let text = rx.recv_timeout(limit).ok();
    if text.is_none() {
        crate::platform::end_process_tree(&mut child);
    }
    // Never wait without a limit: a process stuck in a driver call cannot exit.
    let status = crate::ffmpeg::finish(&mut child, Duration::from_secs(3))?;
    if status.success() { text } else { None }
}

/// `Err` when ffprobe gave no answer, `Ok(None)` when the file has no picture.
fn probe(path: &str) -> Result<Option<Picture>, ()> {
    let mut cmd = Command::new(crate::ffmpeg::program("ffprobe"));
    cmd.args(["-v", "error", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "stream=codec_name,width,height,pix_fmt,field_order,avg_frame_rate,bit_rate:format=bit_rate",
            "-of",
            "csv=p=0",
        ])
        .arg(path);
    let text = run_limited(cmd, PROBE_LIMIT).ok_or(())?;
    Ok(read_probe(&text))
}

/// The picture of ffprobe's answer: the stream's line, then the whole file's
/// bitrate alone on a line, used where the stream gives none.
fn read_probe(text: &str) -> Option<Picture> {
    let mut picture = text.lines().find_map(Picture::parse)?;
    if picture.bit_rate.is_none() {
        picture.bit_rate = text.lines().find_map(|l| l.trim().parse().ok());
    }
    Some(picture)
}

type Stamp = Option<(SystemTime, u64)>;

/// A file's modification time and size; `None` for what is not a local file.
fn stamp(path: &str) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

enum Need {
    Answer(Option<bool>),
    Probe,
}

/// Whether an entry still holds good for a file that looks like `stamp` now.
fn consult(entry: Option<&Entry>, stamp: Stamp, now: Instant) -> Need {
    match entry {
        None => Need::Probe,
        Some(e) if e.stamp != stamp => Need::Probe,
        Some(Entry { state: State::Probing, .. }) => Need::Answer(None),
        Some(Entry { state: State::Known(heavy), .. }) => Need::Answer(Some(*heavy)),
        Some(Entry { state: State::Failed(at), .. }) if now.duration_since(*at) >= RETRY_AFTER => Need::Probe,
        Some(Entry { state: State::Failed(_), .. }) => Need::Answer(None),
    }
}

/// Whether this file is heavy enough for the card, once known. The first
/// question starts finding out on the side: a picture never waits for it.
pub fn verdict(path: &str) -> Option<bool> {
    let now = stamp(path);
    {
        let known = KNOWN.lock().unwrap();
        if let Need::Answer(a) = consult(known.get(path), now, Instant::now()) {
            return a;
        }
    }
    ask_ahead(vec![path.to_string()]);
    None
}

/// Finds out about files that will play later, one after the other.
pub fn ask_ahead(paths: Vec<String>) {
    let fresh: Vec<(String, Stamp)> = {
        let mut known = KNOWN.lock().unwrap();
        let mut fresh = Vec::new();
        for path in paths {
            let now = stamp(&path);
            if let Need::Probe = consult(known.get(&path), now, Instant::now()) {
                known.insert(path.clone(), Entry { stamp: now, state: State::Probing });
                fresh.push((path, now));
            }
        }
        fresh
    };
    if fresh.is_empty() {
        return;
    }
    thread::spawn(move || {
        for (path, stamp) in fresh {
            let state = match probe(&path) {
                Ok(picture) => {
                    // Before the answer is known: `look` stops waiting at it.
                    if let Some(l) = picture.as_ref().and_then(Picture::look) {
                        LOOKS.lock().unwrap().insert(path.clone(), (stamp, l));
                    }
                    State::Known(picture.is_some_and(|p| p.worth_the_card()))
                }
                Err(()) => State::Failed(Instant::now()),
            };
            KNOWN.lock().unwrap().insert(path, Entry { stamp, state });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_ffprobe_says() {
        let p = Picture::parse("hevc,3840,2160,30000/1001\r").unwrap();
        assert_eq!((p.codec.as_str(), p.width, p.height), ("hevc", 3840, 2160));
        assert!((p.fps - 29.97).abs() < 0.01);
        assert_eq!(Picture::parse("h264,1920,1080,0/0").unwrap().fps, 30.0, "unknown rate");
        assert_eq!(Picture::parse(""), None);
        assert_eq!(Picture::parse("png,N/A,N/A,25/1"), None);
    }

    #[test]
    fn the_pixel_format_tells_whether_there_is_alpha() {
        let p = Picture::parse("h264,1920,1080,yuv420p,50/1\r").unwrap();
        assert_eq!(p.fps, 50.0);
        assert_eq!(p.look(), Some(Look { opaque: true, order: FieldOrder::Unknown, fps: Some(50.0) }));
        for opaque_one in ["yuvj422p", "nv12", "yuv422p10le", "rgb24", "gbrp", "p010le"] {
            assert!(opaque(opaque_one), "{opaque_one}");
        }
        for with_alpha in
            ["rgba", "bgra", "yuva420p", "yuva444p12le", "gbrap", "argb", "ya8", "pal8", "weird"]
        {
            assert!(!opaque(with_alpha), "{with_alpha}");
        }
        assert_eq!(Picture::parse("png,64,64,rgba,25/1").unwrap().look().map(|l| l.opaque), Some(false));
        assert_eq!(Picture::parse("h264,1920,1080,25/1").unwrap().look(), None, "no format asked for");
    }

    #[test]
    fn the_field_order_and_rate_are_read_for_deinterlacing() {
        let look = |line: &str| Picture::parse(line).unwrap().look().unwrap();
        let i = look("mpeg2video,1920,1080,yuv422p,tt,25/1,");
        assert_eq!((i.order, i.fps), (FieldOrder::Tff, Some(25.0)));
        assert_eq!(look("mpeg2video,720,576,yuv420p,bb,25/1").order, FieldOrder::Bff);
        assert_eq!(look("h264,1920,1080,yuv420p,progressive,50/1").order, FieldOrder::Progressive);
        assert_eq!(look("vp9,1920,1080,yuv420p,unknown,30000/1001").order, FieldOrder::Unknown);
        assert_eq!(look("h264,1920,1080,yuv420p,tt,0/0").fps, None, "a container that does not say");
    }

    #[test]
    fn asking_again_keeps_what_is_known() {
        let path = "C:/déjà/lu.mp4";
        KNOWN.lock().unwrap().insert(path.into(), Entry { stamp: None, state: State::Known(true) });
        ask_ahead(vec![path.into(), path.into()]);
        assert_eq!(verdict(path), Some(true), "must not be asked again and forgotten meanwhile");
    }

    #[test]
    fn a_changed_file_is_asked_about_again() {
        let then = Some((SystemTime::UNIX_EPOCH + Duration::from_secs(10), 100));
        let known = Entry { stamp: then, state: State::Known(true) };
        let now = Instant::now();
        assert!(matches!(consult(Some(&known), then, now), Need::Answer(Some(true))));
        let rewritten = Some((SystemTime::UNIX_EPOCH + Duration::from_secs(20), 100));
        assert!(matches!(consult(Some(&known), rewritten, now), Need::Probe), "new modification time");
        let longer = Some((SystemTime::UNIX_EPOCH + Duration::from_secs(10), 200));
        assert!(matches!(consult(Some(&known), longer, now), Need::Probe), "new size");
        assert!(matches!(consult(None, then, now), Need::Probe));
    }

    #[test]
    fn a_failed_probe_is_tried_again_after_a_while() {
        let failed = Entry { stamp: None, state: State::Failed(Instant::now()) };
        assert!(matches!(consult(Some(&failed), None, Instant::now()), Need::Answer(None)));
        let later = Instant::now() + RETRY_AFTER;
        assert!(matches!(consult(Some(&failed), None, later), Need::Probe));
    }

    // Uses `cmd` and `ping`.
    #[cfg(windows)]
    #[test]
    fn a_probe_that_hangs_is_ended() {
        let mut cmd = Command::new("ping");
        cmd.args(["-n", "100", "127.0.0.1"]);
        let started = Instant::now();
        assert_eq!(run_limited(cmd, Duration::from_millis(300)), None);
        // The command would run for 100 s; the slack is for a machine under load.
        assert!(started.elapsed() < Duration::from_secs(40), "must not wait for the command");
        let mut quick = Command::new("cmd");
        quick.args(["/c", "echo", "hello"]);
        assert_eq!(run_limited(quick, Duration::from_secs(10)).as_deref().map(str::trim), Some("hello"));
    }

    #[test]
    fn only_heavy_pictures_go_to_the_card() {
        let at = |line: &str| Picture::parse(line).unwrap().worth_the_card();
        assert!(at("hevc,3840,2160,25/1"), "4K is where the card wins");
        assert!(at("h264,2560,1440,60/1"));
        assert!(!at("h264,1920,1080,60/1"), "1080p60 starts faster in software");
        assert!(!at("h264,1920,1080,30/1"));
        assert!(!at("h264,1280,720,60/1"));
        assert!(!at("prores,3840,2160,25/1"), "the card cannot decode it");
        assert!(at("h264,1920,1080,yuv420p,25/1,20000000"), "a heavy 1080p file is worth it");
        assert!(at("h264,1280,720,yuv420p,50/1,35000000"));
        assert!(!at("h264,1920,1080,yuv420p,25/1,15000000"), "a light one starts faster in software");
        assert!(!at("h264,1920,1080,yuv420p,25/1,N/A"), "nothing known of its bitrate");
        assert!(!at("prores,1920,1080,yuv422p10le,25/1,180000000"), "the card cannot decode it");
    }

    #[test]
    fn a_file_whose_stream_gives_no_bitrate_is_judged_by_the_whole_file() {
        let mkv = read_probe("h264,1920,1080,yuv420p,25/1,N/A\r\n20753090\r\n").unwrap();
        assert_eq!(mkv.bit_rate, Some(20_753_090));
        assert!(mkv.worth_the_card());
        let mp4 = read_probe("h264,1920,1080,yuv420p,25/1,8100881\n8176680\n").unwrap();
        assert_eq!(mp4.bit_rate, Some(8_100_881), "the video's own bitrate comes first");
        assert!(!mp4.worth_the_card());
        assert_eq!(read_probe("8176680\n"), None, "no picture");
        // With the field order asked for too, as the deinterlacer does.
        let both = read_probe("h264,1920,1080,yuv420p,tt,25/1,N/A\n20753090\n").unwrap();
        assert_eq!((both.order, both.fps, both.bit_rate), (Some(FieldOrder::Tff), 25.0, Some(20_753_090)));
        let unsaid = Picture::parse("h264,1920,1080,yuv420p,,25/1,20751017").unwrap();
        assert_eq!((unsaid.order, unsaid.bit_rate), (None, Some(20_751_017)), "no field order given");
        let no_bits = Picture::parse("h264,1920,1080,yuv420p,progressive,25/1").unwrap();
        assert_eq!((no_bits.order, no_bits.bit_rate), (Some(FieldOrder::Progressive), None));
    }

    /// What ffprobe says of real files, light and heavy, in MP4 and Matroska.
    #[test]
    fn ffprobe_tells_a_heavy_file_from_a_light_one() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-bitrate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, mbits: u32| {
            let path = dir.join(name).to_string_lossy().into_owned();
            let rate = format!("{mbits}M");
            let made = crate::sources::ffmpeg()
                .args(["-y", "-v", "error", "-f", "lavfi"])
                .args(["-i", "testsrc2=size=1920x1080:rate=25:duration=2,noise=alls=25:allf=t"])
                .args(["-c:v", "libx264", "-preset", "ultrafast", "-b:v", &rate, "-maxrate", &rate])
                .args(["-bufsize", &rate, "-pix_fmt", "yuv420p"])
                .arg(&path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(made.success());
            probe(&path).unwrap().unwrap()
        };
        let light = make("light.mp4", 6);
        let heavy = make("heavy.mkv", 30);
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("light {:?}, heavy {:?}", light.bit_rate, heavy.bit_rate);
        assert!(!light.worth_the_card(), "{light:?}");
        assert!(heavy.worth_the_card(), "{heavy:?}");
    }
}

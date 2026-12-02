//! The graphics card's own video encoder, chosen by default.
//!
//! Recordings and streams cost about three cores each with libx264 at 1080p50,
//! the most of anything in the program, where NVENC, AMF and Quick Sync do it
//! on silicon that is otherwise idle. "Automatic" (`AUTO`) means the first of
//! those that really encodes on this computer, else libx264.
//!
//! Listed in `ffmpeg -encoders` is not enough: a build lists encoders the
//! hardware cannot run. Each candidate is tried once with a short real encode,
//! with the arguments a stream uses, so that an encoder that opens but refuses
//! one of them is not chosen either. The answer is kept; an answer of "none"
//! is tried again after a while, as a card busy with another program may have
//! been out of sessions only then.

use crate::ffmpeg::Test;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

/// What a saved codec says when the program is to choose.
pub const AUTO: &str = "auto";

/// What "automatic" falls back to.
pub const SOFTWARE: &str = "libx264";

/// Hardware H.264 encoders in the order they are preferred. NVENC first: it
/// is the one with a CPU cost near zero and the widest reach; AMF and Quick
/// Sync follow. H.264 only, as every streaming service reads it.
const CANDIDATES: [&str; 3] = ["h264_nvenc", "h264_amf", "h264_qsv"];

/// How long a hardware encoder that failed to start is left alone by
/// "automatic", and how long a probe that found nothing is believed.
const REST: Duration = Duration::from_secs(5 * 60);

/// What an output is for, which decides how its hardware encoder is set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Use {
    /// A file: pictures are not needed the moment they are made.
    Recording,
    /// A stream to a server: constant bitrate, no delay in the encoder.
    Stream,
}

/// Any encoder that needs particular hardware, however it is set.
pub fn is_hardware(codec: &str) -> bool {
    codec.ends_with("_nvenc") || codec.ends_with("_amf") || codec.ends_with("_qsv")
}

/// The encoder specific arguments after `-c:v`, `-pix_fmt` and `-g`, for the
/// encoders that `is_tuned`. Bitrate is the average asked for: a stream
/// holds it constant, a file lets the encoder spend more on hard moments.
pub fn video_args(codec: &str, usage: Use, kbps: u32) -> Option<Vec<String>> {
    let k = kbps.max(100);
    let (avg, peak, buffer) = match usage {
        Use::Stream => (k, k, k),
        Use::Recording => (k, k + k / 2, k * 2),
    };
    let rate = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = ["-profile:v", "high"].map(String::from).into();
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(
            ["-b:v", &format!("{avg}k"), "-maxrate", &format!("{peak}k"), "-bufsize", &format!("{buffer}k")]
                .map(String::from),
        );
        v
    };
    Some(match (codec, usage) {
        // p4 is the middle of NVENC's presets: its picture is as good as
        // veryfast x264 at the same bitrate for about a fifth of a core.
        ("h264_nvenc", Use::Stream) => {
            rate(&["-preset", "p4", "-tune", "ll", "-rc", "cbr", "-bf", "0", "-spatial-aq", "1"])
        }
        ("h264_nvenc", Use::Recording) => {
            rate(&["-preset", "p4", "-tune", "hq", "-rc", "vbr", "-bf", "2", "-spatial-aq", "1"])
        }
        ("h264_amf", Use::Stream) => rate(&["-usage", "lowlatency", "-quality", "balanced", "-rc", "cbr"]),
        ("h264_amf", Use::Recording) => {
            rate(&["-usage", "transcoding", "-quality", "balanced", "-rc", "vbr_peak"])
        }
        // Quick Sync keeps a constant rate when maximum and average agree.
        ("h264_qsv", Use::Stream) => rate(&["-preset", "veryfast", "-bf", "0"]),
        ("h264_qsv", Use::Recording) => rate(&["-preset", "medium", "-bf", "2"]),
        _ => return None,
    })
}

/// The whole encoder part of a test encode: what a stream to this encoder uses.
fn probe_args(codec: &str) -> Vec<String> {
    let mut v: Vec<String> = ["-c:v", codec, "-pix_fmt", "nv12", "-g", "100"].map(String::from).into();
    v.extend(video_args(codec, Use::Stream, 6000).unwrap_or_default());
    v
}

/// What the tries came to.
#[derive(Clone, Debug)]
pub struct Detected {
    /// One entry per candidate tried, in order. The tries stop at the first
    /// that works, so later ones are missing.
    pub results: Vec<(String, Test)>,
    /// Candidates the ffmpeg lists at all.
    listed: usize,
    at: Instant,
}

impl Detected {
    pub fn new(results: Vec<(String, Test)>, listed: usize) -> Self {
        Self { results, listed, at: Instant::now() }
    }

    /// The preferred candidate that works and is not `resting`.
    pub fn best(&self, resting: &[String]) -> Option<&str> {
        CANDIDATES.iter().copied().find(|c| {
            !resting.iter().any(|r| r == c) && self.results.iter().any(|(n, t)| n == c && *t == Test::Works)
        })
    }

    /// Nothing worked although something was there to try, long enough ago
    /// for the reason to have gone.
    fn stale(&self) -> bool {
        self.listed > 0 && !self.results.iter().any(|(_, t)| *t == Test::Works) && self.at.elapsed() > REST
    }
}

/// What a choice of codec comes to once the hardware is known.
pub fn choose(codec: &str, best: Option<&str>) -> String {
    if codec == AUTO { best.unwrap_or(SOFTWARE).to_string() } else { codec.to_string() }
}

fn probe() -> Detected {
    let caps = crate::ffmpeg::capabilities();
    let mut results = Vec::new();
    let listed: Vec<&str> =
        CANDIDATES.iter().copied().filter(|c| caps.encoders.iter().any(|e| e == c)).collect();
    for name in &listed {
        let test = crate::ffmpeg::try_encoder(&probe_args(name));
        let works = test == Test::Works;
        results.push((name.to_string(), test));
        if works {
            break;
        }
    }
    Detected::new(results, listed.len())
}

static FOUND: Mutex<Option<Detected>> = Mutex::new(None);

/// Encoders that failed to start lately, and when.
static RESTING: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

fn resting() -> Vec<String> {
    let mut list = RESTING.lock().unwrap_or_else(|e| e.into_inner());
    list.retain(|(_, at)| at.elapsed() < REST);
    list.iter().map(|(n, _)| n.clone()).collect()
}

/// A hardware encoder that failed to start is not chosen by "automatic" again
/// for a while: a stream that fell back must not try it on every restart.
pub fn rest(codec: &str) {
    RESTING.lock().unwrap_or_else(|e| e.into_inner()).push((codec.to_string(), Instant::now()));
}

/// Tries the encoders when nobody has yet, and holds every other caller until
/// that is done, as they would only start the same tries again.
fn detected<R>(f: impl FnOnce(&Detected) -> R) -> R {
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    if found.as_ref().is_none_or(Detected::stale) {
        *found = Some(probe());
    }
    f(found.as_ref().expect("just set"))
}

/// Tries the encoders in the background, so that the first output does not
/// wait for them. Call it once ffmpeg is known to be there.
pub fn start_probe() {
    thread::spawn(|| detected(|_| ()));
}

/// The encoder to start for `codec`: itself, or for `AUTO` the best working
/// hardware encoder, else libx264. The first call may wait for the tries.
pub fn resolve(codec: &str) -> String {
    if codec != AUTO {
        return codec.to_string();
    }
    let resting = resting();
    detected(|d| choose(codec, d.best(&resting)))
}

/// What `resolve(AUTO)` would give, if the tries are done: for showing, so it
/// never waits.
pub fn resolved_if_known() -> Option<String> {
    let found = FOUND.try_lock().ok()?;
    let d = found.as_ref()?;
    Some(choose(AUTO, d.best(&resting())))
}

/// What the person calls an encoder, short.
pub fn short_name(codec: &str) -> &'static str {
    match codec {
        "h264_nvenc" | "hevc_nvenc" | "av1_nvenc" => "NVENC",
        "h264_amf" | "hevc_amf" => "AMF",
        "h264_qsv" | "hevc_qsv" => "Quick Sync",
        _ => "x264 (CPU)",
    }
}

/// Whether a line ffmpeg printed says the hardware encoder could not be
/// started: no card for it, no session left, or a refused setting.
pub fn is_encoder_fault(line: &str) -> bool {
    let l = line.to_lowercase();
    let failed = [
        "error",
        "failed",
        "cannot",
        "could not",
        "no capable",
        "not supported",
        "unsupported",
        "incompatible",
    ]
    .iter()
    .any(|w| l.contains(w));
    let hardware = ["nvenc", "amf", "qsv", "mfx", "cuda", "capable device", "openencodesession"]
        .iter()
        .any(|w| l.contains(w));
    // ffmpeg names the encoder on a muxer's error too ("[vost#0:0/h264_nvenc
    // @ ...] Error submitting a packet to the muxer"): the encoder ran.
    failed && hardware && !blames_destination(line)
}

/// Whether the line blames the destination (a server, a folder) rather than
/// the encoder, for an early end nothing else explains.
pub fn blames_destination(line: &str) -> bool {
    let l = line.to_lowercase();
    [
        "connection",
        "refused",
        "timed out",
        "rtmp",
        "tcp",
        "no such file",
        "permission denied",
        "server returned",
        "write header",
        "i/o error",
        "invalid argument",
        // A packet the muxer could not write went nowhere: the encoder had
        // made it. A receiver that goes away says only this, with a socket
        // error number such as -10054 (connection reset) on Windows.
        "submitting a packet to the muxer",
    ]
    .iter()
    .any(|w| l.contains(w))
}

/// The hardware encoder that works here, for the test that wants to see it work.
#[cfg(test)]
fn real_encoder() -> Option<String> {
    let resting = resting();
    detected(|d| d.best(&resting).map(str::to_string))
}

/// For a command that wants the encoder arguments appended: used by tests.
#[cfg(test)]
pub fn applied(cmd: &mut std::process::Command, codec: &str, usage: Use, kbps: u32) {
    cmd.args(video_args(codec, usage, kbps).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn works(names: &[&str]) -> Detected {
        Detected::new(names.iter().map(|n| (n.to_string(), Test::Works)).collect(), names.len())
    }

    fn has(args: &[String], pair: [&str; 2]) -> bool {
        args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1])
    }

    #[test]
    fn automatic_takes_the_first_working_hardware_encoder_in_order() {
        let d = Detected::new(
            vec![
                ("h264_nvenc".into(), Test::Failed("no capable devices".into())),
                ("h264_amf".into(), Test::Works),
                ("h264_qsv".into(), Test::Works),
            ],
            3,
        );
        assert_eq!(d.best(&[]), Some("h264_amf"));
        assert_eq!(choose(AUTO, d.best(&[])), "h264_amf");
        // Order is the order of preference, not that of the results.
        let late =
            Detected::new(vec![("h264_qsv".into(), Test::Works), ("h264_nvenc".into(), Test::Works)], 2);
        assert_eq!(late.best(&[]), Some("h264_nvenc"));
    }

    #[test]
    fn automatic_is_software_when_nothing_works() {
        let none = Detected::new(vec![("h264_nvenc".into(), Test::Failed(String::new()))], 1);
        assert_eq!(choose(AUTO, none.best(&[])), "libx264");
        assert_eq!(choose(AUTO, Detected::new(vec![], 0).best(&[])), "libx264");
    }

    #[test]
    fn an_encoder_that_failed_to_start_is_passed_over() {
        let d = works(&["h264_nvenc", "h264_qsv"]);
        assert_eq!(d.best(&["h264_nvenc".to_string()]), Some("h264_qsv"));
        assert_eq!(d.best(&["h264_nvenc".to_string(), "h264_qsv".to_string()]), None);
    }

    #[test]
    fn a_chosen_codec_is_never_replaced() {
        for codec in ["libx264", "libx265", "h264_nvenc", "hevc_nvenc", "h264_qsv", "prores_ks"] {
            assert_eq!(choose(codec, Some("h264_amf")), codec);
            assert_eq!(resolve(codec), codec, "no tries are needed to keep a choice");
        }
    }

    #[test]
    fn a_probe_that_found_nothing_is_tried_again_later_but_a_missing_card_is_not() {
        let mut d = Detected::new(vec![("h264_nvenc".into(), Test::Failed(String::new()))], 1);
        assert!(!d.stale());
        d.at = Instant::now() - REST - Duration::from_secs(1);
        assert!(d.stale());
        let mut none = Detected::new(vec![], 0);
        none.at = Instant::now() - REST * 3;
        assert!(!none.stale(), "no hardware encoder is listed: nothing to try again");
        let mut good = works(&["h264_nvenc"]);
        good.at = Instant::now() - REST * 3;
        assert!(!good.stale());
    }

    #[test]
    fn nvenc_streams_are_constant_bitrate_without_delay() {
        let a = video_args("h264_nvenc", Use::Stream, 6000).unwrap();
        for pair in [
            ["-rc", "cbr"],
            ["-preset", "p4"],
            ["-tune", "ll"],
            ["-bf", "0"],
            ["-b:v", "6000k"],
            ["-maxrate", "6000k"],
            ["-bufsize", "6000k"],
            ["-profile:v", "high"],
        ] {
            assert!(has(&a, pair), "{pair:?} in {a:?}");
        }
    }

    #[test]
    fn nvenc_recordings_are_variable_bitrate_around_the_average() {
        let a = video_args("h264_nvenc", Use::Recording, 8000).unwrap();
        for pair in [
            ["-rc", "vbr"],
            ["-tune", "hq"],
            ["-b:v", "8000k"],
            ["-maxrate", "12000k"],
            ["-bufsize", "16000k"],
            ["-bf", "2"],
        ] {
            assert!(has(&a, pair), "{pair:?} in {a:?}");
        }
    }

    #[test]
    fn amf_and_quick_sync_get_their_own_names_for_the_same_things() {
        let a = video_args("h264_amf", Use::Stream, 6000).unwrap();
        for pair in
            [["-usage", "lowlatency"], ["-rc", "cbr"], ["-quality", "balanced"], ["-maxrate", "6000k"]]
        {
            assert!(has(&a, pair), "amf stream {pair:?} in {a:?}");
        }
        let a = video_args("h264_amf", Use::Recording, 8000).unwrap();
        for pair in [["-usage", "transcoding"], ["-rc", "vbr_peak"], ["-maxrate", "12000k"]] {
            assert!(has(&a, pair), "amf file {pair:?} in {a:?}");
        }
        assert!(!a.iter().any(|x| x == "-tune" || x == "-bf"), "nothing of NVENC's: {a:?}");
        let a = video_args("h264_qsv", Use::Stream, 6000).unwrap();
        for pair in [["-preset", "veryfast"], ["-b:v", "6000k"], ["-maxrate", "6000k"], ["-bf", "0"]] {
            assert!(has(&a, pair), "qsv stream {pair:?} in {a:?}");
        }
        let a = video_args("h264_qsv", Use::Recording, 8000).unwrap();
        assert!(has(&a, ["-preset", "medium"]) && has(&a, ["-maxrate", "12000k"]), "{a:?}");
        assert!(!a.iter().any(|x| x == "-rc"), "Quick Sync has no -rc: {a:?}");
    }

    #[test]
    fn other_encoders_are_left_to_their_own_defaults() {
        for codec in ["libx264", "libx265", "hevc_nvenc", "av1_nvenc", "hevc_qsv", "prores_ks"] {
            assert!(video_args(codec, Use::Stream, 6000).is_none(), "{codec}");
        }
        assert!(is_hardware("hevc_nvenc") && !is_hardware("libx265"));
    }

    #[test]
    fn a_very_low_bitrate_is_not_taken_literally() {
        let a = video_args("h264_nvenc", Use::Stream, 0).unwrap();
        assert!(has(&a, ["-b:v", "100k"]), "{a:?}");
    }

    #[test]
    fn the_lines_that_say_a_hardware_encoder_cannot_start() {
        for line in [
            "[h264_nvenc @ 0000021] OpenEncodeSessionEx failed: out of memory (10): (no details)",
            "[h264_nvenc @ 0000021] No capable devices found",
            "[vost#0:0/h264_nvenc @ 0000] [enc:h264_nvenc @ 0000] Error while opening encoder - maybe incorrect parameters",
            "[AMF @ 0000] DLL amfrt64.dll failed to open",
            "[h264_qsv @ 0000] Error creating a MFX session: -9.",
        ] {
            assert!(is_encoder_fault(line), "{line}");
        }
        for line in [
            "Stream #0:0 -> #0:0 (rawvideo (native) -> h264 (h264_nvenc))",
            "[h264_nvenc @ 0000] Loaded Nvenc version 13.0",
            "rtmp://live.example/app: Connection refused",
            "[vost#0:0/h264_nvenc @ 0000] Error submitting a packet to the muxer: Error number -10054 occurred",
        ] {
            assert!(!is_encoder_fault(line), "{line}");
        }
        assert!(blames_destination("rtmp://live.example/app: Connection refused"));
        assert!(!blames_destination("[h264_nvenc @ 0] No capable devices found"));
        // A stream whose receiver went away, as ffmpeg 8 says it on Windows.
        assert!(blames_destination(
            "[vost#0:0/h264_nvenc @ 0000] Error submitting a packet to the muxer: Error number -10054 occurred"
        ));
    }

    #[test]
    fn labels_are_short() {
        assert_eq!(short_name("h264_nvenc"), "NVENC");
        assert_eq!(short_name("libx264"), "x264 (CPU)");
    }

    /// Needs a card: skipped without one. Encodes a short clip with the encoder
    /// found here, using the arguments of both kinds of output, and asks ffprobe
    /// what came out.
    #[test]
    fn the_detected_hardware_encoder_really_encodes() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let Some(codec) = real_encoder() else {
            eprintln!("skipped: no hardware encoder works here");
            return;
        };
        let dir = std::env::temp_dir().join(format!("livecraft-hwenc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (usage, ext) in [(Use::Recording, "mp4"), (Use::Stream, "mkv")] {
            let out = dir.join(format!("clip.{ext}"));
            let mut cmd = crate::sources::ffmpeg();
            cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30:d=2"])
                .args(["-c:v", &codec, "-pix_fmt", "nv12", "-g", "60"]);
            applied(&mut cmd, &codec, usage, 4000);
            let done = cmd.arg(&out).output().expect("ffmpeg starts");
            assert!(done.status.success(), "{codec} {usage:?}: {}", String::from_utf8_lossy(&done.stderr));
            let mut probe = Command::new(crate::ffmpeg::program("ffprobe"));
            probe
                .args(["-v", "error", "-select_streams", "v:0", "-count_frames"])
                .args(["-show_entries", "stream=codec_name,profile,width,height,nb_read_frames"])
                .args(["-of", "csv=p=0"])
                .arg(&out);
            let said = String::from_utf8_lossy(&probe.output().unwrap().stdout).trim().to_string();
            assert_eq!(said, "h264,High,1280,720,60", "{codec} {usage:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

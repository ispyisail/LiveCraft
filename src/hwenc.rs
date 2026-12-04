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
    hardware(codec, usage, Rate::Kbps(kbps))
}

/// The arguments of a recording that asks for a picture quality (0 to 100,
/// see `quality_scale`) instead of a bitrate, for the card's encoders that
/// have a constant quality control. None for the others, which keep their
/// bitrate.
pub fn quality_args(codec: &str, quality: u32) -> Option<Vec<String>> {
    hardware(codec, Use::Recording, Rate::Quality(quality.min(100)))
}

/// How an encoder is held to a size: an average bitrate, or a quality.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rate {
    Kbps(u32),
    Quality(u32),
}

/// Whether a recording at this codec can be set by quality. "Automatic" always
/// can: it picks one of the encoders that can.
pub fn has_quality(codec: &str) -> bool {
    codec == AUTO || software_crf(codec, 0).is_some() || quality_args(codec, 0).is_some()
}

/// The constant rate factor of x264 and x265 for a recording at `quality`.
/// None for other software encoders, which keep their bitrate.
pub fn software_crf(codec: &str, quality: u32) -> Option<u32> {
    match codec {
        "libx264" => Some(quality_scale(quality, 40)),
        "libx265" => Some(quality_scale(quality, 42)),
        _ => None,
    }
}

/// The quality slider on an encoder's own scale: `worst` at 0, and 28 finer
/// at 100, so that 70 is 20 below `worst`. That is CRF 20 for x264 (`worst`
/// 40), and a CQ or QP of 25 for the card encoders (`worst` 45). Measured on
/// a 1080p50 test clip, CRF 20 and CQ 25 both score a higher PSNR than 8 Mb/s
/// at a similar or larger size, and CQ 21 was three times the size of 8 Mb/s,
/// hence the coarser card scale.
fn quality_scale(quality: u32, worst: u32) -> u32 {
    worst - (quality.min(100) * 28 + 50) / 100
}

/// The card's encoder arguments for `rate`. A bitrate is the average asked
/// for: a stream holds it constant, a file lets the encoder spend more on hard
/// moments. A quality sets no bitrate caps, and uses the encoder's own
/// constant quality control instead.
fn hardware(codec: &str, usage: Use, rate: Rate) -> Option<Vec<String>> {
    let quality = match rate {
        Rate::Quality(q) => Some(q),
        Rate::Kbps(_) => None,
    };
    let caps: Vec<String> = match rate {
        Rate::Kbps(kbps) => {
            let k = kbps.max(100);
            let (peak, buffer) = match usage {
                Use::Stream => (k, k),
                Use::Recording => (k + k / 2, k * 2),
            };
            ["-b:v", &format!("{k}k"), "-maxrate", &format!("{peak}k"), "-bufsize", &format!("{buffer}k")]
                .map(String::from)
                .into()
        }
        Rate::Quality(_) => Vec::new(),
    };
    let build = |extra: &[&str], control: Vec<String>| -> Vec<String> {
        let mut v: Vec<String> = ["-profile:v", "high"].map(String::from).into();
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(control);
        v
    };
    // NVENC's constant quality is a CQ, AMF's and Quick Sync's a QP or
    // global quality, all on the same 0 to 51 scale as CRF.
    let card = |worst: u32| quality.map(|q| quality_scale(q, worst).to_string());
    Some(match (codec, usage) {
        // p4 is the middle of NVENC's presets: its picture is as good as
        // veryfast x264 at the same bitrate for about a fifth of a core.
        ("h264_nvenc", Use::Stream) => {
            build(&["-preset", "p4", "-tune", "ll", "-rc", "cbr", "-bf", "0", "-spatial-aq", "1"], caps)
        }
        ("h264_nvenc", Use::Recording) => {
            let extra = ["-preset", "p4", "-tune", "hq", "-rc", "vbr", "-bf", "2", "-spatial-aq", "1"];
            match card(45) {
                Some(cq) => build(&extra, vec!["-cq".into(), cq, "-b:v".into(), "0".into()]),
                None => build(&extra, caps),
            }
        }
        ("h264_amf", Use::Stream) => {
            build(&["-usage", "lowlatency", "-quality", "balanced", "-rc", "cbr"], caps)
        }
        ("h264_amf", Use::Recording) => match card(45) {
            Some(qp) => build(
                &["-usage", "transcoding", "-quality", "balanced", "-rc", "cqp"],
                vec!["-qp_i".into(), qp.clone(), "-qp_p".into(), qp],
            ),
            None => build(&["-usage", "transcoding", "-quality", "balanced", "-rc", "vbr_peak"], caps),
        },
        // Quick Sync keeps a constant rate when maximum and average agree.
        ("h264_qsv", Use::Stream) => build(&["-preset", "veryfast", "-bf", "0"], caps),
        ("h264_qsv", Use::Recording) => match card(45) {
            Some(q) => build(&["-preset", "medium", "-bf", "2"], vec!["-global_quality".into(), q]),
            None => build(&["-preset", "medium", "-bf", "2"], caps),
        },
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

/// What is known, and whether tries are running to know more.
struct State {
    found: Option<Detected>,
    probing: bool,
}

/// The answer of the tries. Nobody holds this while they run: it is only taken
/// to look or to set the answer, so an output that starts meanwhile is not
/// kept waiting by it.
struct Cache(Mutex<State>);

impl Cache {
    const fn new() -> Self {
        Self(Mutex::new(State { found: None, probing: false }))
    }

    /// Gives `f` what is known: nothing before the first tries are done, and
    /// the last answer while a stale one is tried again. Starts the tries on
    /// another thread when nobody has, and never waits for them.
    fn get<R>(&'static self, tries: fn() -> Detected, f: impl FnOnce(Option<&Detected>) -> R) -> R {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !state.probing && state.found.as_ref().is_none_or(Detected::stale) {
            state.probing = true;
            thread::spawn(move || {
                // A panic must not leave `probing` set: nobody would try again.
                let done = std::panic::catch_unwind(tries).ok();
                let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
                state.probing = false;
                if done.is_some() {
                    state.found = done;
                }
            });
        }
        f(state.found.as_ref())
    }

    /// Whether tries are running, for tests.
    #[cfg(test)]
    fn probing(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).probing
    }
}

static FOUND: Cache = Cache::new();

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

/// What is known of the encoders here, starting the tries if nobody has. It
/// returns at once, with `None` while the first tries run.
fn detected<R>(f: impl FnOnce(Option<&Detected>) -> R) -> R {
    FOUND.get(probe, f)
}

/// Tries the encoders in the background, so that the first output does not
/// wait for them. Call it once ffmpeg is known to be there.
pub fn start_probe() {
    detected(|_| ());
}

/// The encoder to start for `codec`: itself, or for `AUTO` the best working
/// hardware encoder, else libx264. It never waits: an output that starts
/// while the tries still run gets libx264, as the next one will not.
pub fn resolve(codec: &str) -> String {
    if codec != AUTO {
        return codec.to_string();
    }
    let resting = resting();
    detected(|d| choose(codec, d.and_then(|d| d.best(&resting))))
}

/// What `resolve(AUTO)` would give, if the tries are done: for showing, so it
/// never starts them.
pub fn resolved_if_known() -> Option<String> {
    let state = FOUND.0.lock().unwrap_or_else(|e| e.into_inner());
    let d = state.found.as_ref()?;
    Some(choose(AUTO, d.best(&resting())))
}

/// The encoder `codec` runs as, as far as known without waiting: itself, or
/// for `AUTO` what the finished tries gave, else `AUTO` still.
pub fn resolved_if_known_for(codec: &str) -> String {
    if codec != AUTO {
        return codec.to_string();
    }
    resolved_if_known().unwrap_or_else(|| AUTO.to_string())
}

/// What the person calls an encoder, short.
pub fn short_name(codec: &str) -> &'static str {
    match codec {
        "h264_nvenc" | "hevc_nvenc" | "av1_nvenc" => "NVENC",
        "h264_amf" | "hevc_amf" => "AMF",
        "h264_qsv" | "hevc_qsv" => "Quick Sync",
        // Shown inside parentheses ("Automatic (x264, CPU)"): none of its own.
        _ => "x264, CPU",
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

/// Whether the line is printed under a hardware encoder's own tag, as in
/// "[h264_nvenc @ ...]" or "[vost#0:0/h264_nvenc @ ...]".
fn under_encoder_tag(l: &str) -> bool {
    let Some(tag) = l.strip_prefix('[').and_then(|rest| rest.split_once(']')).map(|(tag, _)| tag) else {
        return false;
    };
    ["nvenc", "amf", "qsv"].iter().any(|w| tag.contains(w))
}

/// Whether the line blames the destination (a server, a folder, a full disk)
/// rather than the encoder, for an early end nothing else explains.
pub fn blames_destination(line: &str) -> bool {
    let l = line.to_lowercase();
    let words = [
        "connection",
        "refused",
        "timed out",
        "rtmp",
        "tcp",
        // The file cannot be made or written, whatever the encoder does.
        "no such file",
        "permission denied",
        "access is denied",
        "no space left",
        "not enough space",
        "disk quota exceeded",
        "read-only file system",
        "file name too long",
        "is a directory",
        "server returned",
        "write header",
        "i/o error",
        // A packet the muxer could not write went nowhere: the encoder had
        // made it. A receiver that goes away says only this, with a socket
        // error number such as -10054 (connection reset) on Windows.
        "submitting a packet to the muxer",
    ];
    if words.iter().any(|w| l.contains(w)) {
        return true;
    }
    // On its own "Invalid argument" is a bad address or path. Under the
    // encoder's tag ("Error while opening encoder ... Invalid argument") it is
    // an option the card refuses, which is the encoder's.
    l.contains("invalid argument") && !under_encoder_tag(&l)
}

/// The hardware encoder that works here, for the test that wants to see it
/// work: waits for the tries, which `detected` does not.
#[cfg(test)]
fn real_encoder() -> Option<String> {
    let until = Instant::now() + Duration::from_secs(120);
    loop {
        let resting = resting();
        let known = detected(|d| d.map(|d| d.best(&resting).map(str::to_string)));
        if let Some(best) = known {
            return best;
        }
        assert!(Instant::now() < until, "the tries for a hardware encoder did not end");
        thread::sleep(Duration::from_millis(100));
    }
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

    fn has_not(args: &[String], flag: &str) -> bool {
        !args.iter().any(|x| x == flag)
    }

    #[test]
    fn a_quality_recording_sets_each_card_encoder_by_its_own_control_and_no_bitrate_caps() {
        let nvenc = quality_args("h264_nvenc", 70).unwrap();
        for pair in [["-rc", "vbr"], ["-cq", "25"], ["-b:v", "0"], ["-tune", "hq"], ["-bf", "2"]] {
            assert!(has(&nvenc, pair), "nvenc {pair:?} in {nvenc:?}");
        }
        let amf = quality_args("h264_amf", 70).unwrap();
        for pair in [["-rc", "cqp"], ["-qp_i", "25"], ["-qp_p", "25"], ["-usage", "transcoding"]] {
            assert!(has(&amf, pair), "amf {pair:?} in {amf:?}");
        }
        let qsv = quality_args("h264_qsv", 70).unwrap();
        for pair in [["-global_quality", "25"], ["-preset", "medium"]] {
            assert!(has(&qsv, pair), "qsv {pair:?} in {qsv:?}");
        }
        for (name, a) in [("nvenc", &nvenc), ("amf", &amf), ("qsv", &qsv)] {
            for flag in ["-maxrate", "-bufsize"] {
                assert!(has_not(a, flag), "{name} has no {flag} in quality mode: {a:?}");
            }
        }
        assert!(has_not(&amf, "-b:v") && has_not(&qsv, "-b:v") && has_not(&qsv, "-rc"), "{amf:?} {qsv:?}");
        assert!(has_not(&nvenc, "-maxrate") && has(&nvenc, ["-b:v", "0"]));
    }

    #[test]
    fn a_quality_is_mapped_to_the_encoders_own_scale_with_70_at_about_crf_20() {
        assert_eq!(software_crf("libx264", 70), Some(20));
        assert_eq!(software_crf("libx265", 70), Some(22));
        assert_eq!(
            quality_args("h264_nvenc", 70).map(|a| a[a.iter().position(|x| x == "-cq").unwrap() + 1].clone()),
            Some("25".into())
        );
        assert_eq!(software_crf("libx264", 100), Some(12));
        assert_eq!(software_crf("libx264", 0), Some(40), "the worst end is the coarsest");
        // Lower quality is coarser (a higher CRF): the scale only gets finer as the slider goes up.
        let mut last = u32::MAX;
        for q in 0..=100 {
            let crf = software_crf("libx264", q).unwrap();
            assert!(crf <= last, "quality {q} gives CRF {crf}, above {last}");
            last = crf;
        }
        assert_eq!(software_crf("libx264", 250), software_crf("libx264", 100), "clamped to 0 to 100");
        assert_eq!(quality_args("h264_nvenc", 250), quality_args("h264_nvenc", 100));
    }

    #[test]
    fn encoders_without_a_quality_keep_their_bitrate_and_say_so() {
        assert!(quality_args("hevc_nvenc", 70).is_none());
        assert!(software_crf("libsvtav1", 70).is_none());
        assert!(has_quality("libx264") && has_quality("h264_qsv") && has_quality(AUTO));
        assert!(!has_quality("libsvtav1") && !has_quality("hevc_amf"));
        // A stream never asks for a quality, and its arguments are unchanged.
        let a = video_args("h264_nvenc", Use::Stream, 6000).unwrap();
        assert!(has(&a, ["-b:v", "6000k"]) && has(&a, ["-rc", "cbr"]), "{a:?}");
    }

    /// Needs a card: skipped without one. A recording at a quality really
    /// encodes with the card's encoder, as ffprobe reads it back.
    #[test]
    fn a_quality_recording_really_encodes_with_the_card() {
        if crate::ffmpeg::located().is_none() {
            eprintln!("skipped: no ffmpeg");
            return;
        }
        let Some(codec) = real_encoder() else {
            eprintln!("skipped: no hardware encoder works here");
            return;
        };
        let Some(args) = quality_args(&codec, 70) else {
            eprintln!("skipped: {codec} has no quality setting");
            return;
        };
        let dir = std::env::temp_dir().join(format!("livecraft-hwquality-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("clip.mp4");
        let mut cmd = crate::sources::ffmpeg();
        cmd.args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=1280x720:r=30:d=2"])
            .args(["-c:v", &codec, "-pix_fmt", "nv12", "-g", "60"])
            .args(args)
            .arg(&out);
        let done = cmd.output().expect("ffmpeg starts");
        assert!(done.status.success(), "{codec}: {}", String::from_utf8_lossy(&done.stderr));
        let mut probe = Command::new(crate::ffmpeg::program("ffprobe"));
        probe
            .args(["-v", "error", "-select_streams", "v:0", "-count_frames"])
            .args(["-show_entries", "stream=codec_name,width,height,nb_read_frames", "-of", "csv=p=0"])
            .arg(&out);
        let said = String::from_utf8_lossy(&probe.output().unwrap().stdout).trim().to_string();
        assert_eq!(said, "h264,1280,720,60", "{codec}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_encoder_that_refuses_an_option_is_the_encoders_fault_not_the_destinations() {
        // A recording-only option the card refuses: the probe, which encodes
        // with stream arguments only, never meets it.
        for line in [
            "[vost#0:0/h264_nvenc @ 0000021] [enc:h264_nvenc @ 0000022] Error while opening encoder: Invalid argument",
            "[h264_nvenc @ 0000021] Error while opening encoder - maybe incorrect parameters. Invalid argument",
            "[h264_amf @ 0000] Failed to open the encoder: Invalid argument",
        ] {
            assert!(is_encoder_fault(line), "{line}");
            assert!(!blames_destination(line), "{line}");
        }
        // Without the encoder's tag it is an address or a path that is wrong.
        for line in ["rtmp://live.example/app: Invalid argument", "out.mp4: Invalid argument"] {
            assert!(blames_destination(line), "{line}");
            assert!(!is_encoder_fault(line), "{line}");
        }
        // A muxer error under the encoder's tag is still the destination's.
        let muxer = "[vost#0:0/h264_nvenc @ 0000] Error submitting a packet to the muxer: Invalid argument";
        assert!(blames_destination(muxer) && !is_encoder_fault(muxer));
    }

    #[test]
    fn a_file_that_cannot_be_written_is_the_destinations_fault() {
        for line in [
            "[out#0/mp4 @ 0000] Error writing trailer: No space left on device",
            "av_interleaved_write_frame(): No space left on device",
            "[vost#0:0/h264_nvenc @ 0000] Error submitting a packet to the muxer: No space left on device",
            "D:/rec/a.mp4: Permission denied",
            "[out#0/mp4 @ 0000] Error opening output D:/rec/a.mp4: Access is denied.",
            "/mnt/rec/a.mp4: Read-only file system",
            "/home/a/rec.mp4: Disk quota exceeded",
        ] {
            assert!(blames_destination(line), "{line}");
            assert!(!is_encoder_fault(line), "{line}");
        }
    }

    #[test]
    fn the_label_of_the_default_has_no_doubled_parentheses() {
        for codec in ["libx264", "h264_nvenc", "h264_amf", "h264_qsv", "prores_ks"] {
            assert!(!short_name(codec).contains('('), "{codec}");
        }
        assert_eq!(short_name("libx264"), "x264, CPU");
    }

    fn slow_tries() -> Detected {
        thread::sleep(Duration::from_millis(600));
        works(&["h264_nvenc"])
    }

    #[test]
    fn asking_what_is_known_does_not_wait_for_the_tries() {
        static CACHE: Cache = Cache::new();
        let began = Instant::now();
        let first = CACHE.get(slow_tries, |d| d.map(|d| d.best(&[]).map(str::to_string)));
        let again = CACHE.get(slow_tries, |d| d.is_some());
        assert!(began.elapsed() < Duration::from_millis(300), "{:?}", began.elapsed());
        assert_eq!((first, again), (None, false), "nothing is known while they run");
        assert!(CACHE.probing());
        // Once they are done, the answer is there and no tries start again.
        let until = Instant::now() + Duration::from_secs(10);
        while CACHE.probing() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(20));
        }
        let known = CACHE.get(slow_tries, |d| d.and_then(|d| d.best(&[]).map(str::to_string)));
        assert_eq!(known.as_deref(), Some("h264_nvenc"));
        assert!(!CACHE.probing());
    }

    #[test]
    fn tries_that_panic_are_not_blocking_later_ones() {
        static CACHE: Cache = Cache::new();
        CACHE.get(|| panic!("no ffmpeg"), |_| ());
        let until = Instant::now() + Duration::from_secs(10);
        while CACHE.probing() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(20));
        }
        assert!(CACHE.get(slow_tries, |d| d.is_none()), "nothing was learnt, and it can be asked again");
        assert!(CACHE.probing());
    }

    #[test]
    fn labels_are_short() {
        assert_eq!(short_name("h264_nvenc"), "NVENC");
        assert_eq!(short_name("libx264"), "x264, CPU");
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

//! The video mode a capture device is opened in.
//!
//! A DirectShow capture card opens in whatever mode its filter prefers when
//! ffmpeg names none, which for a DeckLink is 720x486 at 29.97: black from a
//! 1080i50 source. The device lists what it can do (`-list_options`), so the
//! mode is read from that list, matched to the show's size and rate, and
//! passed to ffmpeg. When the list is unusable, or the open fails, the
//! caller falls back to what it did before: no options at all.

use crate::sources::ffmpeg;
use std::collections::HashMap;
use std::io::Read;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How the device hands its pictures over: raw pixels, or a compressed codec.
#[derive(Clone, Debug, PartialEq)]
pub enum Format {
    Pixel(String),
    Codec(String),
}

/// One line of the device's list. Sizes and rates are the two ends of a
/// range; a fixed mode has equal ends.
#[derive(Clone, Debug, PartialEq)]
pub struct Mode {
    pub min: (u32, u32),
    pub max: (u32, u32),
    pub fps_min: f64,
    pub fps_max: f64,
    pub format: Format,
}

impl Mode {
    fn ranged(&self) -> bool {
        self.min != self.max
    }

    fn has_size(&self, size: (u32, u32)) -> bool {
        size == self.min
            || size == self.max
            || (self.ranged()
                && size.0 >= self.min.0
                && size.0 <= self.max.0
                && size.1 >= self.min.1
                && size.1 <= self.max.1)
    }

    /// The rate to ask for to get `target`, when the mode can do it.
    fn rate_near(&self, target: f64) -> Option<f64> {
        if same_rate(self.fps_min, self.fps_max) {
            same_rate(self.fps_max, target).then_some(self.fps_max)
        } else {
            (target >= self.fps_min * 0.99 && target <= self.fps_max * 1.01).then_some(target)
        }
    }
}

/// 29.97 and 30 are the same rate for this purpose.
fn same_rate(a: f64, b: f64) -> bool {
    (a - b).abs() <= a.max(b) * 0.01
}

/// Reads the `pixel_format=… min s=WxH fps=F max s=WxH fps=F` lines
/// `ffmpeg -f dshow -list_options true` prints. Anything else is skipped.
pub fn parse_options(log: &str) -> Vec<Mode> {
    let mut modes = Vec::new();
    for line in log.lines() {
        let mut format = None;
        let (mut min, mut max) = (None, None);
        let (mut fps_min, mut fps_max) = (None, None);
        let mut at_max = false;
        for word in line.split_whitespace() {
            if let Some(v) = word.strip_prefix("pixel_format=") {
                format = Some(Format::Pixel(v.to_string()));
            } else if let Some(v) = word.strip_prefix("vcodec=") {
                format = Some(Format::Codec(v.to_string()));
            } else if word == "min" {
                at_max = false;
            } else if word == "max" {
                at_max = true;
            } else if let Some(v) = word.strip_prefix("s=") {
                match (parse_size(v), at_max) {
                    (Some(s), false) => min = Some(s),
                    (Some(s), true) => max = Some(s),
                    _ => {}
                }
            } else if let Some(v) = word.strip_prefix("fps=") {
                match (v.parse::<f64>().ok().filter(|f| *f > 0.0 && !f.is_nan()), at_max) {
                    (Some(f), false) => fps_min = Some(f),
                    (Some(f), true) => fps_max = Some(f),
                    _ => {}
                }
            }
        }
        if let (Some(format), Some(min), Some(max), Some(fps_min), Some(fps_max)) =
            (format, min, max, fps_min, fps_max)
        {
            // A device that cannot say its slowest rate prints `inf`: a range
            // from as slow as you like up to its top rate. No top: no mode.
            let (fps_min, fps_max) = match (fps_min.is_finite(), fps_max.is_finite()) {
                (true, true) => (fps_min.min(fps_max), fps_max.max(fps_min)),
                (false, true) => (1.0_f64.min(fps_max), fps_max),
                (true, false) => (fps_min, fps_min),
                (false, false) => continue,
            };
            // 60.0002 is 60.
            let round = |f: f64| (f * 1000.0).round() / 1000.0;
            let mode = Mode { min, max, fps_min: round(fps_min), fps_max: round(fps_max), format };
            if !modes.contains(&mode) {
                modes.push(mode);
            }
        }
    }
    modes
}

fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let (w, h) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

/// What to open a device at.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub size: (u32, u32),
    pub fps: f64,
    pub format: Option<Format>,
}

impl Choice {
    /// The text the setting and the picker use: `1920x1080@25`.
    #[cfg(test)]
    fn label(&self) -> String {
        label(self.size, self.fps)
    }

    /// The ffmpeg input options, to go before `-i`.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![
            "-video_size".to_string(),
            format!("{}x{}", self.size.0, self.size.1),
            "-framerate".to_string(),
            rate_arg(self.fps),
        ];
        match &self.format {
            Some(Format::Pixel(p)) => args.extend(["-pixel_format".to_string(), p.clone()]),
            Some(Format::Codec(c)) => args.extend(["-vcodec".to_string(), c.clone()]),
            None => {}
        }
        args
    }
}

fn label(size: (u32, u32), fps: f64) -> String {
    format!("{}x{}@{}", size.0, size.1, rate_text(fps))
}

/// 25, 29.97, 23.976: no trailing zeros.
fn rate_text(fps: f64) -> String {
    let text = format!("{fps:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// The rate as ffmpeg should read it. The 1001 family goes as a fraction,
/// because a device compares the exact frame interval.
fn rate_arg(fps: f64) -> String {
    if (fps - fps.round()).abs() > 0.0005 {
        let whole = (fps * 1.001).round();
        if (whole * 1000.0 / 1001.0 - fps).abs() < 0.01 {
            return format!("{}/1001", whole as u32 * 1000);
        }
    }
    rate_text(fps)
}

/// `1920x1080@25` as a size and rate.
pub fn parse_setting(text: &str) -> Option<((u32, u32), f64)> {
    let (size, fps) = text.trim().split_once('@')?;
    let fps = fps.parse::<f64>().ok().filter(|f| *f > 0.0 && *f <= 480.0)?;
    Some((parse_size(size)?, fps))
}

/// The show a device is matched to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Want {
    pub w: u32,
    pub h: u32,
    pub fps: f64,
}

fn format_rank(f: &Format) -> u8 {
    match f {
        Format::Pixel(_) => 0,
        Format::Codec(c) if c == "mjpeg" => 1,
        Format::Codec(_) => 2,
    }
}

/// How well a rate suits the show's: the same, double, half, or any other.
fn rate_rank(rate: f64, fps: f64) -> u8 {
    if same_rate(rate, fps) {
        0
    } else if same_rate(rate, fps * 2.0) {
        1
    } else if same_rate(rate, fps / 2.0) {
        2
    } else {
        3
    }
}

/// The mode to open the device in. `setting` is the user's own pick
/// (`1920x1080@25`), empty for automatic. None when the list holds nothing.
pub fn choose(modes: &[Mode], want: Want, setting: &str) -> Option<Choice> {
    if let Some((size, fps)) = parse_setting(setting) {
        // The user's pick is honoured even when the device does not list it.
        let format = modes
            .iter()
            .filter(|m| m.has_size(size) && m.rate_near(fps).is_some())
            .min_by_key(|m| format_rank(&m.format))
            .map(|m| m.format.clone());
        return Some(Choice { size, fps, format });
    }
    let target = (want.w, want.h);
    let mut sizes: Vec<(u32, u32)> = modes.iter().flat_map(|m| [m.min, m.max]).collect();
    if modes.iter().any(|m| m.has_size(target)) {
        sizes.push(target);
    }
    let area = |s: &(u32, u32)| u64::from(s.0) * u64::from(s.1);
    let size = if sizes.contains(&target) {
        target
    } else {
        let below = sizes.iter().filter(|s| s.0 <= want.w && s.1 <= want.h).max_by_key(|s| area(s));
        *below.or_else(|| sizes.iter().min_by_key(|s| area(s)))?
    };
    let mut best: Option<((u8, u8, u64), Choice)> = None;
    for m in modes.iter().filter(|m| m.has_size(size)) {
        let mut rates: Vec<f64> =
            [want.fps, want.fps * 2.0, want.fps / 2.0].into_iter().filter_map(|t| m.rate_near(t)).collect();
        // Otherwise the end of the mode's range nearest the show's rate.
        let nearest = |a: &f64, b: &f64| (a / want.fps).ln().abs().total_cmp(&(b / want.fps).ln().abs());
        let ends = [m.fps_min, m.fps_max];
        rates.extend(ends.iter().copied().min_by(nearest));
        for rate in rates {
            // Closer rates first, then raw pictures, then the first listed.
            let distance = ((rate / want.fps).ln().abs() * 1e6) as u64;
            let key = (rate_rank(rate, want.fps), format_rank(&m.format), distance);
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, Choice { size, fps: rate, format: Some(m.format.clone()) }));
            }
        }
    }
    best.map(|(_, c)| c)
}

/// The modes the picker offers, largest first: `1920x1080@25`.
pub fn labels(modes: &[Mode]) -> Vec<String> {
    let mut found: Vec<((u32, u32), f64)> = Vec::new();
    for m in modes {
        for size in [m.max, m.min] {
            for fps in [m.fps_max, m.fps_min] {
                if !found.iter().any(|(s, f)| *s == size && (f - fps).abs() < 0.001) {
                    found.push((size, fps));
                }
            }
        }
    }
    found.sort_by(|a, b| {
        let area = |s: (u32, u32)| u64::from(s.0) * u64::from(s.1);
        area(b.0).cmp(&area(a.0)).then(b.1.total_cmp(&a.1))
    });
    found.into_iter().map(|(s, f)| label(s, f)).collect()
}

/// What to pass before `-i`, and what to tell the user about it.
#[derive(Debug, PartialEq)]
pub struct Plan {
    /// Empty: open with no options, as before.
    pub options: Vec<String>,
    /// Set when the mode differs from the show's size or rate.
    pub note: Option<String>,
}

/// The mode for a device, from its list when it gave one, else the show's
/// own size and rate, which a device that cannot do it simply refuses.
pub fn plan(modes: &[Mode], want: Want, setting: &str) -> Plan {
    let choice = choose(modes, want, setting).unwrap_or(Choice {
        size: (want.w, want.h),
        fps: want.fps,
        format: None,
    });
    let differs = choice.size != (want.w, want.h) || !same_rate(choice.fps, want.fps);
    let note = differs.then(|| t!("sources.camera_mode_opened", mode = note_text(&choice)));
    Plan { options: choice.args(), note }
}

/// A mode in words, for the note: `1280x720 25 fps`.
fn note_text(choice: &Choice) -> String {
    t!("sources.camera_mode_size", w = choice.size.0, h = choice.size.1, fps = rate_text(choice.fps))
        .to_string()
}

/// `plain` is the arguments with no options; they go in before its `-i`.
pub fn with_options(plain: &[String], options: &[String]) -> Vec<String> {
    let at = plain.iter().rposition(|a| a == "-i").unwrap_or(plain.len());
    let mut args = plain[..at].to_vec();
    args.extend_from_slice(options);
    args.extend_from_slice(&plain[at..]);
    args
}

/// Whether the open has options to drop when it fails.
#[derive(Debug, PartialEq)]
pub struct Fallback {
    has_options: bool,
    plain: bool,
}

impl Fallback {
    pub fn new(has_options: bool) -> Self {
        Self { has_options, plain: false }
    }

    /// Open with no options now.
    pub fn plain(&self) -> bool {
        self.plain
    }

    /// After a session ended: true when another is to start at once, with no
    /// options, because the one with options ended before any picture.
    pub fn after(&mut self, got_picture: bool) -> bool {
        if got_picture {
            false
        } else if self.has_options && !self.plain {
            self.plain = true;
            true
        } else {
            // Both failed: the device may be gone. Start over from the mode.
            self.plain = false;
            false
        }
    }
}

enum Listing {
    Reading,
    /// ffmpeg did not answer at all, and when: asked again after a pause.
    Failed(Instant),
    Done(Vec<Mode>),
}

static CACHE: LazyLock<Mutex<HashMap<String, Listing>>> = LazyLock::new(Mutex::default);

/// How long the picker waits before asking again after a list that never came.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// What is known of a device's modes.
#[derive(Debug, PartialEq)]
pub enum Known {
    /// Nobody asked yet.
    Unasked,
    /// ffmpeg is being asked now.
    Reading,
    /// ffmpeg did not answer; it is asked again later.
    Failed,
    Ready(Vec<Mode>),
}

/// What is known of the device's modes, without asking.
pub fn cached(device: &str) -> Known {
    match CACHE.lock().unwrap().get(device) {
        None => Known::Unasked,
        Some(Listing::Reading) => Known::Reading,
        Some(Listing::Failed(_)) => Known::Failed,
        Some(Listing::Done(modes)) => Known::Ready(modes.clone()),
    }
}

/// Reads the device's list once, in the background, for the settings picker.
/// The picker calls it on every frame while the list is missing, so it takes
/// the cache entry first and starts a read only for whoever got it. Windows
/// only: DirectShow is the one that lists modes.
pub fn read_in_background(device: &str) {
    if cfg!(windows) {
        read_in_background_with(device, |device| {
            read(&device);
        });
    }
}

fn read_in_background_with(device: &str, read: impl FnOnce(String) + Send + 'static) {
    if device.is_empty() {
        return;
    }
    {
        let mut cache = CACHE.lock().unwrap();
        let retry = matches!(cache.get(device), Some(Listing::Failed(at)) if at.elapsed() >= RETRY_AFTER);
        if cache.contains_key(device) && !retry {
            return;
        }
        cache.insert(device.to_string(), Listing::Reading);
    }
    let device = device.to_string();
    std::thread::spawn(move || read(device));
}

/// The device's modes, read once and kept. Blocks while ffmpeg asks the
/// device, so it belongs on an input's own thread. Empty when it did not say.
pub fn modes(device: &str) -> Vec<Mode> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let started = Instant::now();
    loop {
        {
            let mut cache = CACHE.lock().unwrap();
            match cache.get(device) {
                Some(Listing::Done(modes)) => return modes.clone(),
                Some(Listing::Reading) => {}
                // An input starting asks again, whatever the picker was told.
                Some(Listing::Failed(_)) | None => {
                    cache.insert(device.to_string(), Listing::Reading);
                    break;
                }
            }
        }
        if started.elapsed() > Duration::from_secs(15) {
            return Vec::new();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    read(device)
}

/// Asks ffmpeg and keeps the answer. The caller has put `Reading` in the cache.
fn read(device: &str) -> Vec<Mode> {
    let log = list_options_log(device);
    let modes = log.as_deref().map(parse_options).unwrap_or_default();
    let entry = match log {
        Some(_) => Listing::Done(modes.clone()),
        // Not answered at all (ffmpeg missing, device stuck): ask again later.
        None => Listing::Failed(Instant::now()),
    };
    CACHE.lock().unwrap().insert(device.to_string(), entry);
    modes
}

/// Puts a list in the cache, as if the device had answered.
#[cfg(test)]
pub fn seed(device: &str, modes: Vec<Mode>) {
    CACHE.lock().unwrap().insert(device.to_string(), Listing::Done(modes));
}

/// What ffmpeg printed about the device's modes, None if it could not be run
/// or did not finish in time.
fn list_options_log(device: &str) -> Option<String> {
    let input = format!("video={device}");
    let mut child = ffmpeg()
        .args(["-f", "dshow", "-list_options", "true", "-i", &input])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut err = child.stderr.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = err.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return reader.join().ok(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                crate::platform::end_process_tree(&mut child);
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a DeckLink Mini Recorder 4K's filter says: many video modes, all
    /// raw, the first of them 720x486 at 29.97, which is what it opens in.
    const DECKLINK: &str = "\
[dshow @ 0000021a5b3e1c40] DirectShow video device options (from video devices)
[dshow @ 0000021a5b3e1c40]  Pin \"Capture\" (alternative pin name \"Capture\")
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=720x486 fps=29.97 max s=720x486 fps=29.97
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=720x576 fps=25 max s=720x576 fps=25
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1280x720 fps=50 max s=1280x720 fps=50
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1280x720 fps=59.94 max s=1280x720 fps=59.94
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=23.976 max s=1920x1080 fps=23.976
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=24 max s=1920x1080 fps=24
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=25 max s=1920x1080 fps=25
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=29.97 max s=1920x1080 fps=29.97
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=30 max s=1920x1080 fps=30
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=50 max s=1920x1080 fps=50
[dshow @ 0000021a5b3e1c40]   pixel_format=uyvy422  min s=1920x1080 fps=59.94 max s=1920x1080 fps=59.94 (tv, bt709, top first)
[dshow @ 0000021a5b3e1c40] Immediate exit requested
";

    /// An HDMI stick: raw YUY2 at the lower sizes, MJPEG for the high ones.
    const ELGATO: &str = "\
[dshow @ 000001f3a2c4d6c0] DirectShow video device options (from video devices)
[dshow @ 000001f3a2c4d6c0]  Pin \"Capture\" (alternative pin name \"0\")
[dshow @ 000001f3a2c4d6c0]   pixel_format=yuyv422  min s=640x480 fps=30 max s=640x480 fps=60
[dshow @ 000001f3a2c4d6c0]   pixel_format=yuyv422  min s=1280x720 fps=30 max s=1280x720 fps=60
[dshow @ 000001f3a2c4d6c0]   vcodec=mjpeg  min s=640x480 fps=30 max s=640x480 fps=60
[dshow @ 000001f3a2c4d6c0]   vcodec=mjpeg  min s=1280x720 fps=30 max s=1280x720 fps=60
[dshow @ 000001f3a2c4d6c0]   vcodec=mjpeg  min s=1920x1080 fps=30 max s=1920x1080 fps=60
[dshow @ 000001f3a2c4d6c0]   unknown compression type 0x30323449 min s=1920x1080 fps=30 max s=1920x1080 fps=60
";

    const EMPTY: &str = "\
[dshow @ 0000012b4d5e7a80] Could not enumerate video devices.
video=Nothing: Immediate exit requested
";

    fn want(w: u32, h: u32, fps: f64) -> Want {
        Want { w, h, fps }
    }

    fn pick(log: &str, w: u32, h: u32, fps: f64) -> String {
        choose(&parse_options(log), want(w, h, fps), "").map_or("none".into(), |c| {
            let f = match &c.format {
                Some(Format::Pixel(p)) => p.as_str(),
                Some(Format::Codec(c)) => c.as_str(),
                None => "-",
            };
            format!("{} {f}", c.label())
        })
    }

    #[test]
    fn a_decklink_list_is_read_whole() {
        let modes = parse_options(DECKLINK);
        assert_eq!(modes.len(), 11);
        assert_eq!(modes[0].min, (720, 486));
        assert_eq!(modes[0].fps_max, 29.97);
        assert!(modes.iter().any(|m| m.max == (1920, 1080) && m.fps_max == 25.0));
        assert!(modes.iter().all(|m| m.format == Format::Pixel("uyvy422".into())));
    }

    #[test]
    fn an_elgato_list_has_raw_and_mjpeg_and_a_range_of_rates() {
        let modes = parse_options(ELGATO);
        assert_eq!(modes.len(), 5, "the line with no format name is skipped");
        assert_eq!(modes[0].format, Format::Pixel("yuyv422".into()));
        assert_eq!((modes[0].fps_min, modes[0].fps_max), (30.0, 60.0));
        assert_eq!(modes[4].format, Format::Codec("mjpeg".into()));
        assert_eq!(modes[4].max, (1920, 1080));
    }

    #[test]
    fn an_empty_or_unusable_list_has_no_modes() {
        assert!(parse_options(EMPTY).is_empty());
        assert!(parse_options("").is_empty());
        assert!(parse_options("pixel_format=yuyv422 min s=bad fps=30 max s=1x1 fps=30").is_empty());
    }

    #[test]
    fn the_modes_picked_for_a_decklink() {
        assert_eq!(pick(DECKLINK, 1920, 1080, 25.0), "1920x1080@25 uyvy422");
        assert_eq!(pick(DECKLINK, 1920, 1080, 50.0), "1920x1080@50 uyvy422");
        assert_eq!(pick(DECKLINK, 1920, 1080, 30.0), "1920x1080@30 uyvy422");
        assert_eq!(pick(DECKLINK, 1920, 1080, 29.97), "1920x1080@29.97 uyvy422");
        assert_eq!(pick(DECKLINK, 1280, 720, 60.0), "1280x720@59.94 uyvy422");
        // No 1600x900: the largest below, at the show's rate.
        assert_eq!(pick(DECKLINK, 1600, 900, 50.0), "1280x720@50 uyvy422");
        // A 4K show: the card tops out at 1080.
        assert_eq!(pick(DECKLINK, 3840, 2160, 25.0), "1920x1080@25 uyvy422");
        // A show smaller than everything: the smallest mode.
        assert_eq!(pick(DECKLINK, 320, 240, 25.0), "720x486@29.97 uyvy422");
        // No 100 fps, no 200 fps, no 50/2: closest by ratio at 1080.
        assert_eq!(pick(DECKLINK, 1920, 1080, 100.0), "1920x1080@50 uyvy422");
    }

    #[test]
    fn a_1080i50_card_that_reports_25_is_taken_for_a_50_show() {
        let modes = parse_options(
            "pixel_format=uyvy422  min s=1920x1080 fps=25 max s=1920x1080 fps=25\n\
             pixel_format=uyvy422  min s=720x486 fps=29.97 max s=720x486 fps=29.97\n",
        );
        let c = choose(&modes, want(1920, 1080, 50.0), "").unwrap();
        assert_eq!((c.size, c.fps), ((1920, 1080), 25.0));
        let c = choose(&modes, want(1920, 1080, 12.5), "").unwrap();
        assert_eq!(c.fps, 25.0, "double works too");
    }

    #[test]
    fn the_modes_picked_for_an_elgato() {
        // Raw wins over mjpeg where both reach the size and rate.
        assert_eq!(pick(ELGATO, 1280, 720, 60.0), "1280x720@60 yuyv422");
        assert_eq!(pick(ELGATO, 1280, 720, 30.0), "1280x720@30 yuyv422");
        // Only mjpeg offers 1080.
        assert_eq!(pick(ELGATO, 1920, 1080, 50.0), "1920x1080@50 mjpeg");
        // 25 is below its range, so double it.
        assert_eq!(pick(ELGATO, 1920, 1080, 25.0), "1920x1080@50 mjpeg");
        assert_eq!(pick(ELGATO, 1920, 1080, 60.0), "1920x1080@60 mjpeg");
        assert_eq!(pick(ELGATO, 1024, 768, 30.0), "640x480@30 yuyv422");
    }

    #[test]
    fn an_empty_list_chooses_nothing() {
        assert_eq!(choose(&[], want(1920, 1080, 25.0), ""), None);
    }

    #[test]
    fn a_pick_in_the_settings_wins_and_a_bad_one_is_ignored() {
        let modes = parse_options(DECKLINK);
        let c = choose(&modes, want(1920, 1080, 25.0), "1280x720@59.94").unwrap();
        assert_eq!((c.size, c.fps), ((1280, 720), 59.94));
        assert_eq!(c.format, Some(Format::Pixel("uyvy422".into())));
        // Not in the list: tried anyway, with no format.
        let c = choose(&modes, want(1920, 1080, 25.0), "800x600@30").unwrap();
        assert_eq!((c.size, c.fps, c.format), ((800, 600), 30.0, None));
        let c = choose(&modes, want(1920, 1080, 25.0), "banana").unwrap();
        assert_eq!(c.label(), "1920x1080@25");
        assert_eq!(parse_setting("1920x1080@25"), Some(((1920, 1080), 25.0)));
        assert_eq!(parse_setting(""), None);
        assert_eq!(parse_setting("1920x1080"), None);
        assert_eq!(parse_setting("0x1080@25"), None);
    }

    #[test]
    fn the_picker_lists_sizes_and_rates_largest_first() {
        let l = labels(&parse_options(DECKLINK));
        assert_eq!(l.first().map(String::as_str), Some("1920x1080@59.94"));
        assert!(l.contains(&"1920x1080@25".to_string()));
        assert_eq!(l.last().map(String::as_str), Some("720x486@29.97"));
        assert!(labels(&[]).is_empty());
    }

    fn args(log: &str, w: u32, h: u32, fps: f64, setting: &str) -> Vec<String> {
        plan(&parse_options(log), want(w, h, fps), setting).options
    }

    #[test]
    fn the_options_passed_for_each_case() {
        assert_eq!(
            args(DECKLINK, 1920, 1080, 25.0, ""),
            ["-video_size", "1920x1080", "-framerate", "25", "-pixel_format", "uyvy422"]
        );
        assert_eq!(
            args(DECKLINK, 1920, 1080, 29.97, ""),
            ["-video_size", "1920x1080", "-framerate", "30000/1001", "-pixel_format", "uyvy422"]
        );
        assert_eq!(
            args(DECKLINK, 1280, 720, 60.0, ""),
            ["-video_size", "1280x720", "-framerate", "60000/1001", "-pixel_format", "uyvy422"]
        );
        assert_eq!(
            args(ELGATO, 1920, 1080, 30.0, ""),
            ["-video_size", "1920x1080", "-framerate", "30", "-vcodec", "mjpeg"]
        );
        assert_eq!(
            args(ELGATO, 1280, 720, 60.0, "640x480@60"),
            ["-video_size", "640x480", "-framerate", "60", "-pixel_format", "yuyv422"]
        );
        // No list: the show's own size and rate, no format.
        assert_eq!(args(EMPTY, 1920, 1080, 25.0, ""), ["-video_size", "1920x1080", "-framerate", "25"]);
    }

    #[test]
    fn the_whole_command_for_a_1080p25_show() {
        let plain: Vec<String> =
            ["-f", "dshow", "-rtbufsize", "128M", "-i", "video=Cam"].map(String::from).to_vec();
        let options = args(DECKLINK, 1920, 1080, 25.0, "");
        assert_eq!(
            with_options(&plain, &options).join(" "),
            "-f dshow -rtbufsize 128M -video_size 1920x1080 -framerate 25 -pixel_format uyvy422 -i video=Cam"
        );
        assert_eq!(with_options(&plain, &[]), plain);
    }

    #[test]
    fn the_status_names_a_mode_only_when_it_differs_from_the_show() {
        let modes = parse_options(DECKLINK);
        assert_eq!(plan(&modes, want(1920, 1080, 25.0), "").note, None);
        assert_eq!(plan(&modes, want(1920, 1080, 29.97), "").note, None, "29.97 is 30");
        let note = plan(&modes, want(1600, 900, 50.0), "").note.unwrap();
        assert!(note.contains("1280x720 50"), "{note}");
        let note = plan(&modes, want(1920, 1080, 50.0), "1920x1080@25").note.unwrap();
        assert!(note.contains("1920x1080 25"), "{note}");
        assert_eq!(plan(&[], want(1920, 1080, 25.0), "").note, None);
    }

    #[test]
    fn a_failed_open_is_retried_once_with_no_options() {
        let mut f = Fallback::new(true);
        assert!(!f.plain(), "the mode comes first");
        assert!(f.after(false), "no picture: again at once");
        assert!(f.plain());
        assert!(!f.after(true), "plain worked: it stays");
        assert!(f.plain());
        assert!(!f.after(false), "plain lost too: wait, and start over from the mode");
        assert!(!f.plain());
    }

    #[test]
    fn a_mode_that_worked_is_kept_and_a_device_with_no_options_has_nothing_to_drop() {
        let mut f = Fallback::new(true);
        assert!(!f.after(true));
        assert!(!f.plain());
        let mut f = Fallback::new(false);
        assert!(!f.after(false));
        assert!(!f.plain());
    }

    /// Desktop Video 16.5 with a 1080i50 signal: only the incoming mode, on two pins.
    const BLACKMAGIC: &str = "[dshow @ 0000027277114c40] DirectShow video device options (from video devices)
[dshow @ 0000027277114c40]  Pin \"Output0\" (alternative pin name \"0\")
[dshow @ 0000027277114c40]   pixel_format=uyvy422  min s=1920x1080 fps=25 max s=1920x1080 fps=25
[dshow @ 0000027277114c40]   vcodec=v210  min s=1920x1080 fps=25 max s=1920x1080 fps=25
[dshow @ 0000027277114c40]  Pin \"Output1\" (alternative pin name \"1\")
[dshow @ 0000027277114c40]   pixel_format=uyvy422  min s=1920x1080 fps=25 max s=1920x1080 fps=25
[dshow @ 0000027277114c40]   vcodec=v210  min s=1920x1080 fps=25 max s=1920x1080 fps=25
";

    /// Game Capture HD60 S as printed, with `inf` minimums and 60.0002.
    const HD60S: &str = "[dshow @ 000002d430dc4ec0] DirectShow video device options (from video devices)
[dshow @ 000002d430dc4ec0]  Pin \"Video Capture\" (alternative pin name \"0\")
[dshow @ 000002d430dc4ec0]   pixel_format=yuyv422  min s=1920x1080 fps=25 max s=1920x1080 fps=50
[dshow @ 000002d430dc4ec0]   pixel_format=yuyv422  min s=1920x1080 fps=29.97 max s=1920x1080 fps=60.0002
[dshow @ 000002d430dc4ec0]   pixel_format=yuyv422  min s=1920x1080 fps=inf max s=1920x1080 fps=25
[dshow @ 000002d430dc4ec0]   pixel_format=yuv420p  min s=1920x1080 fps=inf max s=1920x1080 fps=25
[dshow @ 000002d430dc4ec0]   pixel_format=bgr24  min s=1920x1080 fps=inf max s=1920x1080 fps=25
[dshow @ 000002d430dc4ec0]   pixel_format=bgr0  min s=1920x1080 fps=inf max s=1920x1080 fps=25
";

    fn joined(log: &str, w: u32, h: u32, fps: f64) -> String {
        args(log, w, h, fps, "").join(" ")
    }

    #[test]
    fn the_real_blackmagic_list_has_one_mode_on_two_pins() {
        let modes = parse_options(BLACKMAGIC);
        assert_eq!(modes.len(), 2, "the second pin repeats the first");
        assert_eq!(
            joined(BLACKMAGIC, 1920, 1080, 25.0),
            "-video_size 1920x1080 -framerate 25 -pixel_format uyvy422"
        );
        assert_eq!(
            joined(BLACKMAGIC, 1920, 1080, 50.0),
            "-video_size 1920x1080 -framerate 25 -pixel_format uyvy422"
        );
        let note = plan(&modes, want(1920, 1080, 50.0), "").note.unwrap();
        assert!(note.contains("1920x1080 25"), "{note}");
        assert_eq!(plan(&modes, want(1920, 1080, 25.0), "").note, None);
    }

    #[test]
    fn the_real_hd60s_list_reads_inf_as_a_range_and_60_0002_as_60() {
        let modes = parse_options(HD60S);
        assert_eq!(modes.len(), 6);
        assert!(modes.iter().all(|m| m.fps_min.is_finite() && m.fps_max.is_finite()));
        assert_eq!(modes[1].fps_max, 60.0);
        assert_eq!((modes[2].fps_min, modes[2].fps_max), (1.0, 25.0));
        assert_eq!(
            joined(HD60S, 1920, 1080, 25.0),
            "-video_size 1920x1080 -framerate 25 -pixel_format yuyv422"
        );
        assert_eq!(
            joined(HD60S, 1920, 1080, 50.0),
            "-video_size 1920x1080 -framerate 50 -pixel_format yuyv422"
        );
        assert_eq!(
            joined(HD60S, 1920, 1080, 30.0),
            "-video_size 1920x1080 -framerate 30 -pixel_format yuyv422"
        );
        for fps in [10.0, 25.0, 29.97, 50.0, 60.0, 120.0] {
            let text = joined(HD60S, 1920, 1080, fps);
            assert!(!text.contains("inf") && !text.contains("NaN"), "{text}");
        }
    }

    #[test]
    fn a_rate_with_no_top_is_not_a_mode() {
        assert!(parse_options("pixel_format=yuyv422 min s=640x480 fps=inf max s=640x480 fps=inf").is_empty());
        assert!(parse_options("pixel_format=yuyv422 min s=640x480 fps=NaN max s=640x480 fps=30").is_empty());
    }

    #[test]
    fn rates_are_written_as_the_device_compares_them() {
        assert_eq!(rate_arg(25.0), "25");
        assert_eq!(rate_arg(29.97), "30000/1001");
        assert_eq!(rate_arg(59.94), "60000/1001");
        assert_eq!(rate_arg(23.976), "24000/1001");
        assert_eq!(rate_arg(12.5), "12.5");
    }

    /// The picker asks on every frame while the list is missing: only the
    /// first ask may start a read.
    #[test]
    fn asking_every_frame_starts_one_read() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let device = "unit test camera: one read";
        assert_eq!(cached(device), Known::Unasked);
        let started = Arc::new(AtomicUsize::new(0));
        for _ in 0..200 {
            let started = started.clone();
            read_in_background_with(device, move |_| {
                started.fetch_add(1, Ordering::SeqCst);
            });
        }
        // The thread of the first one may still be starting.
        let deadline = Instant::now() + Duration::from_secs(5);
        while started.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(cached(device), Known::Reading, "being read is not 'never asked'");
        seed(device, Vec::new());
        read_in_background_with(device, |_| panic!("a list already read is not read again"));
    }

    #[test]
    fn a_list_that_never_came_is_asked_again_only_after_a_pause() {
        let device = "unit test camera: failed";
        CACHE.lock().unwrap().insert(device.to_string(), Listing::Failed(Instant::now()));
        assert_eq!(cached(device), Known::Failed);
        read_in_background_with(device, |_| panic!("too soon"));
        let long_ago = Instant::now().checked_sub(RETRY_AFTER + Duration::from_secs(1)).unwrap();
        CACHE.lock().unwrap().insert(device.to_string(), Listing::Failed(long_ago));
        read_in_background_with(device, |_| {});
        assert!(matches!(cached(device), Known::Reading | Known::Unasked));
    }
}

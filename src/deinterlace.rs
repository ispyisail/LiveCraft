//! Deinterlacing an input's picture in its own ffmpeg, before it is scaled
//! and brought to the project's rate (see `sources::input_filter`).
//!
//! The filter is `bwdif` (FFmpeg's, run through the command line). What
//! decides whether it works is whether ffmpeg flags a picture as interlaced:
//! `deint=interlaced` only touches flagged pictures, and leaves the others
//! bit for bit as they were, which is what makes it safe to leave on for a
//! source not known to be interlaced. Measured with FFmpeg 8.0:
//!
//! - A file's or stream's decoder flags its pictures (MPEG-2, H.264 and
//!   HEVC do), and ffprobe/ffmpeg say the field order of the stream.
//! - A capture card or camera through DirectShow gives uncompressed pictures
//!   that carry no flag, and its stream line names no field order. There,
//!   `deint=interlaced` alone never fires. `idet` ahead of it looks at the
//!   pictures and sets (or clears) the flag and the field order itself,
//!   so no restart or second look is needed.
//!
//! DirectShow's stream line names no field order, so a camera cannot be
//! told interlaced from progressive at start: Auto looks at every picture,
//! at a cost, and a new camera input starts Off (see `Input::new`).
//!
//! Alpha: `bwdif` takes the `yuva*` formats and passes the alpha plane on
//! untouched (tested below), so files with alpha need no exception in Auto.
//!
//! The rate: `bwdif` can make a picture of each field (`send_field`, 50 from
//! 1080i50's 25 frames) or one of each frame (`send_frame`). The fields are
//! used when the project runs at least 1.5 times as fast as the source's
//! frames, so a 1080i50 source in a 50 fps project keeps all its motion and
//! in a 25 fps one costs half as much.

use crate::model::Deinterlace;

/// The order in which a frame's two fields were taken, as ffprobe's
/// `field_order` says it (`tt`, `bb`, `tb`, `bt` and `progressive`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldOrder {
    Progressive,
    /// Top field first.
    Tff,
    /// Bottom field first.
    Bff,
    /// Interlaced, or not: the file does not say.
    Unknown,
}

impl FieldOrder {
    /// Reads what ffprobe prints for `field_order`.
    pub fn parse(word: &str) -> FieldOrder {
        match word.trim() {
            "progressive" => FieldOrder::Progressive,
            "tt" | "tb" => FieldOrder::Tff,
            "bb" | "bt" => FieldOrder::Bff,
            _ => FieldOrder::Unknown,
        }
    }
}

/// Where a picture comes from, as far as telling its fields goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Origin {
    /// A camera or capture card: pictures with no flag and no word on them.
    Capture,
    /// A network stream: its decoder flags the pictures it knows are
    /// interlaced.
    Stream,
    /// A file, once ffprobe has said what it holds: the order of its fields
    /// and its frame rate. `None` if ffprobe has not answered.
    File { order: Option<FieldOrder>, fps: Option<f64> },
}

/// Whether to make a picture of each field, for a project at `project_fps`
/// and a source of `source_fps` frames a second (25, the usual interlaced
/// rate in Europe, when it is not known).
pub fn field_rate(project_fps: u32, source_fps: Option<f64>) -> bool {
    let source = source_fps.filter(|f| *f > 1.0).unwrap_or(25.0);
    project_fps as f64 >= 1.5 * source
}

/// The filter that deinterlaces this input in a project at `project_fps`,
/// or `None` when its picture is left alone.
pub fn filter(setting: Deinterlace, origin: Origin, project_fps: u32) -> Option<String> {
    let (order, source_fps) = match origin {
        Origin::File { order, fps } => (order, fps),
        _ => (None, None),
    };
    let mode = if field_rate(project_fps, source_fps) { "send_field" } else { "send_frame" };
    let parity = match order {
        Some(FieldOrder::Tff) => "tff",
        Some(FieldOrder::Bff) => "bff",
        _ => "auto",
    };
    let bwdif = |deint: &str| format!("bwdif=mode={mode}:parity={parity}:deint={deint}");
    match setting {
        Deinterlace::Off => None,
        // Every picture; the field order is the file's when it says, and the
        // pictures' own when they have one (see the module).
        Deinterlace::On => Some(match origin {
            Origin::Capture => format!("idet,{}", bwdif("all")),
            _ => bwdif("all"),
        }),
        Deinterlace::Auto => match origin {
            Origin::Capture => Some(format!("idet,{}", bwdif("interlaced"))),
            Origin::Stream => Some(bwdif("interlaced")),
            Origin::File { order: Some(FieldOrder::Progressive), .. } => None,
            // Said to be interlaced: the decoder flags what it decodes.
            Origin::File { order: Some(FieldOrder::Tff | FieldOrder::Bff), .. } => Some(bwdif("interlaced")),
            // Not said (many codecs never say, progressive or not), or ffprobe
            // has not answered: what the decoder flags costs next to nothing
            // on a progressive file.
            Origin::File { order: None | Some(FieldOrder::Unknown), .. } => Some(bwdif("interlaced")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(order: FieldOrder, fps: f64) -> Origin {
        Origin::File { order: Some(order), fps: Some(fps) }
    }

    #[test]
    fn ffprobe_words_are_read() {
        assert_eq!(FieldOrder::parse("progressive\r"), FieldOrder::Progressive);
        for w in ["tt", "tb"] {
            assert_eq!(FieldOrder::parse(w), FieldOrder::Tff);
        }
        for w in ["bb", "bt"] {
            assert_eq!(FieldOrder::parse(w), FieldOrder::Bff);
        }
        assert_eq!(FieldOrder::parse("unknown"), FieldOrder::Unknown);
        assert_eq!(FieldOrder::parse("N/A"), FieldOrder::Unknown);
    }

    #[test]
    fn the_rate_follows_the_project_against_the_sources_frames() {
        // 1080i50: 25 frames a second.
        assert!(field_rate(50, Some(25.0)), "a field for each picture of a 50 fps project");
        assert!(!field_rate(25, Some(25.0)), "a frame for each picture of a 25 fps one");
        assert!(field_rate(60, Some(29.97)));
        assert!(!field_rate(30, Some(29.97)));
        assert!(!field_rate(30, Some(25.0)), "no use making 50 to take 30");
        assert!(field_rate(50, None) && !field_rate(25, None), "25 is assumed for a camera");
        assert!(field_rate(60, Some(0.0)), "a rate that makes no sense counts as not known");
    }

    #[test]
    fn off_adds_nothing() {
        for origin in [Origin::Capture, Origin::Stream, file(FieldOrder::Tff, 25.0)] {
            assert_eq!(filter(Deinterlace::Off, origin, 50), None);
        }
    }

    #[test]
    fn a_capture_card_is_looked_at_by_idet_before_bwdif() {
        assert_eq!(
            filter(Deinterlace::Auto, Origin::Capture, 50).as_deref(),
            Some("idet,bwdif=mode=send_field:parity=auto:deint=interlaced")
        );
        assert_eq!(
            filter(Deinterlace::Auto, Origin::Capture, 25).as_deref(),
            Some("idet,bwdif=mode=send_frame:parity=auto:deint=interlaced")
        );
        assert_eq!(
            filter(Deinterlace::On, Origin::Capture, 25).as_deref(),
            Some("idet,bwdif=mode=send_frame:parity=auto:deint=all")
        );
    }

    #[test]
    fn a_stream_relies_on_what_its_decoder_flags() {
        assert_eq!(
            filter(Deinterlace::Auto, Origin::Stream, 50).as_deref(),
            Some("bwdif=mode=send_field:parity=auto:deint=interlaced")
        );
        assert_eq!(
            filter(Deinterlace::On, Origin::Stream, 25).as_deref(),
            Some("bwdif=mode=send_frame:parity=auto:deint=all")
        );
    }

    #[test]
    fn a_file_is_deinterlaced_when_ffprobe_says_it_is_interlaced() {
        assert_eq!(
            filter(Deinterlace::Auto, file(FieldOrder::Tff, 25.0), 50).as_deref(),
            Some("bwdif=mode=send_field:parity=tff:deint=interlaced")
        );
        assert_eq!(
            filter(Deinterlace::Auto, file(FieldOrder::Bff, 25.0), 25).as_deref(),
            Some("bwdif=mode=send_frame:parity=bff:deint=interlaced")
        );
        assert_eq!(
            filter(Deinterlace::Auto, file(FieldOrder::Unknown, 25.0), 25).as_deref(),
            Some("bwdif=mode=send_frame:parity=auto:deint=interlaced")
        );
        assert_eq!(
            filter(Deinterlace::Auto, Origin::File { order: None, fps: None }, 50).as_deref(),
            Some("bwdif=mode=send_field:parity=auto:deint=interlaced"),
            "ffprobe not answered"
        );
    }

    #[test]
    fn a_progressive_file_is_left_alone_in_auto_only() {
        assert_eq!(filter(Deinterlace::Auto, file(FieldOrder::Progressive, 25.0), 25), None);
        assert_eq!(
            filter(Deinterlace::On, file(FieldOrder::Progressive, 25.0), 25).as_deref(),
            Some("bwdif=mode=send_frame:parity=auto:deint=all"),
            "on is on"
        );
    }

    #[test]
    fn a_camera_starts_off_as_looking_at_every_picture_costs_a_quarter_core() {
        let camera = Kind::Camera { device: "cam".into(), ptz_host: String::new(), mode: String::new() };
        assert_eq!(Input::new(1, "cam", camera).deinterlacing(), Deinterlace::Off);
        let stream = Kind::Network { url: "srt://x".into(), buffer_ms: 0 };
        assert_eq!(Input::new(2, "net", stream).deinterlacing(), Deinterlace::Auto);
        assert_eq!(
            Input::new(
                3,
                "file",
                Kind::Video { path: "a.mp4".into(), looped: false, mark_in: 0, mark_out: 0, rate: 1.0 }
            )
            .deinterlacing(),
            Deinterlace::Auto
        );
    }

    // --- With the real ffmpeg: the filters this module builds, through the
    // chain an input runs (`sources::input_filter`), on generated clips.

    use crate::decode;
    use crate::model::{Input, Kind};
    use crate::sources::{self, Pipe, ffmpeg};
    use std::path::{Path, PathBuf};
    use std::process::Stdio;

    const W: usize = 640;
    const H: usize = 360;

    fn have_ffmpeg() -> bool {
        let found = ffmpeg().arg("-version").stdout(Stdio::null()).status().is_ok_and(|s| s.success());
        if !found {
            eprintln!("ignoré : pas de ffmpeg");
        }
        found
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("livecraft-deinterlace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn run(args: &[&str]) {
        let out = ffmpeg().args(["-v", "error", "-y"]).args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    /// 2 s of a moving test picture, one frame to two fields, the top field first.
    fn interlaced_clip(name: &str) -> PathBuf {
        let path = scratch(name);
        run(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x360:r=50:d=2",
            "-vf",
            "tinterlace=mode=interleave_top,setfield=tff,format=yuv420p",
            "-c:v",
            "mpeg2video",
            "-flags",
            "+ildct+ilme",
            "-b:v",
            "12M",
            "-r",
            "25",
            path.to_str().unwrap(),
        ]);
        path
    }

    /// The same, as a camera would give it: uncompressed, with no flags.
    fn raw_clip(from: &Path, name: &str) -> PathBuf {
        let path = scratch(name);
        run(&["-i", from.to_str().unwrap(), "-f", "rawvideo", "-pix_fmt", "uyvy422", path.to_str().unwrap()]);
        path
    }

    fn raw_args(path: &Path) -> Vec<String> {
        ["-f", "rawvideo", "-pix_fmt", "uyvy422", "-s", "640x360", "-r", "25", "-i"]
            .iter()
            .map(|s| s.to_string())
            .chain([path.to_str().unwrap().to_string()])
            .collect()
    }

    fn file_args(path: &Path) -> Vec<String> {
        vec!["-i".into(), path.to_str().unwrap().into()]
    }

    struct Seen {
        frames: usize,
        /// What ffmpeg's idet found in the pictures that came out.
        interlaced: u32,
        progressive: u32,
        nv12: Vec<u8>,
    }

    /// Runs `input` through `vf` (an input's whole chain) and looks at what comes out.
    fn through(input: &[String], vf: &str) -> Seen {
        let out = ffmpeg()
            .args(input)
            .args(["-an", "-vf", &format!("{vf},idet"), "-f", "rawvideo", "-pix_fmt", "nv12", "pipe:1"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(out.status.success(), "{log}");
        let line = log.lines().rev().find(|l| l.contains("Multi frame detection")).expect(&log);
        let n = |word: &str| -> u32 {
            let rest = &line[line.find(word).unwrap() + word.len()..];
            rest.trim_start_matches(':').split_whitespace().next().unwrap().parse().unwrap()
        };
        Seen {
            frames: out.stdout.len() / (W * H * 3 / 2),
            interlaced: n("TFF") + n("BFF"),
            progressive: n("Progressive"),
            nv12: out.stdout,
        }
    }

    /// How much the lines of NV12 pictures disagree with their neighbours: what combing adds.
    fn comb(nv12: &[u8]) -> f64 {
        let (mut sum, mut count) = (0u64, 0u64);
        let size = W * H * 3 / 2;
        for pic in nv12.chunks_exact(size) {
            let y = &pic[..W * H];
            for r in (1..H - 1).step_by(2) {
                for x in (0..W).step_by(2) {
                    let (a, b, c) =
                        (y[(r - 1) * W + x] as i32, y[r * W + x] as i32, y[(r + 1) * W + x] as i32);
                    sum += (2 * b - a - c).unsigned_abs() as u64;
                    count += 1;
                }
            }
        }
        sum as f64 / count as f64
    }

    fn chain(setting: Deinterlace, origin: Origin, fps: u32) -> String {
        sources::input_filter(W, H, fps, Pipe::Nv12, setting, Some(origin))
    }

    /// ffprobe's word on `file`, with the cache warm first: `decode::look`
    /// only waits a moment for it, and on a busy PC (the full test run) that
    /// moment is too short.
    fn look_of(file: &Path) -> decode::Look {
        let file = file.to_str().unwrap();
        decode::ask_ahead(vec![file.to_string()]);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(look) = decode::look(file) {
                return look;
            }
            assert!(std::time::Instant::now() < until, "ffprobe never said what {file} holds");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn file_origin(path: &Path) -> Origin {
        let look = look_of(path);
        Origin::File { order: Some(look.order), fps: look.fps }
    }

    #[test]
    fn an_interlaced_file_loses_its_combs_at_the_field_rate() {
        if !have_ffmpeg() {
            return;
        }
        let clip = interlaced_clip("i50.ts");
        let origin = file_origin(&clip);
        assert_eq!(origin, Origin::File { order: Some(FieldOrder::Tff), fps: Some(25.0) });
        let before = through(&file_args(&clip), &chain(Deinterlace::Off, origin, 50));
        let after = through(&file_args(&clip), &chain(Deinterlace::Auto, origin, 50));
        assert!(
            before.interlaced >= 40 && before.progressive <= 5,
            "the clip is combed: {}",
            before.interlaced
        );
        assert!(after.progressive >= 9 * after.interlaced, "{} / {}", after.progressive, after.interlaced);
        // 25 interlaced frames a second in a 50 fps project: every field is a picture.
        assert_eq!((before.frames, after.frames), (100, 100));
    }

    #[test]
    fn an_interlaced_file_in_a_project_at_its_frame_rate_keeps_one_picture_a_frame() {
        if !have_ffmpeg() {
            return;
        }
        let clip = interlaced_clip("i25.ts");
        let origin = file_origin(&clip);
        let after = through(&file_args(&clip), &chain(Deinterlace::Auto, origin, 25));
        assert!(after.progressive >= 9 * after.interlaced, "{} / {}", after.progressive, after.interlaced);
        assert_eq!(after.frames, 50);
    }

    #[test]
    fn a_camera_whose_pictures_carry_no_flag_is_deinterlaced_by_looking_at_them() {
        if !have_ffmpeg() {
            return;
        }
        let raw = raw_clip(&interlaced_clip("i50c.ts"), "i50.uyvy");
        let off = through(&raw_args(&raw), &chain(Deinterlace::Off, Origin::Capture, 50));
        let auto = through(&raw_args(&raw), &chain(Deinterlace::Auto, Origin::Capture, 50));
        let forced = through(&raw_args(&raw), &chain(Deinterlace::On, Origin::Capture, 50));
        // Measured on the pictures themselves: idet keeps seeing the combs of the chroma in the
        // NV12 this chain makes of 4:2:2, deinterlaced or not.
        let (c_off, c_auto, c_on) = (comb(&off.nv12), comb(&auto.nv12), comb(&forced.nv12));
        assert!(c_auto < 0.5 * c_off && c_on < 0.5 * c_off, "off {c_off}, auto {c_auto}, on {c_on}");
        assert_eq!((off.frames, auto.frames, forced.frames), (100, 100, 100));
        // Why idet is there: the flag is what bwdif goes by, and a camera sets none.
        let unflagged = "bwdif=mode=send_field:parity=auto:deint=interlaced";
        let blind =
            through(&raw_args(&raw), &format!("{unflagged},{}", sources::fit_filter(W, H, 50, Pipe::Nv12)));
        assert!(comb(&blind.nv12) > 0.9 * c_off, "without idet nothing is deinterlaced");
    }

    #[test]
    fn a_stream_flagged_interlaced_is_deinterlaced_without_idet() {
        if !have_ffmpeg() {
            return;
        }
        let clip = interlaced_clip("i50s.ts");
        let after = through(&file_args(&clip), &chain(Deinterlace::Auto, Origin::Stream, 25));
        assert!(after.progressive >= 9 * after.interlaced, "{} / {}", after.progressive, after.interlaced);
        assert_eq!(after.frames, 50);
    }

    /// `bwdif` works on the alpha formats (`yuva*`) and hands them on as they were, so a file
    /// with alpha that ffprobe does not call progressive loses nothing in Auto.
    #[test]
    fn alpha_survives_the_deinterlacer_in_auto() {
        if !have_ffmpeg() {
            return;
        }
        let clip = scratch("alpha.mkv");
        run(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=640x360:r=25:d=1,format=yuva420p,geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='if(gt(X,320),0,255)'",
            "-c:v",
            "ffv1",
            clip.to_str().unwrap(),
        ]);
        let look = look_of(&clip);
        assert!(!look.opaque, "the clip has alpha, so it is piped as RGBA");
        // Many codecs do not say the order: Auto then adds bwdif, which must keep the alpha.
        let origin = Origin::File { order: None, fps: look.fps };
        let vf = sources::input_filter(W, H, 25, Pipe::Rgba, Deinterlace::Auto, Some(origin));
        assert!(vf.contains("bwdif"), "{vf}");
        let out = ffmpeg()
            .args(["-v", "error", "-i", clip.to_str().unwrap(), "-an", "-vf", &vf])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout.len() / (W * H * 4), 25);
        let alpha: Vec<u8> = out.stdout.iter().skip(3).step_by(4).copied().collect();
        let clear = alpha.iter().filter(|a| **a == 0).count() as f64 / alpha.len() as f64;
        let solid = alpha.iter().filter(|a| **a == 255).count() as f64 / alpha.len() as f64;
        assert!((clear - 0.5).abs() < 0.02 && (solid - 0.5).abs() < 0.02, "clear {clear}, solid {solid}");
    }

    #[test]
    fn a_progressive_source_is_left_as_it_is_in_auto() {
        if !have_ffmpeg() {
            return;
        }
        // A progressive file: ffprobe says so, and nothing is added.
        let file = scratch("p25.ts");
        run(&[
            "-f",
            "lavfi",
            "-i",
            "mandelbrot=s=640x360:r=25",
            "-t",
            "2",
            "-pix_fmt",
            "yuv420p",
            "-c:v",
            "mpeg2video",
            "-b:v",
            "12M",
            file.to_str().unwrap(),
        ]);
        let origin = file_origin(&file);
        assert_eq!(origin, Origin::File { order: Some(FieldOrder::Progressive), fps: Some(25.0) });
        for fps in [25, 50] {
            assert_eq!(
                chain(Deinterlace::Auto, origin, fps),
                chain(Deinterlace::Off, origin, fps),
                "{fps} fps"
            );
        }
        // A camera or stream gets the filter, which then passes what is not interlaced
        // on bit for bit, and keeps the project's rate.
        let raw = raw_clip(&file, "p25.uyvy");
        for fps in [25, 50] {
            let base = through(&raw_args(&raw), &chain(Deinterlace::Off, Origin::Capture, fps));
            for origin in [Origin::Capture, Origin::Stream] {
                let seen = through(&raw_args(&raw), &chain(Deinterlace::Auto, origin, fps));
                assert_eq!(seen.frames, base.frames, "{origin:?} at {fps}");
                assert!(seen.nv12 == base.nv12, "{origin:?} at {fps}: the pictures changed");
            }
        }
    }
}

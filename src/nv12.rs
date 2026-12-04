//! Pictures as encoders take them from their pipe: 8 bit 4:2:0, a plane of
//! luma then one of interleaved blue and red differences, in the limited
//! range of video. A picture is a third of the bytes of RGBA, and ffmpeg does
//! not have to convert it.
//!
//! The matrix is BT.709, limited range: what the delivery outputs are tagged
//! as (see `BT709` in `output.rs`), so ffmpeg takes these pictures as they are.
//! The card does the same sums in `gpu.wgsl` (`fs_luma`, `fs_chroma`).
//!
//! The same layout also comes the other way: an input's ffmpeg pipes NV12 and
//! `to_rgba` (on the card, `fs_nv12`: the same sums) makes the RGBA that keys,
//! effects and layers work on. Inputs are limited range too (ffmpeg moves full
//! range into it) and in the matrix the source was made for.

use crate::frame::{Frame, ROWS};
use rayon::prelude::*;

pub struct Nv12 {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
    /// What the differences mean. BT.709 for the encoders' pictures.
    pub matrix: Matrix,
    /// Where the picture itself lies (left, top, right, bottom) when the
    /// source did not fill it: outside is the transparent padding the RGBA
    /// chain makes. The whole picture, as it comes from the encoders' side.
    pub fit: [usize; 4],
}

/// Where ffmpeg puts a `sw`×`sh` source fitted into `w`×`h` as `fit_scale`
/// says (kept in shape, sides to even numbers, centred, offsets even for the
/// chroma): left, top, right, bottom.
pub fn fitted(sw: usize, sh: usize, w: usize, h: usize) -> [usize; 4] {
    if sw == 0 || sh == 0 {
        return [0, 0, w, h];
    }
    let k = (w as f64 / sw as f64).min(h as f64 / sh as f64);
    let even = |v: f64| (((v / 2.0).round() * 2.0) as usize).clamp(2, usize::MAX);
    let (iw, ih) = (even(sw as f64 * k).min(w), even(sh as f64 * k).min(h));
    let (x, y) = (((w - iw) / 2) & !1, ((h - ih) / 2) & !1);
    [x, y, x + iw, y + ih]
}

/// The size of the picture in a line of ffmpeg's log describing an input
/// stream, as `Matrix::from_stream_line` reads it.
pub fn stream_size(line: &str) -> Option<(usize, usize)> {
    let line = &line[line.find("Video:")?..];
    line.split([',', ' ']).find_map(|t| {
        let (w, h) = t.split_once('x')?;
        Some((w.parse::<usize>().ok().filter(|w| *w > 0)?, h.parse::<usize>().ok().filter(|h| *h > 0)?))
    })
}

/// Whether a line of ffmpeg's log describing an input stream names an RGB
/// pixel format (`bgr0`, `rgb24`, `gbrp`...), the second of the stream's
/// comma separated parts outside brackets: `Video: bmp, bgra, 1920x1080`.
fn rgb_format(line: &str) -> bool {
    let line = &line[line.find("Video:").map_or(0, |at| at + 6)..];
    let (mut depth, mut part, mut format) = (0, 0, String::new());
    for c in line.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => part += 1,
            _ if part == 1 && depth == 0 && !c.is_whitespace() => format.push(c),
            _ => {}
        }
        if part > 1 {
            break;
        }
    }
    ["rgb", "bgr", "argb", "abgr", "gbr", "0rgb", "0bgr"].iter().any(|p| format.starts_with(p))
}

/// The colour matrix a picture's YUV is in. What an input's pipe carries is
/// whatever its source was made for, and the conversion to RGB must use it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Matrix {
    #[default]
    Bt709,
    /// Standard definition.
    Bt601,
}

impl Matrix {
    /// What a source that does not say is taken for: HD is BT.709, anything
    /// smaller BT.601.
    pub fn assumed_for(w: usize, h: usize) -> Self {
        if h >= 720 || w >= 1280 { Matrix::Bt709 } else { Matrix::Bt601 }
    }

    /// The matrix of an input picture as ffmpeg's log describes it, in a line
    /// such as `Stream #0:0: Video: h264 (High), yuv420p(tv, bt709/unknown/
    /// unknown, progressive), 1920x1080 [...]`: the one it names, else what
    /// the size suggests. `None` for a line that does not describe a picture.
    pub fn from_stream_line(line: &str) -> Option<Self> {
        let line = &line[line.find("Video:")?..];
        // The codec has brackets too: the pixel format's hold the field order.
        let group = line.match_indices('(').find_map(|(at, _)| {
            let (group, _) = line[at + 1..].split_once(')')?;
            group.split(',').any(|t| matches!(t.trim(), "tv" | "pc" | "progressive")).then_some(group)
        });
        let named = group.and_then(|g| {
            g.split(',').find_map(|part| match part.trim().split('/').next()? {
                "bt709" => Some(Matrix::Bt709),
                "bt470bg" | "smpte170m" => Some(Matrix::Bt601),
                _ => None,
            })
        });
        named.or_else(|| {
            // An RGB source (a screen) is made YUV by ffmpeg's scaler, in BT.601
            // whatever the size: it says nothing of it, the scaler's default is.
            if rgb_format(line) {
                return Some(Matrix::Bt601);
            }
            // Raw devices say nothing of colour: the size is all there is.
            let (w, h) = stream_size(line)?;
            Some(Matrix::assumed_for(w, h))
        })
    }

    /// The factors, in 16 bit fixed point, of the conversion to RGB from
    /// limited range: luma, red from V, green from U and from V, blue from U.
    pub fn factors(self) -> [i32; 5] {
        let (kr, kb) = match self {
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt601 => (0.299, 0.114),
        };
        let kg = 1.0 - kr - kb;
        let (luma, chroma) = (255.0 / 219.0, 255.0 / 224.0);
        let f = |v: f64| (v * 65536.0).round() as i32;
        [
            f(luma),
            f(2.0 * (1.0 - kr) * chroma),
            f(2.0 * kb * (1.0 - kb) / kg * chroma),
            f(2.0 * kr * (1.0 - kr) / kg * chroma),
            f(2.0 * (1.0 - kb) * chroma),
        ]
    }
}

impl Drop for Nv12 {
    fn drop(&mut self) {
        crate::frame::recycle(std::mem::take(&mut self.data));
    }
}

/// What the card can pack in whole texels: rows a multiple of 4 pixels wide
/// and an even number of them.
pub fn fits(w: usize, h: usize) -> bool {
    w >= 4 && h >= 2 && w.is_multiple_of(4) && h.is_multiple_of(2)
}

/// Fixed point of 16 bits.
const KY: [i32; 3] = [11_966, 40_254, 4_064];
const KU: [i32; 3] = [-6_596, -22_189, 28_784];
const KV: [i32; 3] = [28_784, -26_145, -2_639];

/// The two chroma samples a pixel lies between along one axis (of `n`), and
/// how much the second counts in quarters: sample centres are 2 pixels apart.
fn near(i: usize, n: usize) -> (usize, usize, i32) {
    let c = i / 2;
    if i.is_multiple_of(2) {
        (c.saturating_sub(1), c.min(n - 1), 3)
    } else {
        (c.min(n - 1), (c + 1).min(n - 1), 1)
    }
}

/// Limited range YUV to RGB, in 16 bit fixed point.
pub fn yuv_to_rgb(k: &[i32; 5], y: i32, u: i32, v: i32) -> [u8; 3] {
    let (y, u, v) = ((y - 16) * k[0] + (1 << 15), u - 128, v - 128);
    let clamp = |sum: i32| (sum >> 16).clamp(0, 255) as u8;
    [clamp(y + k[1] * v), clamp(y - k[2] * u - k[3] * v), clamp(y + k[4] * u)]
}

fn level(k: [i32; 3], [r, g, b]: [i32; 3], base: i32) -> u8 {
    // 255 steps of RGB are 219 (luma) or 224 (chroma) of video, in 1/256.
    ((k[0] * r + k[1] * g + k[2] * b + (base << 16) + (1 << 15)) >> 16).clamp(0, 255) as u8
}

impl Nv12 {
    pub fn new(w: usize, h: usize) -> Self {
        Self { w, h, data: vec![0; w * h + w * h / 2], matrix: Matrix::Bt709, fit: [0, 0, w, h] }
    }

    /// For a picture about to be overwritten whole, as a pipe does: a spare
    /// buffer of the length is taken as it is.
    pub fn for_overwrite(w: usize, h: usize) -> Self {
        let len = w * h + w * h / 2;
        let data = crate::frame::spare(len).unwrap_or_else(|| vec![0; len]);
        Self { w, h, data, matrix: Matrix::Bt709, fit: [0, 0, w, h] }
    }

    /// The pixel's luma, then the blue and red differences found between the
    /// four chroma samples around it, the nearer ones counting more: 9, 3, 3
    /// and 1 sixteenths. The card does the same sums.
    fn yuv_at(&self, x: usize, y: usize) -> [i32; 3] {
        let (cw, ch) = (self.w / 2, self.h / 2);
        let (luma, chroma) = self.data.split_at(self.w * self.h);
        let (x0, x1, wx) = near(x, cw);
        let (y0, y1, wy) = near(y, ch);
        let at = |cx: usize, cy: usize, k: usize| chroma[(cy * cw + cx) * 2 + k] as i32;
        let mix = |k: usize| {
            let top = at(x0, y0, k) * (4 - wx) + at(x1, y0, k) * wx;
            let bottom = at(x0, y1, k) * (4 - wx) + at(x1, y1, k) * wx;
            (top * (4 - wy) + bottom * wy + 8) >> 4
        };
        [luma[y * self.w + x] as i32, mix(0), mix(1)]
    }

    fn rgb_at(&self, x: usize, y: usize, k: &[i32; 5]) -> [u8; 3] {
        let [yy, u, v] = self.yuv_at(x, y);
        yuv_to_rgb(k, yy, u, v)
    }

    /// One pixel of the RGBA: transparent black where the source left padding.
    fn rgba_at(&self, x: usize, y: usize, k: &[i32; 5]) -> [u8; 4] {
        let [x0, y0, x1, y1] = self.fit;
        if x < x0 || x >= x1 || y < y0 || y >= y1 {
            return [0; 4];
        }
        let [r, g, b] = self.rgb_at(x, y, k);
        [r, g, b, 255]
    }

    /// The picture as RGBA, opaque but for any padding (see `fit`): the
    /// processor's conversion, for when there is no card, and the reference
    /// the card's is held to.
    pub fn to_rgba(&self, out: &mut Frame) {
        debug_assert_eq!((out.w, out.h), (self.w, self.h));
        let k = self.matrix.factors();
        let (w, cw, ch) = (self.w, self.w / 2, self.h / 2);
        let (luma, chroma) = self.data.split_at(w * self.h);
        // The chroma line of each row is blended from two rows of samples
        // once, then each sample serves two pixels: the same sums as
        // `yuv_at`, in a fraction of the time.
        out.data.par_chunks_mut((w * 4).max(1)).enumerate().with_min_len(ROWS).for_each_init(
            || vec![[0i32; 2]; cw],
            |line, (y, row)| {
                let [fx0, fy0, fx1, fy1] = self.fit;
                if y < fy0 || y >= fy1 {
                    row.fill(0);
                    return;
                }
                let (y0, y1, wy) = near(y, ch);
                for (c, v) in line.iter_mut().enumerate() {
                    for (k, v) in v.iter_mut().enumerate() {
                        *v = chroma[(y0 * cw + c) * 2 + k] as i32 * (4 - wy)
                            + chroma[(y1 * cw + c) * 2 + k] as i32 * wy;
                    }
                }
                let luma = &luma[y * w..(y + 1) * w];
                for (c, pair) in row.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                    let here = line[c];
                    let (prev, next) = (line[c.saturating_sub(1)], line[(c + 1).min(cw - 1)]);
                    // The even pixel lies nearer this sample than the one
                    // before, the odd one nearer than the one after.
                    let even = [0, 1].map(|k| (prev[k] + here[k] * 3 + 8) >> 4);
                    let odd = [0, 1].map(|k| (here[k] * 3 + next[k] + 8) >> 4);
                    for (i, uv) in [even, odd].into_iter().enumerate() {
                        let x = 2 * c + i;
                        pair[i * 4..i * 4 + 4].copy_from_slice(&if x < fx0 || x >= fx1 {
                            [0; 4]
                        } else {
                            let [r, g, b] = yuv_to_rgb(&k, luma[x] as i32, uv[0], uv[1]);
                            [r, g, b, 255]
                        });
                    }
                }
            },
        );
    }

    /// Small copy for the input cards, taken as `Frame::thumbnail` does, with
    /// only the pixels it looks at converted.
    pub fn thumbnail(&self, tw: usize, th: usize) -> Frame {
        let mut out = Frame::new(tw, th);
        let (sw, sh) = (self.w, self.h);
        let k = self.matrix.factors();
        out.data.chunks_mut(tw * 4).enumerate().for_each(|(y, d)| {
            let sy = (y * sh / th).min(sh - 1);
            let sy1 = (sy + sh / th / 2).min(sh - 1);
            for x in 0..tw {
                let sx = (x * sw / tw).min(sw - 1);
                let sx1 = (sx + sw / tw / 2).min(sw - 1);
                let four =
                    [(sx, sy), (sx1, sy), (sx, sy1), (sx1, sy1)].map(|(px, py)| self.rgba_at(px, py, &k));
                for c in 0..4 {
                    d[x * 4 + c] = (four.iter().map(|p| p[c] as u32).sum::<u32>() / 4) as u8;
                }
            }
        });
        out
    }

    /// The processor's conversion, for when there is no card, and the
    /// reference the card's is held to. Alpha is not looked at, as ffmpeg
    /// does not either; chroma is the mean of each 2x2 block.
    pub fn from_rgba(f: &Frame, out: &mut Nv12) {
        let (w, h) = (f.w & !1, f.h & !1);
        if (out.w, out.h) != (w, h) {
            *out = Nv12::new(w, h);
        }
        let (luma, chroma) = out.data.split_at_mut(w * h);
        let px = |x: usize, y: usize| -> [i32; 3] {
            let i = (y * f.w + x) * 4;
            [f.data[i] as i32, f.data[i + 1] as i32, f.data[i + 2] as i32]
        };
        luma.par_chunks_mut(w.max(1)).enumerate().with_min_len(ROWS).for_each(|(y, row)| {
            for (x, v) in row.iter_mut().enumerate() {
                *v = level(KY, px(x, y), 16);
            }
        });
        chroma.par_chunks_mut(w.max(1)).enumerate().with_min_len(ROWS / 2).for_each(|(y, row)| {
            for (x, uv) in row.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let mut sum = [2; 3];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let p = px(x * 2 + dx, y * 2 + dy);
                    sum.iter_mut().zip(p).for_each(|(s, v)| *s += v);
                }
                let mean = sum.map(|s| s >> 2);
                uv[0] = level(KU, mean, 128);
                uv[1] = level(KV, mean, 128);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn convert(rgb: [u8; 3]) -> (u8, u8, u8) {
        let f = Frame::solid(2, 2, rgb);
        let mut n = Nv12::new(2, 2);
        Nv12::from_rgba(&f, &mut n);
        (n.data[0], n.data[4], n.data[5])
    }

    #[test]
    fn known_colours_land_on_the_video_levels() {
        assert_eq!(convert([0, 0, 0]), (16, 128, 128));
        assert_eq!(convert([255, 255, 255]), (235, 128, 128));
        // BT.709 limited: red is 63, 102, 240 and blue 32, 240, 118.
        let near = |got: (u8, u8, u8), want: (i32, i32, i32)| {
            (got.0 as i32 - want.0).abs() <= 1
                && (got.1 as i32 - want.1).abs() <= 1
                && (got.2 as i32 - want.2).abs() <= 1
        };
        assert!(near(convert([255, 0, 0]), (63, 102, 240)), "{:?}", convert([255, 0, 0]));
        assert!(near(convert([0, 255, 0]), (173, 42, 26)), "{:?}", convert([0, 255, 0]));
        assert!(near(convert([0, 0, 255]), (32, 240, 118)), "{:?}", convert([0, 0, 255]));
    }

    /// What an input does to a picture an output made: RGBA to NV12 (the
    /// encoders' side) and back (the inputs'), for flat colours the way a
    /// test card has them, black and white, and 75% bars among them.
    #[test]
    fn a_colour_comes_back_within_one_level_of_where_it_started() {
        let bars = [
            [0, 0, 0],
            [255, 255, 255],
            [191, 191, 191],
            [191, 191, 0],
            [0, 191, 191],
            [0, 191, 0],
            [191, 0, 191],
            [191, 0, 0],
            [0, 0, 191],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [128, 64, 200],
        ];
        for rgb in bars {
            let f = Frame::solid(8, 8, rgb);
            let mut n = Nv12::new(8, 8);
            Nv12::from_rgba(&f, &mut n);
            let mut back = Frame::new(8, 8);
            n.to_rgba(&mut back);
            for p in back.data.as_chunks::<4>().0 {
                let worst = (0..3).map(|c| (p[c] as i32 - rgb[c] as i32).abs()).max().unwrap();
                assert!(worst <= 1, "{rgb:?} came back as {p:?}");
                assert_eq!(p[3], 255);
            }
        }
    }

    #[test]
    fn video_black_and_white_are_black_and_white() {
        let mut n = Nv12::new(2, 2);
        let mut f = Frame::new(2, 2);
        n.data.fill(128);
        n.data[..4].fill(16);
        n.to_rgba(&mut f);
        assert_eq!(&f.data[..4], &[0, 0, 0, 255]);
        n.data[..4].fill(235);
        n.to_rgba(&mut f);
        assert_eq!(&f.data[..4], &[255, 255, 255, 255]);
        // Below black and above white are cut, not wrapped.
        n.data[..4].fill(0);
        n.to_rgba(&mut f);
        assert_eq!(&f.data[..3], &[0, 0, 0]);
        n.data[..4].fill(255);
        n.to_rgba(&mut f);
        assert_eq!(&f.data[..3], &[255, 255, 255]);
    }

    #[test]
    fn standard_definition_means_other_colours_than_high() {
        // Video red of BT.601 (Y 81, U 90, V 240) is not red in BT.709.
        let mut n = Nv12::new(2, 2);
        n.data[..4].fill(81);
        n.data[4] = 90;
        n.data[5] = 240;
        let mut f = Frame::new(2, 2);
        n.matrix = Matrix::Bt601;
        n.to_rgba(&mut f);
        assert!(f.data[0] >= 253 && f.data[1] <= 2 && f.data[2] <= 2, "{:?}", &f.data[..3]);
        n.matrix = Matrix::Bt709;
        n.to_rgba(&mut f);
        assert!(f.data[1] > 10, "{:?}: read as 709 it is not pure red", &f.data[..3]);
    }

    #[test]
    fn the_matrix_is_read_from_the_log_or_follows_the_size() {
        let at = |line: &str| Matrix::from_stream_line(line);
        let hd = "  Stream #0:0[0x1](und): Video: h264 (Constrained Baseline) (avc1 / 0x31637661), \
                  yuv420p(tv, bt709/unknown/unknown, progressive), 1920x1080 [SAR 1:1 DAR 16:9], 50 fps";
        let sd = "  Stream #0:0: Video: h264 (High), yuv420p(tv, bt470bg/bt470bg/smpte170m, progressive), \
                  720x576 [SAR 1:1 DAR 5:4], 25 fps";
        assert_eq!(at(hd), Some(Matrix::Bt709));
        assert_eq!(at(sd), Some(Matrix::Bt601));
        // Not said: the size decides, which is what a studio expects.
        assert_eq!(
            at("Stream #0:0: Video: h264 (High), yuv420p(progressive), 720x576 [SAR 1:1], 25 fps"),
            Some(Matrix::Bt601)
        );
        assert_eq!(
            at("Stream #0:0: Video: h264 (High), yuv420p(tv, progressive), 1920x1080, 25 fps"),
            Some(Matrix::Bt709)
        );
        // RGB is made YUV by the scaler in BT.601, at any size.
        assert_eq!(at("Stream #0:0: Video: bmp, bgra, 1920x1080, 30 fps"), Some(Matrix::Bt601));
        assert_eq!(
            at("Stream #0:0: Video: rawvideo (BGRA / 0x41524742), bgr0, 2560x1440, 30 fps"),
            Some(Matrix::Bt601)
        );
        // A camera's raw pictures say nothing but their size.
        assert_eq!(
            at("Stream #0:0: Video: rawvideo (YUY2 / 0x32595559), yuyv422, 640x480, 147456 kb/s, 30 fps"),
            Some(Matrix::Bt601)
        );
        assert_eq!(
            at(
                "Stream #0:0: Video: mjpeg (Baseline), yuvj422p(pc, bt470bg/unknown/unknown), 1280x720, 30 fps"
            ),
            Some(Matrix::Bt601),
            "named beats the size"
        );
        assert_eq!(at("  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo"), None);
        assert_eq!(at("Duration: 00:00:10.00, start: 0.000000, bitrate: 3317 kb/s"), None);
    }

    /// Real ffmpeg: a clip made for standard definition (BT.601, limited
    /// range) goes through the chain an input uses, and lands on the colour
    /// it was made from. Skipped without ffmpeg.
    #[test]
    fn a_standard_definition_source_lands_on_its_colour() {
        use std::process::{Command, Stdio};
        let ffmpeg = |args: &[&str]| {
            let mut c = Command::new(crate::ffmpeg::program("ffmpeg"));
            c.args(["-hide_banner", "-nostats"]).args(args).stdin(Stdio::null());
            c
        };
        if ffmpeg(&["-version"]).output().is_err() {
            eprintln!("test sauté : pas de ffmpeg");
            return;
        }
        let dir = std::env::temp_dir().join(format!("livecraft-sd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sd = |name: &str, matrix: &str, tag: &str| {
            let file = dir.join(name).to_string_lossy().into_owned();
            let made = ffmpeg(&[
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=0xBF4020:s=720x576:r=25:d=1",
                "-vf",
                &format!("format=rgb24,scale=out_color_matrix={matrix}:out_range=tv,format=yuv420p"),
                "-colorspace",
                tag,
                "-color_primaries",
                tag,
                "-color_range",
                "tv",
                "-c:v",
                "libx264",
                "-crf",
                "0",
                &file,
            ])
            .output()
            .unwrap();
            assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
            file
        };
        let clips = [
            // The same colour made in each matrix, tagged as it was made.
            (sd("sd.mp4", "bt601", "bt470bg"), Matrix::Bt601),
            (sd("hd.mp4", "bt709", "bt709"), Matrix::Bt709),
        ];
        for (file, matrix) in clips {
            let chain = crate::sources::fit_filter(720, 576, 25, crate::sources::Pipe::Nv12);
            let out = ffmpeg(&[
                "-i",
                &file,
                "-vf",
                &chain,
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "nv12",
                "pipe:1",
            ])
            .output()
            .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let log = String::from_utf8_lossy(&out.stderr).into_owned();
            let said =
                log.lines().take_while(|l| !l.starts_with("Output #")).find_map(Matrix::from_stream_line);
            assert_eq!(said, Some(matrix), "{log}");
            let mut n = Nv12::new(720, 576);
            assert_eq!(out.stdout.len(), n.data.len(), "{log}");
            n.data.copy_from_slice(&out.stdout);
            n.matrix = said.unwrap();
            let mut f = Frame::new(720, 576);
            n.to_rgba(&mut f);
            let at = (288 * 720 + 360) * 4;
            for (got, want) in f.data[at..at + 3].iter().zip([0xBF, 0x40, 0x20]) {
                assert!((*got as i32 - want).abs() <= 3, "{:?} for {matrix:?}", &f.data[at..at + 3]);
            }
            // The wrong matrix would be seen: the point of reading the log.
            n.matrix = if matrix == Matrix::Bt601 { Matrix::Bt709 } else { Matrix::Bt601 };
            n.to_rgba(&mut f);
            let off =
                f.data[at..at + 3].iter().zip([0xBF, 0x40, 0x20]).map(|(g, w)| (*g as i32 - w).abs()).max();
            assert!(off.unwrap() > 6, "{matrix:?} read in the other matrix looks the same");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The row by row conversion is the pixel by pixel one, at the edges too.
    #[test]
    fn the_quick_conversion_gives_what_the_plain_one_does() {
        let mut seed = 99u32;
        for (w, h, matrix) in
            [(2, 2, Matrix::Bt709), (6, 4, Matrix::Bt601), (50, 30, Matrix::Bt709), (96, 54, Matrix::Bt601)]
        {
            let mut n = Nv12::new(w, h);
            n.matrix = matrix;
            // Whole for the small ones, padding around for the rest.
            if w > 4 && h >= 4 {
                n.fit = [2, 2, w - 2, h - 2];
            }
            for v in n.data.iter_mut() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                *v = (seed >> 24) as u8;
            }
            let mut quick = Frame::new(w, h);
            n.to_rgba(&mut quick);
            let k = matrix.factors();
            for y in 0..h {
                for x in 0..w {
                    let want = n.rgba_at(x, y, &k);
                    assert_eq!(&quick.data[(y * w + x) * 4..][..4], &want, "{w}x{h} at {x},{y}");
                }
            }
        }
    }

    /// Where ffmpeg really puts a source (sizes measured with the same
    /// `scale` filter as `fit_scale`): bars at the sides, above and below,
    /// sides to even numbers, offsets even.
    #[test]
    fn the_fitted_rectangle_is_where_ffmpeg_puts_the_picture() {
        assert_eq!(fitted(480, 360, 640, 360), [80, 0, 560, 360]);
        assert_eq!(fitted(480, 360, 1920, 1080), [240, 0, 1680, 1080]);
        assert_eq!(fitted(720, 576, 640, 360), [94, 0, 544, 360]);
        assert_eq!(fitted(1920, 800, 640, 360), [0, 46, 640, 312]);
        assert_eq!(fitted(1000, 563, 1920, 1080), [0, 0, 1918, 1080]);
        assert_eq!(fitted(641, 359, 640, 360), [0, 0, 640, 358]);
        assert_eq!(fitted(100, 333, 640, 360), [266, 0, 374, 360]);
        assert_eq!(fitted(1920, 1080, 1920, 1080), [0, 0, 1920, 1080]);
        assert_eq!(fitted(3840, 2160, 1920, 1080), [0, 0, 1920, 1080]);
        assert_eq!(fitted(0, 0, 640, 360), [0, 0, 640, 360], "unknown: all of it");
    }

    #[test]
    fn padding_is_clear_and_the_picture_opaque() {
        let mut n = Nv12::new(8, 4);
        n.data[..32].fill(100);
        n.data[32..].fill(128);
        n.fit = [2, 0, 6, 4];
        let mut f = Frame::new(8, 4);
        n.to_rgba(&mut f);
        for x in 0..8 {
            let p = &f.data[x * 4..x * 4 + 4];
            if (2..6).contains(&x) {
                assert_eq!(p[3], 255);
                assert!(p[0] > 0);
            } else {
                assert_eq!(p, &[0, 0, 0, 0], "column {x}");
            }
        }
    }

    #[test]
    fn the_size_has_whole_chroma_blocks() {
        let mut n = Nv12::new(0, 0);
        Nv12::from_rgba(&Frame::solid(5, 3, [9, 9, 9]), &mut n);
        assert_eq!((n.w, n.h, n.data.len()), (4, 2, 12));
    }
}

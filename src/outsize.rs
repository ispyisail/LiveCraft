//! An output's own size and frame rate. Each output may be smaller than the
//! project and may take every second or third picture of it; this module holds
//! the sums, and the scaling the processor does when the card does not.
//!
//! The card scales as it makes NV12 (`fs_luma`, `fs_chroma` in `gpu.wgsl`) with
//! the same area average as `scale` here, so the two give the same picture.

use crate::frame::{Frame, ROWS};
use rayon::prelude::*;

/// The heights offered, taller first. The width keeps the project's shape.
pub const HEIGHTS: [usize; 7] = [2160, 1440, 1080, 720, 540, 480, 360];

/// The divisions of the project's rate offered: every picture, every second,
/// every third.
pub const DIVISORS: [u32; 3] = [1, 2, 3];

/// The setting for a height, as saved: "720p".
pub fn setting(height: usize) -> String {
    format!("{height}p")
}

fn height_of(setting: &str) -> Option<usize> {
    let h: usize = setting.trim().trim_end_matches(['p', 'P']).parse().ok()?;
    // Even, so that chroma has whole blocks.
    (h >= 2).then_some(h & !1)
}

/// The size of an output: `""`, or a size not understood, is the project's;
/// else the height asked for and the width the project's shape gives it, to a
/// multiple of 4 as the card packs rows in whole texels.
pub fn size_for(project: (usize, usize), setting: &str) -> (usize, usize) {
    let (pw, ph) = project;
    let Some(h) = height_of(setting).filter(|h| *h < ph) else { return project };
    let w = (h * pw + ph / 2) / ph;
    (((w + 2) / 4 * 4).max(4), h)
}

/// How many pictures of the project go by for each picture of an output:
/// `divisor` when it divides the project's rate into a whole one, else 1.
pub fn every(project_fps: u32, divisor: u32) -> u32 {
    if divisor > 1 && project_fps.is_multiple_of(divisor) && project_fps / divisor >= 1 { divisor } else { 1 }
}

/// What an output is made as: its size, its rate, and every how many
/// pictures of the project it takes one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Format {
    pub w: usize,
    pub h: usize,
    pub fps: u32,
    pub every: u32,
}

impl Format {
    pub fn of(project: (usize, usize, u32), size: &str, divisor: u32) -> Format {
        let (w, h) = size_for((project.0, project.1), size);
        let every = every(project.2, divisor);
        Format { w, h, fps: project.2 / every, every }
    }
}

/// Where each output pixel's `src / dst` source pixels lie on one axis: the
/// first, and the weights, fractional at the edges, adding up to 1. Kept flat:
/// the weights of pixel `d` are `weights[ends[d]..ends[d + 1]]`.
struct Taps {
    first: Vec<usize>,
    ends: Vec<usize>,
    weights: Vec<f32>,
}

impl Taps {
    fn new(src: usize, dst: usize) -> Taps {
        let r = src as f32 / dst as f32;
        let mut taps = Taps { first: Vec::with_capacity(dst), ends: vec![0], weights: Vec::new() };
        for d in 0..dst {
            let (a, b) = (d as f32 * r, (d + 1) as f32 * r);
            let first = (a.floor() as usize).min(src - 1);
            let last = (b.ceil() as usize).clamp(first + 1, src);
            taps.first.push(first);
            taps.weights
                .extend((first..last).map(|i| (((i + 1) as f32).min(b) - (i as f32).max(a)).max(0.0) / r));
            taps.ends.push(taps.weights.len());
        }
        taps
    }

    fn at(&self, d: usize) -> (usize, &[f32]) {
        (self.first[d], &self.weights[self.ends[d]..self.ends[d + 1]])
    }
}

/// The taps for a change of length from `src` to `dst`, made once for each
/// pair: a picture is scaled again every tick at the same sizes, and the
/// weights would otherwise be made and thrown away each time.
fn taps(src: usize, dst: usize) -> std::sync::Arc<Taps> {
    use std::sync::{Arc, Mutex};
    // A project's size, and a few outputs' sizes, on two axes.
    const KEPT: usize = 16;
    static MADE: Mutex<Vec<((usize, usize), Arc<Taps>)>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, t)) = made.iter().find(|(k, _)| *k == (src, dst)) {
        return t.clone();
    }
    let t = Arc::new(Taps::new(src, dst));
    if made.len() >= KEPT {
        made.remove(0);
    }
    made.push(((src, dst), t.clone()));
    t
}

/// The picture at another size: each new pixel is the mean of the area of the
/// old one it covers, edges weighed by how much they cover. Smaller pictures
/// do not alias, as they do from a bilinear sample of two pixels at 4K to 720p.
/// A picture made larger is blocky: only a mean is done, no smoothing.
pub fn scale(f: &Frame, w: usize, h: usize) -> Frame {
    if (f.w, f.h) == (w, h) {
        return f.clone();
    }
    let mut out = Frame::for_overwrite(w, h);
    if f.w == 0 || f.h == 0 || w == 0 || h == 0 {
        out.data.fill(0);
        return out;
    }
    let (xs, ys) = (taps(f.w, w), taps(f.h, h));
    out.data.par_chunks_mut(w * 4).enumerate().with_min_len(ROWS / 4).for_each(|(y, row)| {
        let (first_row, wy) = ys.at(y);
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (first_col, wx) = xs.at(x);
            let mut acc = [0f32; 4];
            for (j, ky) in wy.iter().enumerate() {
                let at = ((first_row + j) * f.w + first_col) * 4;
                for (i, kx) in wx.iter().enumerate() {
                    let k = ky * kx;
                    let p = &f.data[at + i * 4..at + i * 4 + 4];
                    for c in 0..4 {
                        acc[c] += p[c] as f32 * k;
                    }
                }
            }
            for c in 0..4 {
                px[c] = (acc[c] + 0.5).floor().clamp(0.0, 255.0) as u8;
            }
        }
    });
    out
}

/// Collects the items that share a key, in the order the keys first appear.
pub fn group<K: PartialEq, T>(items: impl IntoIterator<Item = (K, T)>) -> Vec<(K, Vec<T>)> {
    let mut groups: Vec<(K, Vec<T>)> = Vec::new();
    for (key, item) in items {
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(item),
            None => groups.push((key, vec![item])),
        }
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heights_keep_the_projects_shape_in_whole_texels() {
        let hd = (1920, 1080);
        assert_eq!(size_for(hd, ""), hd);
        assert_eq!(size_for(hd, "1080p"), hd);
        // Never larger than the project: a saved size above it, as after the
        // project was made smaller, is the project's.
        assert_eq!(size_for(hd, "2160p"), hd);
        assert_eq!(size_for(hd, "1440p"), hd);
        assert_eq!(size_for((1280, 720), "1080p"), (1280, 720));
        assert_eq!(size_for((3840, 2160), "1440p"), (2560, 1440));
        assert_eq!(Format::of((1280, 720, 30), "1080p", 1), Format { w: 1280, h: 720, fps: 30, every: 1 });
        assert_eq!(size_for(hd, "720p"), (1280, 720));
        assert_eq!(size_for(hd, "540p"), (960, 540));
        assert_eq!(size_for(hd, "480p"), (852, 480));
        assert_eq!(size_for(hd, "360p"), (640, 360));
        assert_eq!(size_for(hd, "nonsense"), hd);
        // A vertical project keeps its shape: the height is still the height.
        assert_eq!(size_for((1080, 1920), "720p"), (404, 720));
        for h in HEIGHTS {
            let (w, h) = size_for(hd, &setting(h));
            assert!(crate::nv12::fits(w, h), "{w}x{h}");
        }
    }

    #[test]
    fn a_rate_is_the_projects_or_a_whole_division_of_it() {
        assert_eq!(every(50, 2), 2);
        assert_eq!(every(60, 3), 3);
        assert_eq!(every(30, 2), 2);
        // Never 50 to 60, never a half picture: 25 and 29 do not halve.
        assert_eq!(every(25, 2), 1);
        assert_eq!(every(29, 2), 1);
        assert_eq!(every(50, 0), 1);
        assert_eq!(every(50, 7), 1);
        let f = Format::of((1920, 1080, 50), "720p", 2);
        assert_eq!((f.w, f.h, f.fps, f.every), (1280, 720, 25, 2));
        assert_eq!(Format::of((1920, 1080, 50), "", 1), Format { w: 1920, h: 1080, fps: 50, every: 1 });
    }

    #[test]
    fn scaling_by_the_mean_keeps_flat_colour_and_averages_a_checkerboard() {
        let flat = scale(&Frame::solid(64, 36, [10, 200, 90]), 16, 9);
        assert!(flat.data.chunks(4).all(|p| p[..3] == [10, 200, 90]));
        // One-pixel checks of 0 and 254 become 127 at any ratio that is whole
        // or not: bilinear sampling of two pixels would show the check.
        let mut check = Frame::solid(60, 60, [0, 0, 0]);
        for y in 0..60 {
            for x in 0..60 {
                let v = if (x + y) % 2 == 0 { 254 } else { 0 };
                check.data[(y * 60 + x) * 4..][..3].fill(v);
            }
        }
        for (w, h) in [(30, 30), (20, 20), (24, 24), (40, 40)] {
            let s = scale(&check, w, h);
            let worst = s.data.chunks(4).map(|p| (p[0] as i32 - 127).abs()).max().unwrap();
            assert!(worst <= 22, "{w}x{h}: worst {worst}");
        }
        let s = scale(&check, 30, 30);
        assert!(s.data.chunks(4).all(|p| p[0] == 127), "a whole ratio averages exactly");
    }

    /// The weights are made once for a pair of lengths, and a picture scaled
    /// again comes out the same.
    #[test]
    fn the_weights_are_kept_for_the_next_picture() {
        let (a, b) = (taps(1920, 1280), taps(1920, 1280));
        assert!(std::sync::Arc::ptr_eq(&a, &b), "made once");
        for d in 0..1280 {
            let sum: f32 = a.at(d).1.iter().sum();
            assert!((sum - 1.0).abs() < 1e-4, "pixel {d} weighs {sum}");
        }
        let mut src = Frame::solid(96, 54, [0, 0, 0]);
        for (i, v) in src.data.iter_mut().enumerate() {
            *v = (i * 7 % 251) as u8;
        }
        let (first, again) = (scale(&src, 64, 36), scale(&src, 64, 36));
        assert_eq!(first.data, again.data);
    }

    #[test]
    fn grouping_keeps_first_seen_order() {
        let g = group([("a", 1), ("b", 2), ("a", 3)]);
        assert_eq!(g, vec![("a", vec![1, 3]), ("b", vec![2])]);
    }
}

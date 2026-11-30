//! Pictures as encoders take them from their pipe: 8 bit 4:2:0, a plane of
//! luma then one of interleaved blue and red differences, in the limited
//! range of video. A picture is a third of the bytes of RGBA, and ffmpeg does
//! not have to convert it.
//!
//! The matrix is BT.709, limited range: what the delivery outputs are tagged
//! as (see `BT709` in `output.rs`), so ffmpeg takes these pictures as they are.
//! The card does the same sums in `gpu.wgsl` (`fs_luma`, `fs_chroma`).

use crate::frame::{Frame, ROWS};
use rayon::prelude::*;

pub struct Nv12 {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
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

fn level(k: [i32; 3], [r, g, b]: [i32; 3], base: i32) -> u8 {
    // 255 steps of RGB are 219 (luma) or 224 (chroma) of video, in 1/256.
    ((k[0] * r + k[1] * g + k[2] * b + (base << 16) + (1 << 15)) >> 16).clamp(0, 255) as u8
}

impl Nv12 {
    pub fn new(w: usize, h: usize) -> Self {
        Self { w, h, data: vec![0; w * h + w * h / 2] }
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

    #[test]
    fn the_size_has_whole_chroma_blocks() {
        let mut n = Nv12::new(0, 0);
        Nv12::from_rgba(&Frame::solid(5, 3, [9, 9, 9]), &mut n);
        assert_eq!((n.w, n.h, n.data.len()), (4, 2, 12));
    }
}

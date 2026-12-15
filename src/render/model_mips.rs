//! Generate model texture levels in upload order. Each output pixel uses
//! exactly the same sample order on all worker counts and on the browser.
use std::sync::OnceLock;

use super::srgb_to_linear;

fn encode_srgb(value: f32) -> u8 {
    let encoded = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round() as u8
}

// A monotone transfer function gives the same byte throughout a bin when
// both endpoints round to that byte. Evaluate the original curve only in
// bins straddling a rounding boundary. Power-of-two indexing is exact.
const BINS: usize = 4096;
struct Srgb {
    decode: [f32; 256],
    encode: [u8; BINS + 1],
}

impl Srgb {
    fn get() -> &'static Self {
        static TABLE: OnceLock<Srgb> = OnceLock::new();
        TABLE.get_or_init(|| Self {
            decode: std::array::from_fn(|i| srgb_to_linear(i as u8)),
            encode: std::array::from_fn(|i| encode_srgb(i as f32 / BINS as f32)),
        })
    }

    fn byte(&self, value: f32) -> u8 {
        let index = ((value * BINS as f32) as usize).min(BINS - 1);
        if self.encode[index] == self.encode[index + 1] {
            self.encode[index]
        } else {
            encode_srgb(value)
        }
    }
}

/// Average in linear light, weighted by coverage. Replicate the edge for
/// a one-pixel axis and drop the last odd row/column as in the source filter.
fn downsample(src: &[u8], w: usize, h: usize, dst: &mut [u8], srgb: bool) {
    let row_bytes = (w / 2).max(1) * 4;
    let dx = if w > 1 { 4 } else { 0 };
    let table = srgb.then(Srgb::get);
    let row = |(y, out): (usize, &mut [u8])| {
        let top = 2 * y * w * 4;
        let bottom = top + if h > 1 { w * 4 } else { 0 };
        for (x, pixel) in out.chunks_exact_mut(4).enumerate() {
            let i = top + 8 * x;
            let j = bottom + 8 * x;
            let mut sum = [0.0; 3];
            let mut alpha = 0.0;
            for at in [i, i + dx, j, j + dx] {
                let a = f32::from(src[at + 3]) / 255.0;
                for (c, total) in sum.iter_mut().enumerate() {
                    let byte = src[at + c];
                    let value = match table {
                        Some(t) => t.decode[usize::from(byte)],
                        None => f32::from(byte) / 255.0,
                    };
                    *total += value * a;
                }
                alpha += a;
            }
            if alpha > 0.0 {
                for (c, total) in sum.iter().enumerate() {
                    let value = (total / alpha).clamp(0.0, 1.0);
                    pixel[c] = match table {
                        Some(t) => t.byte(value),
                        None => (value * 255.0).round() as u8,
                    };
                }
            } else {
                pixel[..3].fill(0);
            }
            pixel[3] = (alpha / 4.0 * 255.0).round() as u8;
        }
    };
    // Small levels cost less to finish locally. Don't block a browser's
    // main thread waiting on workers, even in a threaded wasm build.
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    if dst.len() >= 128 * 1024 {
        use rayon::prelude::*;
        dst.par_chunks_mut(row_bytes).enumerate().for_each(row);
        return;
    }
    dst.chunks_mut(row_bytes).enumerate().for_each(row);
}

/// Return the RGBA mip levels in one contiguous allocation. Each new
/// level reads directly from the preceding range of the upload buffer.
pub(super) fn mip_chain(width: u32, height: u32, rgba: &[u8], srgb: bool) -> (Vec<u8>, u32) {
    let (mut w, mut h) = (width.max(1) as usize, height.max(1) as usize);
    let levels = w.max(h).ilog2() + 1;
    let total = (0..levels)
        .map(|l| (w >> l).max(1) * (h >> l).max(1) * 4)
        .sum();
    let mut chain = Vec::with_capacity(total);
    chain.extend_from_slice(rgba);
    let mut start = 0;
    for _ in 1..levels {
        let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
        let offset = chain.len();
        chain.resize(offset + nw * nh * 4, 0);
        let (src, dst) = chain.split_at_mut(offset);
        downsample(&src[start..], w, h, dst, srgb);
        start = offset;
        (w, h) = (nw, nh);
    }
    (chain, levels)
}

#[cfg(all(test, tests_render_a_r))]
mod tests {
    use super::*;

    #[test]
    fn lookup_preserves_srgb_rounding() {
        let table = Srgb::get();
        for i in 0..=65536 {
            let x = i as f32 / 65536.0;
            assert_eq!(table.byte(x), encode_srgb(x));
        }
    }

    #[test]
    fn mip_chain_matches_scalar_filter_on_odd_thin_and_parallel_levels() {
        for (w, h) in [(1, 1), (1, 17), (23, 1), (5, 9), (513, 257)] {
            let pixels: Vec<_> = (0..w * h * 4)
                .map(|i: u32| i.wrapping_mul(2654435761).rotate_left(7) as u8)
                .collect();
            for srgb in [false, true] {
                let (chain, levels) = mip_chain(w, h, &pixels, srgb);
                let (mut w, mut h) = (w as usize, h as usize);
                let mut offset = 0;
                assert_eq!(levels, w.max(h).ilog2() + 1);
                assert_eq!(&chain[..pixels.len()], pixels);
                while w > 1 || h > 1 {
                    let next = offset + 4 * w * h;
                    for y in 0..(h / 2).max(1) {
                        for x in 0..(w / 2).max(1) {
                            let mut sums = [0.; 3];
                            let mut alpha = 0.;
                            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                                let index = offset
                                    + 4 * ((2 * y + dy).min(h - 1) * w + (2 * x + dx).min(w - 1));
                                let a = f32::from(chain[index + 3]) / 255.;
                                for c in 0..3 {
                                    let b = chain[index + c];
                                    sums[c] += a * if srgb {
                                        srgb_to_linear(b)
                                    } else {
                                        f32::from(b) / 255.
                                    };
                                }
                                alpha += a;
                            }
                            let at = next + 4 * (y * (w / 2).max(1) + x);
                            for c in 0..3 {
                                let v = if alpha == 0. {
                                    0.
                                } else {
                                    (sums[c] / alpha).clamp(0., 1.)
                                };
                                assert_eq!(
                                    chain[at + c],
                                    if srgb {
                                        encode_srgb(v)
                                    } else {
                                        (v * 255.).round() as u8
                                    }
                                );
                            }
                            assert_eq!(chain[at + 3], (alpha / 4. * 255.).round() as u8);
                        }
                    }
                    offset = next;
                    (w, h) = ((w / 2).max(1), (h / 2).max(1));
                }
                assert_eq!(chain.len(), offset + 4);
            }
        }
    }
}

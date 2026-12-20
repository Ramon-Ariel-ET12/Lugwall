//! Memory-bounded cover-fit scaling for the CPU backend.
//!
//! The image crate's generic `imageops::resize` materializes a full-size
//! `Rgba32FImage` intermediate (`width * height * 16` bytes: ~132 MiB for a 4K
//! frame) and requires an owned copy of the source. The engine needs exactly
//! the same separable Lanczos3 / Triangle arithmetic for CPU/GPU parity, so
//! this module implements that arithmetic as a streaming row resampler: only
//! the output buffer, one horizontally sampled row of `f32` pixels and the
//! small tap tables are allocated. The math follows `image` 0.25's
//! `sample.rs` exactly (same f32 weights, normalization, sample bounds and
//! rounding) so existing GPU parity tolerances and pixels are preserved.

use lugwall_core::checked_frame_bytes;

/// Pixel format expected by the engine: B,G,R,A bytes. Channel order is
/// irrelevant to the separable filter because channels are sampled
/// independently, but the layout is kept explicit.
const BYTES_PER_PIXEL: usize = 4;

#[derive(Clone, Copy)]
enum Filter {
    Triangle,
    Lanczos3,
}

impl Filter {
    fn support(self) -> f32 {
        match self {
            Self::Triangle => 1.0,
            Self::Lanczos3 => 3.0,
        }
    }

    fn kernel(self, x: f32) -> f32 {
        match self {
            Self::Triangle => {
                let a = x.abs();
                if a < 1.0 {
                    1.0 - a
                } else {
                    0.0
                }
            }
            Self::Lanczos3 => {
                if x.abs() < 3.0 {
                    sinc(x) * sinc(x / 3.0)
                } else {
                    0.0
                }
            }
        }
    }
}

fn sinc(t: f32) -> f32 {
    let a = t * std::f32::consts::PI;
    if t == 0.0 {
        1.0
    } else {
        a.sin() / a
    }
}

/// Flat tap table: one slice of `(source_index, normalized_weight)` per
/// destination coordinate. Avoids one heap allocation per output row/column.
struct Taps {
    offsets: Vec<usize>,
    entries: Vec<(u32, f32)>,
}

impl Taps {
    fn new(len_src: u32, len_dst: u32, filter: Filter) -> Self {
        let mut offsets = Vec::with_capacity(len_dst as usize + 1);
        let mut entries = Vec::new();
        offsets.push(0);
        let ratio = len_src as f32 / len_dst as f32;
        let sratio = if ratio < 1.0 { 1.0 } else { ratio };
        let support = filter.support() * sratio;
        for out in 0..len_dst {
            let input = (out as f32 + 0.5) * ratio;
            let left = ((input - support).floor() as i64).clamp(0, i64::from(len_src) - 1) as u32;
            let right = ((input + support).ceil() as i64)
                .clamp(i64::from(left) + 1, i64::from(len_src)) as u32;
            let input = input - 0.5;
            let mut sum = 0.0f32;
            let start = entries.len();
            for i in left..right {
                let w = filter.kernel((i as f32 - input) / sratio);
                entries.push((i, w));
                sum += w;
            }
            for entry in &mut entries[start..] {
                entry.1 /= sum;
            }
            offsets.push(entries.len());
        }
        Self { offsets, entries }
    }

    fn get(&self, index: usize) -> &[(u32, f32)] {
        &self.entries[self.offsets[index]..self.offsets[index + 1]]
    }
}

/// Scale `src` to fill `dst_w`×`dst_h` exactly (cover): resize so the smaller
/// ratio covers, then center-crop. Returns BGRA bytes or an empty vector for
/// an invalid request size/source buffer.
pub fn cover_fit_bgra(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let Ok(out_bytes) = checked_frame_bytes(dst_w, dst_h) else {
        return Vec::new();
    };
    if src_w == 0 || src_h == 0 {
        return vec![0; out_bytes];
    }
    let Some(src_bytes) = checked_frame_bytes(src_w, src_h).ok() else {
        return Vec::new();
    };
    if src.len() != src_bytes {
        return Vec::new();
    }
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }

    // Same crop rectangle and filter choice as the historical image-crate
    // implementation and the GPU shader.
    let scale = (dst_w as f64 / src_w as f64).max(dst_h as f64 / src_h as f64);
    let crop_w = ((dst_w as f64 / scale).round() as u32).clamp(1, src_w);
    let crop_h = ((dst_h as f64 / scale).round() as u32).clamp(1, src_h);
    let x0 = (src_w - crop_w) / 2;
    let y0 = (src_h - crop_h) / 2;
    let filter = if dst_w >= src_w || dst_h >= src_h {
        Filter::Lanczos3
    } else {
        Filter::Triangle
    };
    let vertical = Taps::new(crop_h, dst_h, filter);
    let horizontal = Taps::new(crop_w, dst_w, filter);

    let src_stride = src_w as usize;
    let crop_w = crop_w as usize;
    let x0 = x0 as usize;
    let y0 = y0 as usize;
    let dst_w_usize = dst_w as usize;
    let dst_h_usize = dst_h as usize;
    let row_bytes = dst_w_usize * BYTES_PER_PIXEL;
    let mut out = vec![0u8; out_bytes];
    let mut mid = vec![[0.0f32; BYTES_PER_PIXEL]; crop_w];

    for out_y in 0..dst_h_usize {
        let taps_y = vertical.get(out_y);
        for (out_x, slot) in mid.iter_mut().enumerate() {
            let mut t = [0.0f32; BYTES_PER_PIXEL];
            let sx = x0 + out_x;
            for &(i, w) in taps_y {
                let sy = y0 + i as usize;
                let px = (sy * src_stride + sx) * BYTES_PER_PIXEL;
                let p = &src[px..px + BYTES_PER_PIXEL];
                t[0] += f32::from(p[0]) * w;
                t[1] += f32::from(p[1]) * w;
                t[2] += f32::from(p[2]) * w;
                t[3] += f32::from(p[3]) * w;
            }
            *slot = t;
        }
        let out_row = &mut out[out_y * row_bytes..(out_y + 1) * row_bytes];
        for out_x in 0..dst_w_usize {
            let taps_x = horizontal.get(out_x);
            let mut t = [0.0f32; BYTES_PER_PIXEL];
            for &(i, w) in taps_x {
                let p = mid[i as usize];
                t[0] += p[0] * w;
                t[1] += p[1] * w;
                t[2] += p[2] * w;
                t[3] += p[3] * w;
            }
            let dst = &mut out_row[out_x * BYTES_PER_PIXEL..(out_x + 1) * BYTES_PER_PIXEL];
            for c in 0..BYTES_PER_PIXEL {
                dst[c] = t[c].clamp(0.0, 255.0).round() as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixels(w: u32, h: u32) -> Vec<u8> {
        (0..(w * h * 4) as usize)
            .map(|i| ((i * 37 + (i / 4) * 11) % 256) as u8)
            .collect()
    }

    fn reference(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
        let scale = (dw as f64 / sw as f64).max(dh as f64 / sh as f64);
        let cw = ((dw as f64 / scale).round() as u32).clamp(1, sw);
        let ch = ((dh as f64 / scale).round() as u32).clamp(1, sh);
        let x = (sw - cw) / 2;
        let y = (sh - ch) / 2;
        let img = image::RgbaImage::from_raw(sw, sh, src.to_vec()).unwrap();
        let cropped = image::imageops::crop_imm(&img, x, y, cw, ch);
        let filter = if dw >= sw || dh >= sh {
            image::imageops::FilterType::Lanczos3
        } else {
            image::imageops::FilterType::Triangle
        };
        image::imageops::resize(&*cropped, dw, dh, filter).into_raw()
    }

    #[test]
    fn streaming_matches_image_crate_reference_exactly() {
        let cases = [
            (7, 5, 7, 5, "identity"),
            (7, 5, 3, 3, "downscale"),
            (7, 5, 14, 10, "upscale"),
            (9, 4, 5, 7, "mixed"),
            (11, 6, 4, 4, "crop-downscale"),
            (3, 2, 8, 9, "crop-upscale"),
            (17, 9, 13, 11, "odd"),
        ];
        for (sw, sh, dw, dh, label) in cases {
            let src = pixels(sw, sh);
            let got = cover_fit_bgra(&src, sw, sh, dw, dh);
            let expected = reference(&src, sw, sh, dw, dh);
            assert_eq!(got, expected, "{label} {sw}x{sh} -> {dw}x{dh}");
        }
    }

    #[test]
    fn streaming_validates_inputs() {
        let src = vec![128u8; 8 * 6 * 4];
        assert_eq!(cover_fit_bgra(&src, 8, 6, 8, 6).len(), 8 * 6 * 4);
        assert_eq!(cover_fit_bgra(&src, 8, 6, 4, 3).len(), 4 * 3 * 4);
        assert!(cover_fit_bgra(&src, 8, 6, 0, 3).is_empty());
        let mut short = src.clone();
        short.pop();
        assert!(cover_fit_bgra(&short, 8, 6, 4, 3).is_empty());
        assert_eq!(cover_fit_bgra(&[], 0, 6, 4, 3).len(), 4 * 3 * 4);
    }

    #[test]
    fn cover_fit_handles_identity_crop_and_invalid_sizes() {
        let src = vec![128u8; 8 * 6 * 4];
        assert_eq!(cover_fit_bgra(&src, 8, 6, 8, 6).len(), 8 * 6 * 4);
        assert_eq!(cover_fit_bgra(&src, 8, 6, 4, 3).len(), 4 * 3 * 4);
        assert_eq!(cover_fit_bgra(&src, 8, 6, 0, 3).len(), 0);
        let mut short = src.clone();
        short.pop();
        assert!(cover_fit_bgra(&short, 8, 6, 4, 3).is_empty());
    }
}

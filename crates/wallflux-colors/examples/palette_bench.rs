//! Color-engine benchmark: palette extraction on CPU.
//!
//! Palette extraction has no GPU path by design: the expensive part is image
//! decoding (still CPU) and the color work runs on a 160 px thumbnail
//! (`extract::sample_bytes`). Both the CPU and GPU wallpaper backends call this
//! identical code, so palette results are bit-for-bit identical across
//! backends. The companion `graphics_bench` measures the GPU transfer/readback
//! overhead on a 160x90 thumbnail, which is larger than the `pick_source()` time
//! reported here.
//!
//! ```text
//! cargo run --release -p wallflux-colors --example palette_bench
//! ```

use std::hint::black_box;
use std::time::Instant;

use wallflux_colors::{pick_source, sample_bytes};

fn pattern(w: u32, h: u32, seed: u32) -> Vec<u8> {
    // Photo-like deterministic gradient with structured detail and mild noise
    // so PNG/JPEG decode costs resemble real wallpapers.
    let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut state = seed ^ 0x9e37_79b9;
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (state >> 24) as u8;
            let r =
                ((x * 255 / w.max(1)) / 2) as u8 + (((x / 13 + y / 17 + seed) * 23) as u8 & 127);
            let g = ((y * 255 / h.max(1)) / 2) as u8 + ((((x ^ y) / 7 + seed) * 11) as u8 & 127);
            let b = (((x + y) * 255 / (w + h).max(1)) as u8 / 2)
                + ((((x * y / 31) + seed) * 7) as u8 & 127);
            out[i] = r.wrapping_add(noise & 15);
            out[i + 1] = g.wrapping_add(noise & 15);
            out[i + 2] = b.wrapping_add(noise & 15);
            out[i + 3] = 255;
        }
    }
    out
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() {
    let warmup = 2usize;
    let iterations = 7usize;
    let sizes = [(320u32, 180u32), (1280, 720), (1920, 1080), (3840, 2160)];
    println!("wallflux palette extraction benchmark (CPU-only by design)");
    println!("warmup={warmup} iterations={iterations}");
    println!(
        "{:<11} {:<5} {:>12} {:>12} {:>13} {:>13}",
        "resolution", "fmt", "sample_med", "sample_p95", "pick_med", "pick_p95"
    );
    for (w, h) in sizes {
        let img = image::RgbaImage::from_raw(w, h, pattern(w, h, 7)).unwrap();
        let dynamic = image::DynamicImage::ImageRgba8(img);
        let mut png = Vec::new();
        dynamic
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let mut jpeg = Vec::new();
        dynamic
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        for (label, bytes) in [("png", &png), ("jpeg", &jpeg)] {
            let mut sample_ms = Vec::new();
            for iteration in 0..(warmup + iterations) {
                let start = Instant::now();
                let sample = sample_bytes(bytes, "fixture").unwrap();
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                black_box(sample.pixels.len());
                if iteration >= warmup {
                    sample_ms.push(elapsed);
                }
            }
            let sample = sample_bytes(bytes, "fixture").unwrap();
            let mut pick_ms = Vec::new();
            for iteration in 0..(warmup + iterations * 10) {
                let start = Instant::now();
                black_box(pick_source(&sample));
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                if iteration >= warmup {
                    pick_ms.push(elapsed);
                }
            }
            sample_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            pick_ms.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "{:<11} {:<5} {:>9.3}ms {:>9.3}ms {:>10.4}ms {:>10.4}ms",
                format!("{w}x{h}"),
                label,
                percentile(&sample_ms, 0.5),
                percentile(&sample_ms, 0.95),
                percentile(&pick_ms, 0.5),
                percentile(&pick_ms, 0.95)
            );
        }
    }
    println!();
    println!("sample_* includes image decode + 160 px thumbnail + opaque pixel collection; pick_* is the bucketed source-color selection over that thumbnail. Full palette generation, schemes, JSON export and caching are built on this stage. Both CPU and GPU wallpaper backends share this identical CPU code, so palette output is identical; see graphics_bench for the GPU transfer/readback overhead.");
}

#![cfg(feature = "gpu")]

use lugwall_wallpaper::decode::Decoded;
use lugwall_wallpaper::gpu_render::GpuRenderer;
use lugwall_wallpaper::render::{CpuRenderer, FrameRenderer};
use lugwall_wallpaper::transition::{Direction, Easing, Effect, Transition as CpuTransition};

struct Metrics {
    mae: f64,
    max: u8,
    psnr: f64,
    differing: usize,
}

fn metrics(a: &[u8], b: &[u8]) -> Metrics {
    assert_eq!(a.len(), b.len());
    let mut sum = 0u64;
    let mut max = 0u8;
    let mut differing = 0usize;
    for i in 0..a.len() / 4 {
        let mut pixel_diff = false;
        for c in 0..4 {
            let d = a[i * 4 + c].abs_diff(b[i * 4 + c]);
            sum += d as u64;
            max = max.max(d);
            if d > 0 {
                pixel_diff = true;
            }
        }
        if pixel_diff {
            differing += 1;
        }
    }
    let mae = sum as f64 / a.len() as f64;
    let mut sq = 0f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let d = *x as f64 - *y as f64;
        sq += d * d;
    }
    let mse = sq / a.len() as f64;
    let psnr = if mse == 0.0 {
        f64::INFINITY
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    };
    Metrics {
        mae,
        max,
        psnr,
        differing,
    }
}

fn pattern(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            out[i] = ((fx * 255.0).round() as u32).wrapping_add((seed * 7) & 255) as u8;
            out[i + 1] = ((fy * 255.0).round() as u32).wrapping_add((seed * 13) & 255) as u8;
            out[i + 2] = (((x / 7 + y / 5 + seed) * 17) & 255) as u8;
            out[i + 3] = 255;
        }
    }
    out
}

fn decoded(w: u32, h: u32, seed: u32) -> Decoded {
    Decoded {
        width: w,
        height: h,
        rgba: pattern(w, h, seed),
    }
}

fn gpu_or_skip() -> Option<lugwall_gpu::Gpu> {
    match lugwall_gpu::Gpu::new() {
        Ok(gpu) => Some(gpu),
        Err(e) => {
            eprintln!("no hardware GPU, skipping: {e}");
            None
        }
    }
}

#[test]
fn scaling_metrics_cpu_vs_gpu() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    let cpu = CpuRenderer;
    for (sw, sh, dw, dh, label) in [
        (320, 180, 640, 360, "upscale-lanczos"),
        (1920, 1080, 640, 360, "downscale-triangle"),
        (640, 360, 320, 180, "downscale-2x"),
        (600, 200, 320, 180, "crop-wide"),
        (200, 600, 320, 180, "crop-tall"),
        (320, 180, 320, 180, "identity"),
        (333, 187, 521, 293, "odd"),
    ] {
        let src = decoded(sw, sh, 3);
        let cpu_frame = cpu.cover_fit(&src, dw, dh).unwrap();
        let cpu_bytes = cpu_frame.as_cpu().unwrap();
        let gpu_frame = renderer.cover_fit(&src, dw, dh).unwrap();
        let gpu_bytes = renderer.frame_bytes(&gpu_frame).unwrap();
        let m = metrics(cpu_bytes, &gpu_bytes);
        println!(
            "scale {label:22} {sw}x{sh}->{dw}x{dh}: mae={:.4} max={} psnr={:.2} differing={}/{}",
            m.mae,
            m.max,
            m.psnr,
            m.differing,
            dw * dh
        );
        // Documented tolerance: resampling differs only by rounding in the
        // last 8-bit output (Lanczos/Triangle accumulate in f32 on both
        // backends), so a one-level difference is expected and bounded.
        assert!(m.max <= 1, "scaling max diff {} for {label}", m.max);
        assert!(m.mae < 0.5, "scaling MAE {:.4} for {label}", m.mae);
        assert!(m.psnr > 50.0, "scaling PSNR {:.2} for {label}", m.psnr);
    }
}

#[test]
fn transition_metrics_cpu_vs_gpu() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    let (w, h) = (320, 180);
    let old = pattern(w, h, 11);
    let new = pattern(w, h, 97);
    let old_dec = Decoded {
        width: w,
        height: h,
        rgba: old.clone(),
    };
    let new_dec = Decoded {
        width: w,
        height: h,
        rgba: new.clone(),
    };
    let old_gpu = renderer.cover_fit(&old_dec, w, h).unwrap();
    let new_gpu = renderer.cover_fit(&new_dec, w, h).unwrap();
    for effect in [
        Effect::Slide,
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Wipe,
        Effect::Circle,
        Effect::Split,
        Effect::Cut,
    ] {
        for direction in [Direction::Forward, Direction::Backward, Direction::Flat] {
            let mut cpu_tr =
                CpuTransition::new(&old, &new, w, h, effect, direction, Easing::EaseOut);
            let mut gpu_tr = renderer
                .transition(&old_gpu, &new_gpu, w, h, effect, direction, Easing::EaseOut)
                .unwrap();
            cpu_tr.prepare();
            gpu_tr.prepare().unwrap();
            let mut worst_mae = 0.0f64;
            let mut worst_max = 0u8;
            let mut worst_psnr = f64::INFINITY;
            for progress in [0.0, 0.1, 0.25, 0.5, 0.73, 0.99, 1.0] {
                let mut cpu_out = vec![0u8; old.len()];
                cpu_tr.render(&mut cpu_out, progress);
                let mut gpu_out = renderer.create_target(w, h).unwrap();
                gpu_tr
                    .render(&mut gpu_out, &old_gpu, &new_gpu, progress)
                    .unwrap();
                let gpu_bytes = renderer.frame_bytes(&gpu_out).unwrap();
                let m = metrics(&cpu_out, &gpu_bytes);
                if m.mae > worst_mae {
                    worst_mae = m.mae;
                }
                if m.max > worst_max {
                    worst_max = m.max;
                }
                if m.psnr < worst_psnr {
                    worst_psnr = m.psnr;
                }
                if progress == 0.0 || progress == 1.0 {
                    assert_eq!(
                        cpu_out, gpu_bytes,
                        "endpoint mismatch {effect:?} {direction:?} p={progress}"
                    );
                }
            }
            println!(
                "transition {effect:?}/{direction:?}: worst_mae={worst_mae:.4} worst_max={worst_max} worst_psnr={worst_psnr:.2}"
            );
            assert!(
                worst_max <= 1,
                "transition max diff {worst_max} for {effect:?}"
            );
            assert!(
                worst_mae < 0.05,
                "transition MAE {worst_mae} for {effect:?}"
            );
            assert!(
                worst_psnr > 60.0,
                "transition PSNR {worst_psnr} for {effect:?}"
            );
        }
    }
}

/// Every effect must follow the selected easing curve and match the CPU
/// reference in explicit GPU mode, including exact terminal frames.
#[test]
fn transition_easing_parity_all_effects_cpu_vs_gpu() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    let (w, h) = (128, 72);
    let old = pattern(w, h, 17);
    let new = pattern(w, h, 113);
    let old_gpu = renderer
        .cover_fit(
            &Decoded {
                width: w,
                height: h,
                rgba: old.clone(),
            },
            w,
            h,
        )
        .unwrap();
    let new_gpu = renderer
        .cover_fit(
            &Decoded {
                width: w,
                height: h,
                rgba: new.clone(),
            },
            w,
            h,
        )
        .unwrap();
    for effect in [
        Effect::Slide,
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Wipe,
        Effect::Circle,
        Effect::Split,
        Effect::Cut,
    ] {
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            let mut cpu_tr =
                CpuTransition::new(&old, &new, w, h, effect, Direction::Forward, easing);
            let mut gpu_tr = renderer
                .transition(&old_gpu, &new_gpu, w, h, effect, Direction::Forward, easing)
                .unwrap();
            cpu_tr.prepare();
            gpu_tr.prepare().unwrap();
            for progress in [0.0, 0.25, 0.5, 0.75, 1.0] {
                let mut cpu_out = vec![0u8; old.len()];
                cpu_tr.render(&mut cpu_out, progress);
                let mut gpu_out = renderer.create_target(w, h).unwrap();
                gpu_tr
                    .render(&mut gpu_out, &old_gpu, &new_gpu, progress)
                    .unwrap();
                let gpu_bytes = renderer.frame_bytes(&gpu_out).unwrap();
                let m = metrics(&cpu_out, &gpu_bytes);
                assert!(
                    m.max <= 1 && m.mae < 0.05 && m.psnr > 60.0,
                    "{effect:?}/{easing:?} p={progress}: max={} mae={:.4} psnr={:.2}",
                    m.max,
                    m.mae,
                    m.psnr
                );
                if progress == 0.0 && !effect.is_instant() {
                    assert_eq!(gpu_bytes, old, "{effect:?}/{easing:?} must start at old");
                }
                if progress == 1.0 || effect.is_instant() {
                    assert_eq!(gpu_bytes, new, "{effect:?}/{easing:?} terminal mismatch");
                }
                if !effect.is_instant() && progress > 0.0 && progress < 1.0 {
                    assert_ne!(gpu_bytes, old, "{effect:?}/{easing:?} p={progress} is old");
                    assert_ne!(gpu_bytes, new, "{effect:?}/{easing:?} p={progress} is new");
                }
            }
        }
    }
}

#[test]
fn alpha_channel_is_preserved_and_matches_cpu() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    let (w, h) = (96, 64);
    let mut old = vec![0u8; (w * h * 4) as usize];
    let mut new = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            old[i] = (x * 3) as u8;
            old[i + 1] = (y * 4) as u8;
            old[i + 2] = ((x + y) * 2) as u8;
            old[i + 3] = (60 + (x * 2) % 190) as u8;
            new[i] = 255 - (x * 2) as u8;
            new[i + 1] = ((y * 3) % 255) as u8;
            new[i + 2] = 128;
            new[i + 3] = (30 + (y * 3) % 220) as u8;
        }
    }
    let old_dec = Decoded {
        width: w,
        height: h,
        rgba: old.clone(),
    };
    let new_dec = Decoded {
        width: w,
        height: h,
        rgba: new.clone(),
    };
    let old_gpu = renderer.cover_fit(&old_dec, w, h).unwrap();
    let new_gpu = renderer.cover_fit(&new_dec, w, h).unwrap();
    // Readback preserves alpha exactly.
    assert_eq!(renderer.frame_bytes(&old_gpu).unwrap(), old);
    assert_eq!(renderer.frame_bytes(&new_gpu).unwrap(), new);
    for effect in [
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Circle,
        Effect::Split,
    ] {
        let mut cpu_tr =
            CpuTransition::new(&old, &new, w, h, effect, Direction::Forward, Easing::Linear);
        let mut gpu_tr = renderer
            .transition(
                &old_gpu,
                &new_gpu,
                w,
                h,
                effect,
                Direction::Forward,
                Easing::Linear,
            )
            .unwrap();
        cpu_tr.prepare();
        gpu_tr.prepare().unwrap();
        for progress in [0.2, 0.5, 0.8] {
            let mut cpu_out = vec![0u8; old.len()];
            cpu_tr.render(&mut cpu_out, progress);
            let mut gpu_out = renderer.create_target(w, h).unwrap();
            gpu_tr
                .render(&mut gpu_out, &old_gpu, &new_gpu, progress)
                .unwrap();
            let gpu_bytes = renderer.frame_bytes(&gpu_out).unwrap();
            let m = metrics(&cpu_out, &gpu_bytes);
            assert!(m.max <= 1, "alpha max diff {} for {effect:?}", m.max);
            assert!(m.mae < 0.05, "alpha MAE {} for {effect:?}", m.mae);
        }
    }
}

#[test]
fn easing_variants_match_cpu() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    let (w, h) = (160, 90);
    let old = pattern(w, h, 5);
    let new = pattern(w, h, 55);
    let old_dec = Decoded {
        width: w,
        height: h,
        rgba: old.clone(),
    };
    let new_dec = Decoded {
        width: w,
        height: h,
        rgba: new.clone(),
    };
    let old_gpu = renderer.cover_fit(&old_dec, w, h).unwrap();
    let new_gpu = renderer.cover_fit(&new_dec, w, h).unwrap();
    for easing in [
        Easing::Linear,
        Easing::EaseIn,
        Easing::EaseOut,
        Easing::EaseInOut,
    ] {
        let mut cpu_tr =
            CpuTransition::new(&old, &new, w, h, Effect::Zoom, Direction::Flat, easing);
        let mut gpu_tr = renderer
            .transition(
                &old_gpu,
                &new_gpu,
                w,
                h,
                Effect::Zoom,
                Direction::Flat,
                easing,
            )
            .unwrap();
        cpu_tr.prepare();
        gpu_tr.prepare().unwrap();
        let mut cpu_out = vec![0u8; old.len()];
        cpu_tr.render(&mut cpu_out, 0.37);
        let mut gpu_out = renderer.create_target(w, h).unwrap();
        gpu_tr
            .render(&mut gpu_out, &old_gpu, &new_gpu, 0.37)
            .unwrap();
        let gpu_bytes = renderer.frame_bytes(&gpu_out).unwrap();
        let m = metrics(&cpu_out, &gpu_bytes);
        println!(
            "easing {easing:?}: mae={:.4} max={} psnr={:.2}",
            m.mae, m.max, m.psnr
        );
        assert!(m.max <= 1, "easing {easing:?} max diff {}", m.max);
        assert!(m.mae < 0.05, "easing {easing:?} MAE {}", m.mae);
    }
}

#[test]
fn circle_parity_across_sizes_and_progress() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    for (w, h) in [(1u32, 1u32), (2, 3), (17, 9), (63, 41), (321, 181)] {
        let old = pattern(w, h, 3);
        let new = pattern(w, h, 99);
        let old_gpu = renderer
            .cover_fit(
                &Decoded {
                    width: w,
                    height: h,
                    rgba: old.clone(),
                },
                w,
                h,
            )
            .unwrap();
        let new_gpu = renderer
            .cover_fit(
                &Decoded {
                    width: w,
                    height: h,
                    rgba: new.clone(),
                },
                w,
                h,
            )
            .unwrap();
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            let mut cpu_tr =
                CpuTransition::new(&old, &new, w, h, Effect::Circle, Direction::Flat, easing);
            let mut gpu_tr = renderer
                .transition(
                    &old_gpu,
                    &new_gpu,
                    w,
                    h,
                    Effect::Circle,
                    Direction::Flat,
                    easing,
                )
                .unwrap();
            cpu_tr.prepare();
            gpu_tr.prepare().unwrap();
            for progress in [0.0, 0.13, 0.2718, 0.5, 0.6123, 0.87, 1.0] {
                let mut cpu_out = vec![0u8; old.len()];
                cpu_tr.render(&mut cpu_out, progress);
                let mut gpu_out = renderer.create_target(w, h).unwrap();
                gpu_tr
                    .render(&mut gpu_out, &old_gpu, &new_gpu, progress)
                    .unwrap();
                let gpu_bytes = renderer.frame_bytes(&gpu_out).unwrap();
                assert_eq!(cpu_out, gpu_bytes, "circle {w}x{h} {easing:?} p={progress}");
            }
        }
    }
}

#[test]
fn full_hd_parity_tolerances() {
    let Some(gpu) = gpu_or_skip() else { return };
    let renderer = GpuRenderer::new(gpu);
    let cpu = CpuRenderer;
    let (w, h) = (1920u32, 1080u32);
    let src = decoded(2560, 1440, 5);
    let cpu_frame = cpu.cover_fit(&src, w, h).unwrap();
    let gpu_frame = renderer.cover_fit(&src, w, h).unwrap();
    let m = metrics(
        cpu_frame.as_cpu().unwrap(),
        &renderer.frame_bytes(&gpu_frame).unwrap(),
    );
    println!(
        "1080p cover-fit: mae={:.4} max={} psnr={:.2}",
        m.mae, m.max, m.psnr
    );
    assert!(m.max <= 1, "1080p scale max {}", m.max);
    assert!(m.mae < 0.5, "1080p scale mae {}", m.mae);
    assert!(m.psnr > 50.0, "1080p scale psnr {}", m.psnr);

    let old = pattern(w, h, 13);
    let new = pattern(w, h, 71);
    let old_gpu = renderer
        .cover_fit(
            &Decoded {
                width: w,
                height: h,
                rgba: old.clone(),
            },
            w,
            h,
        )
        .unwrap();
    let new_gpu = renderer
        .cover_fit(
            &Decoded {
                width: w,
                height: h,
                rgba: new.clone(),
            },
            w,
            h,
        )
        .unwrap();
    for effect in [
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Slide,
        Effect::Wipe,
        Effect::Split,
    ] {
        let mut cpu_tr = CpuTransition::new(
            &old,
            &new,
            w,
            h,
            effect,
            Direction::Forward,
            Easing::EaseOut,
        );
        let mut gpu_tr = renderer
            .transition(
                &old_gpu,
                &new_gpu,
                w,
                h,
                effect,
                Direction::Forward,
                Easing::EaseOut,
            )
            .unwrap();
        cpu_tr.prepare();
        gpu_tr.prepare().unwrap();
        let mut cpu_out = vec![0u8; old.len()];
        cpu_tr.render(&mut cpu_out, 0.37);
        let mut gpu_out = renderer.create_target(w, h).unwrap();
        gpu_tr
            .render(&mut gpu_out, &old_gpu, &new_gpu, 0.37)
            .unwrap();
        let gpu_bytes = renderer.frame_bytes(&gpu_out).unwrap();
        let m = metrics(&cpu_out, &gpu_bytes);
        println!(
            "1080p {effect:?}: mae={:.4} max={} psnr={:.2}",
            m.mae, m.max, m.psnr
        );
        assert!(m.max <= 1, "1080p {effect:?} max {}", m.max);
        assert!(m.mae < 0.05, "1080p {effect:?} mae {}", m.mae);
        assert!(m.psnr > 60.0, "1080p {effect:?} psnr {}", m.psnr);
    }
}

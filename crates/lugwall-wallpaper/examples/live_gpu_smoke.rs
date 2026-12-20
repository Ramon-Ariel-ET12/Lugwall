//! Manual live validation: paints two GPU frames with every transition effect
//! on a named output. Run with `--features live,gpu --example live_gpu_smoke -- <monitor>`.

#[cfg(all(feature = "live", feature = "gpu"))]
fn main() {
    use lugwall_core::GraphicsKind;
    use lugwall_wallpaper::decode::Decoded;
    use lugwall_wallpaper::render::RendererKind;
    use lugwall_wallpaper::transition::{Direction, Easing, Effect};

    let monitor = std::env::args().nth(1).unwrap_or_else(|| "HDMI-A-1".into());
    let runtime = match lugwall_wallpaper::backend::select_graphics(GraphicsKind::Auto) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("selection failed: {e}");
            std::process::exit(1);
        }
    };
    println!("info: {runtime:?}", runtime = runtime.info);
    assert_eq!(runtime.renderer.kind(), RendererKind::Gpu);
    assert!(
        runtime.info.presentation.starts_with("dmabuf"),
        "expected DMA-BUF presentation, got {:?}",
        runtime.info
    );
    if runtime.info.explicit_sync {
        assert!(
            runtime.info.presentation.contains("explicit sync"),
            "expected explicit sync presentation, got {:?}",
            runtime.info
        );
    }
    println!(
        "presentation={} explicit_sync={} dmabuf={}",
        runtime.info.presentation, runtime.info.explicit_sync, runtime.info.dmabuf
    );
    let (w, h) = (1920u32, 1080u32);
    let make = |seed: u32| {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                bgra[i] = ((x + seed * 31) % 256) as u8;
                bgra[i + 1] = ((y + seed * 17) % 256) as u8;
                bgra[i + 2] = (((x ^ y) + seed * 7) % 256) as u8;
                bgra[i + 3] = 255;
            }
        }
        Decoded {
            width: w,
            height: h,
            rgba: bgra,
        }
    };
    let old_dec = make(1);
    let new_dec = make(2);
    let old = runtime.renderer.cover_fit(&old_dec, w, h).expect("frame 1");
    let new = runtime.renderer.cover_fit(&new_dec, w, h).expect("frame 2");
    runtime
        .backend
        .present_frame(&monitor, &old, w, h)
        .expect("present first frame");
    std::thread::sleep(std::time::Duration::from_millis(200));
    for effect in [
        Effect::Slide,
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Wipe,
        Effect::Circle,
        Effect::Split,
    ] {
        let mut tr = runtime
            .renderer
            .transition(
                &old,
                &new,
                w,
                h,
                effect,
                Direction::Forward,
                Easing::EaseOut,
            )
            .expect("transition");
        tr.prepare().expect("prepare");
        let mut out = runtime.renderer.create_target(w, h).expect("target");
        for step in 1..=6 {
            tr.render(&mut out, &old, &new, step as f64 / 6.0)
                .expect("render");
            runtime
                .backend
                .present_frame(&monitor, &out, w, h)
                .expect("present transition frame");
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        let _ = &mut out;
        println!("presented {effect:?}");
    }
    runtime
        .backend
        .present_frame(&monitor, &new, w, h)
        .expect("present final frame");
    std::thread::sleep(std::time::Duration::from_millis(100));
    println!("live GPU smoke complete");
}

#[cfg(not(all(feature = "live", feature = "gpu")))]
fn main() {
    eprintln!("build with --features live,gpu");
}

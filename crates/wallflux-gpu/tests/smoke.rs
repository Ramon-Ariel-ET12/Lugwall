use wallflux_gpu::{Direction, Easing, Effect, Gpu, Transition, TransitionSpec};

fn pattern(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut out = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            out[i] = ((x + seed) % 256) as u8;
            out[i + 1] = ((y * 3 + seed) % 256) as u8;
            out[i + 2] = (((x ^ y) + seed) % 256) as u8;
            out[i + 3] = 255;
        }
    }
    out
}

#[test]
fn gpu_initializes_and_roundtrips() {
    let gpu = match Gpu::new() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("GPU unavailable, skipping live hardware test: {e}");
            return;
        }
    };
    println!("info: {:?}", gpu.info());
    assert!(!gpu.info().device_name.is_empty());
    let src = pattern(64, 48, 7);
    let tex = gpu.upload(64, 48, &src).expect("upload");
    let back = tex.readback().expect("readback");
    assert_eq!(back.len(), src.len());
    assert_eq!(back, src, "upload/readback must preserve bytes");
    if gpu.info().dmabuf_export {
        eprintln!("dmabuf modifiers: {:?}", gpu.dmabuf_modifiers());
        for &m in gpu.dmabuf_modifiers() {
            let dm = gpu
                .dmabuf_target_with_modifier(64, 48, m)
                .expect("dmabuf target");
            assert!(
                dm.stride() >= 64 * 4,
                "stride {} for modifier {m:#x}",
                dm.stride()
            );
            gpu.copy_into(&tex, dm.texture()).expect("copy into dmabuf");
            let back = dm.texture().readback().expect("readback dmabuf");
            assert_eq!(back, src, "dmabuf roundtrip failed for modifier {m:#x}");
            eprintln!("dmabuf modifier {m:#x} ok stride={}", dm.stride());
        }
    }
    eprintln!("creating target");
    let target = gpu.create_target(128, 96).expect("target");
    gpu.blit(&tex, &gpu.scale_cover(&tex, 128, 96).expect("scale"))
        .ok();
    let scaled = gpu.scale_cover(&tex, 128, 96).expect("scale");
    let bytes = scaled.readback().expect("readback scaled");
    assert_eq!(bytes.len(), 128 * 96 * 4);
    let _ = target;
    let old = pattern(64, 48, 7);
    let new = pattern(64, 48, 99);
    let old_t = gpu.upload(64, 48, &old).unwrap();
    let new_t = gpu.upload(64, 48, &new).unwrap();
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
            let mut tr = Transition::new(
                &gpu,
                &old_t,
                &new_t,
                TransitionSpec {
                    effect,
                    direction,
                    easing: Easing::EaseOut,
                },
            )
            .unwrap();
            tr.prepare().unwrap();
            let target = gpu.create_target(64, 48).unwrap();
            for p in [0.0, 0.25, 0.5, 0.75, 1.0] {
                tr.render_into(&target, p).unwrap();
                let bytes = target.readback().unwrap();
                assert_eq!(bytes.len(), 64 * 48 * 4);
            }
        }
    }
}

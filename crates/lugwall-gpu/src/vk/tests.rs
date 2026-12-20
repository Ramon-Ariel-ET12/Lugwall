use super::*;

fn gpu_or_skip() -> Option<Gpu> {
    match Gpu::new() {
        Ok(gpu) => Some(gpu),
        Err(e) => {
            eprintln!("no hardware GPU, skipping: {e}");
            None
        }
    }
}

#[test]
fn invalid_inputs_are_rejected() {
    let Some(gpu) = gpu_or_skip() else { return };
    assert!(matches!(
        gpu.upload(4, 4, &[0u8; 8]),
        Err(GpuError::InvalidInput(_))
    ));
    assert!(matches!(
        gpu.create_target(0, 4),
        Err(GpuError::InvalidInput(_))
    ));
    let a = gpu.blank(4, 4).unwrap();
    let b = gpu.blank(8, 8).unwrap();
    assert!(matches!(gpu.blit(&a, &b), Err(GpuError::InvalidInput(_))));
    assert!(matches!(
        gpu.copy_into(&a, &b),
        Err(GpuError::InvalidInput(_))
    ));
    assert!(matches!(
        gpu.dmabuf_target_with_modifier(4, 4, 0xdead_beef),
        Err(GpuError::DmaBufUnsupported(_))
    ));
    assert!(matches!(gpu.blank(0, 4), Err(GpuError::InvalidInput(_))));
    assert!(matches!(
        gpu.blank(100_000, 100_000),
        Err(GpuError::InvalidInput(_))
    ));
    assert!(matches!(
        gpu.blank(16_384, 16_384),
        Err(GpuError::InvalidInput(_))
    ));
    let a = gpu.blank(4, 4).unwrap();
    assert!(matches!(
        gpu.copy_into(&a, &a),
        Err(GpuError::InvalidInput(_))
    ));
    assert!(matches!(gpu.blit(&a, &a), Err(GpuError::InvalidInput(_))));
    if let Ok(other) = Gpu::new() {
        let foreign = other.blank(4, 4).unwrap();
        assert!(matches!(
            gpu.blit(&a, &foreign),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(
            gpu.scale_cover(&foreign, 8, 8),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(
            gpu.scale_cover(&foreign, foreign.width(), foreign.height()),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(
            Transition::new(
                &gpu,
                &a,
                &foreign,
                TransitionSpec {
                    effect: Effect::Fade,
                    direction: Direction::Flat,
                    easing: crate::Easing::Linear,
                }
            ),
            Err(GpuError::InvalidInput(_))
        ));
    }
}

#[test]
fn lost_device_returns_device_lost_without_panicking() {
    let Some(gpu) = gpu_or_skip() else { return };
    let tex = gpu.blank(8, 8).unwrap();
    assert!(tex.readback().is_ok());
    gpu.inner.mark_lost();
    assert!(gpu.is_lost());
    assert!(matches!(gpu.blank(8, 8), Err(GpuError::DeviceLost)));
    assert!(matches!(tex.readback(), Err(GpuError::DeviceLost)));
    assert!(matches!(
        gpu.scale_cover(&tex, 4, 4),
        Err(GpuError::DeviceLost)
    ));
}

#[test]
fn concurrent_readbacks_keep_layout_and_bytes_consistent() {
    let Some(gpu) = gpu_or_skip() else { return };
    let pixels: Vec<u8> = (0..(32 * 32 * 4)).map(|i| (i % 251) as u8).collect();
    let tex = gpu.upload(32, 32, &pixels).unwrap();
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let tex = tex.clone();
            std::thread::spawn(move || tex.readback())
        })
        .collect();
    for handle in handles {
        let out = handle.join().unwrap().expect("readback");
        assert_eq!(out, pixels);
    }
}

#[test]
fn resources_can_be_created_and_dropped_repeatedly() {
    let Some(gpu) = gpu_or_skip() else { return };
    for i in 0..5u32 {
        let pixels = vec![(i * 20) as u8; 16 * 16 * 4];
        let a = gpu.upload(16, 16, &pixels).unwrap();
        let b = gpu.upload(16, 16, &vec![255u8; 16 * 16 * 4]).unwrap();
        let mut tr = Transition::new(
            &gpu,
            &a,
            &b,
            TransitionSpec {
                effect: Effect::Fade,
                direction: Direction::Flat,
                easing: crate::Easing::Linear,
            },
        )
        .unwrap();
        tr.prepare().unwrap();
        let target = gpu.create_target(16, 16).unwrap();
        tr.render_into(&target, 0.5).unwrap();
        let out = target.readback().unwrap();
        assert_eq!(out.len(), 16 * 16 * 4);
    }
    // A fresh context after dropping the first one still works.
    drop(gpu);
    let Some(gpu) = gpu_or_skip() else { return };
    let tex = gpu.blank(4, 4).unwrap();
    assert_eq!(tex.readback().unwrap().len(), 4 * 4 * 4);
}

#[test]
fn repeated_allocations_release_budget_without_growth() {
    let Some(gpu) = gpu_or_skip() else { return };
    let pixels = vec![7u8; 32 * 32 * 4];
    for i in 0..200u32 {
        let a = gpu.upload(32, 32, &pixels).unwrap();
        let b = gpu.upload(32, 32, &pixels).unwrap();
        let target = gpu.create_target(32, 32).unwrap();
        gpu.blit(&a, &target).unwrap();
        let back = target.readback().unwrap();
        assert_eq!(back.len(), pixels.len());
        drop((a, b, target, back));
        if i % 50 == 0 && gpu.inner.lost.load(Ordering::SeqCst) {
            break;
        }
    }
    let outstanding = gpu.inner.allocated_bytes.load(Ordering::SeqCst);
    assert!(
        outstanding <= 1024 * 1024,
        "GPU budget not released after repeated allocations: {outstanding} bytes"
    );
}

#[test]
fn transition_update_frames_reuses_blur_target_and_accounting() {
    let Some(gpu) = gpu_or_skip() else { return };
    let pixels = vec![9u8; 64 * 64 * 4];
    let old = gpu.upload(64, 64, &pixels).unwrap();
    let new1 = gpu.upload(64, 64, &pixels).unwrap();
    let new2 = gpu.upload(64, 64, &pixels).unwrap();
    let target = gpu.create_target(64, 64).unwrap();
    let mut tr = Transition::new(
        &gpu,
        &old,
        &new1,
        TransitionSpec {
            effect: Effect::Blur,
            direction: Direction::Flat,
            easing: crate::Easing::Linear,
        },
    )
    .unwrap();
    tr.prepare().unwrap();
    assert!(tr.prepared);
    assert!(tr.blurred.is_some());
    let baseline = gpu.inner.allocated_bytes.load(Ordering::SeqCst);
    // A changed destination (animated wallpaper) must not rebuild the
    // transition or invalidate/reallocate the blurred source texture.
    tr.update_frames(None, Some(&new2)).unwrap();
    assert!(
        tr.prepared,
        "destination change invalidated blur preparation"
    );
    assert_eq!(gpu.inner.allocated_bytes.load(Ordering::SeqCst), baseline);
    tr.render_into(&target, 0.5).unwrap();
    assert_eq!(gpu.inner.allocated_bytes.load(Ordering::SeqCst), baseline);
    // A changed source redraws into the existing blurred target instead of
    // allocating another full-size texture.
    tr.update_frames(Some(&new2), None).unwrap();
    assert!(!tr.prepared);
    tr.render_into(&target, 0.5).unwrap();
    assert!(tr.prepared);
    assert_eq!(gpu.inner.allocated_bytes.load(Ordering::SeqCst), baseline);
}

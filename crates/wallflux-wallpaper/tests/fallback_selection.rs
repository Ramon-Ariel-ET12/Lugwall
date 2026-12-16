//! One test per process: it mutates WAYLAND_DISPLAY to force the headless path.

use wallflux_core::GraphicsKind;
use wallflux_wallpaper::backend::select_graphics;

#[test]
fn selection_is_graceful_without_a_compositor() {
    let saved_display = std::env::var_os("WAYLAND_DISPLAY");
    let saved_runtime = std::env::var_os("XDG_RUNTIME_DIR");
    let empty = std::env::temp_dir().join(format!("wf-no-wayland-{}", std::process::id()));
    std::fs::create_dir_all(&empty).unwrap();
    std::env::set_var("WAYLAND_DISPLAY", "wf-missing-wayland-socket");
    std::env::set_var("XDG_RUNTIME_DIR", &empty);

    let auto = select_graphics(GraphicsKind::Auto).expect("auto must always succeed");
    assert_eq!(auto.info.selected, "cpu", "headless auto selects CPU");
    assert_eq!(auto.info.presentation, "headless");
    assert!(auto.info.fallback_reason.is_some(), "{:?}", auto.info);
    assert_eq!(
        auto.renderer.kind(),
        wallflux_wallpaper::render::RendererKind::Cpu
    );

    let cpu = select_graphics(GraphicsKind::Cpu).expect("cpu must always succeed");
    assert_eq!(cpu.info.selected, "cpu");
    assert!(cpu.info.api.is_none());
    assert!(cpu.info.fallback_reason.is_none());

    // Explicit GPU either initializes (headless GPU rendering + readback) or
    // reports a clear error; it never silently pretends to be GPU.
    match select_graphics(GraphicsKind::Gpu) {
        Ok(gpu) => {
            assert_eq!(gpu.info.selected, "gpu");
            assert_eq!(
                gpu.renderer.kind(),
                wallflux_wallpaper::render::RendererKind::Gpu
            );
            assert!(gpu.info.presentation.contains("headless"), "{:?}", gpu.info);
            assert!(!gpu.info.dmabuf);
        }
        Err(e) => {
            assert!(
                e.contains("GPU initialization failed") || e.contains("gpu feature"),
                "error must explain the failure: {e}"
            );
        }
    }

    match saved_display {
        Some(v) => std::env::set_var("WAYLAND_DISPLAY", v),
        None => std::env::remove_var("WAYLAND_DISPLAY"),
    }
    match saved_runtime {
        Some(v) => std::env::set_var("XDG_RUNTIME_DIR", v),
        None => std::env::remove_var("XDG_RUNTIME_DIR"),
    }
    let _ = std::fs::remove_dir_all(&empty);
}

//! Graphics backend selection: CPU reference renderer or GPU renderer plus
//! Wayland presentation.
//!
//! Selection is explicit (`[graphics] backend`) and falls back gracefully in
//! `auto` mode:
//!
//! * `cpu` never initializes Vulkan; it uses the live Wayland backend (wl_shm)
//!   when available and [`NullBackend`] otherwise.
//! * `gpu` requires a hardware Vulkan device; initialization failure is an
//!   error. Presentation prefers DMA-BUF (no CPU round trip) and falls back to
//!   `wl_shm` readback when the compositor/GPU share no usable format.
//! * `auto` selects GPU only when rendering *and* DMA-BUF presentation are
//!   available, because a GPU render followed by a CPU readback is slower than
//!   the CPU pipeline for typical wallpaper sizes. Otherwise it selects the CPU
//!   backend and records why in the diagnostics.

use std::sync::Arc;

use wallflux_core::GraphicsKind;

use crate::render::{CpuRenderer, FrameRenderer, GraphicsInfo};
use crate::{NullBackend, SurfaceBackend};

#[cfg(feature = "live")]
pub use crate::live;

/// Result of runtime backend selection.
pub struct GraphicsRuntime {
    pub renderer: Arc<dyn FrameRenderer>,
    pub backend: Arc<dyn SurfaceBackend>,
    pub info: GraphicsInfo,
}

/// Backend used when callers do not select one explicitly (CPU path).
pub fn default_backend() -> Arc<dyn SurfaceBackend> {
    #[cfg(feature = "live")]
    {
        match crate::live::WaylandBackend::connect() {
            Ok(b) => return Arc::new(b),
            Err(e) => eprintln!("wallflux: live backend unavailable ({e}); degraded mode"),
        }
    }
    Arc::new(NullBackend::default())
}

fn cpu_runtime(
    requested: &'static str,
    backend: Arc<dyn SurfaceBackend>,
    fallback_reason: Option<String>,
) -> GraphicsRuntime {
    let presentation = if backend.available() {
        if backend.name() == "wayland" {
            "wl_shm"
        } else {
            "headless"
        }
    } else {
        "headless"
    };
    let mut info = GraphicsInfo::cpu(requested, backend.name(), presentation);
    info.fallback_reason = fallback_reason;
    GraphicsRuntime {
        renderer: Arc::new(CpuRenderer),
        backend,
        info,
    }
}

/// Select the graphics runtime for `preference`.
pub fn select_graphics(preference: GraphicsKind) -> Result<GraphicsRuntime, String> {
    match preference {
        GraphicsKind::Cpu => Ok(cpu_runtime(preference.as_str(), default_backend(), None)),
        GraphicsKind::Auto => select_auto(),
        GraphicsKind::Gpu => select_gpu(),
    }
}

fn select_auto() -> Result<GraphicsRuntime, String> {
    #[cfg(feature = "live")]
    {
        match crate::live::WaylandBackend::connect() {
            Ok(wayland) => {
                #[cfg(feature = "gpu")]
                {
                    let preferred_devices = wayland.dmabuf_preferred_devices();
                    let compositor_modifiers =
                        wayland.dmabuf_modifiers(wallflux_gpu::DRM_FORMAT_ARGB8888);
                    if compositor_modifiers.is_empty() {
                        return Ok(cpu_runtime(
                            "auto",
                            Arc::new(wayland),
                            Some("compositor lacks zwp_linux_dmabuf_v1".into()),
                        ));
                    }
                    match wallflux_gpu::Gpu::new_with_preferred_devices(&preferred_devices) {
                        Ok(gpu) => {
                            let gpu_info = gpu.info().clone();
                            // Honor compositor feedback tranche order filtered to
                            // tranches for the selected GPU, then pick the first
                            // advertised modifier this GPU exports.
                            let filtered = wayland.dmabuf_modifiers_for_gpu(
                                wallflux_gpu::DRM_FORMAT_ARGB8888,
                                &gpu_info.drm_devices,
                            );
                            let ordered = if filtered.is_empty() {
                                &compositor_modifiers
                            } else {
                                &filtered
                            };
                            let modifier = ordered
                                .iter()
                                .copied()
                                .find(|m| gpu_info.dmabuf_modifiers.contains(m));
                            let Some(modifier) = modifier else {
                                return Ok(cpu_runtime(
                                    "auto",
                                    Arc::new(wayland),
                                    Some(
                                        "no common DMA-BUF format modifier between GPU and compositor"
                                            .into(),
                                    ),
                                ));
                            };
                            let want_explicit = wayland.explicit_sync_supported();
                            match wayland.attach_gpu(gpu.clone(), modifier, want_explicit) {
                                Ok(()) => {
                                    let explicit = wayland.explicit_sync_active();
                                    let info = gpu_info_from(
                                        "auto",
                                        &gpu_info,
                                        if explicit {
                                            "dmabuf (explicit sync)"
                                        } else {
                                            "dmabuf (implicit sync)"
                                        },
                                        true,
                                        explicit,
                                        None,
                                    );
                                    Ok(GraphicsRuntime {
                                        renderer: Arc::new(crate::gpu_render::GpuRenderer::new(
                                            gpu,
                                        )),
                                        backend: Arc::new(wayland),
                                        info,
                                    })
                                }
                                Err(e) => Ok(cpu_runtime(
                                    "auto",
                                    Arc::new(wayland),
                                    Some(format!("DMA-BUF setup failed: {e}")),
                                )),
                            }
                        }
                        Err(e) => Ok(cpu_runtime(
                            "auto",
                            Arc::new(wayland),
                            Some(format!("GPU unavailable: {e}")),
                        )),
                    }
                }
                #[cfg(not(feature = "gpu"))]
                {
                    Ok(cpu_runtime(
                        "auto",
                        Arc::new(wayland),
                        Some("built without the gpu feature".into()),
                    ))
                }
            }
            Err(e) => Ok(cpu_runtime(
                "auto",
                Arc::new(NullBackend::default()),
                Some(format!("no compositor: {e}")),
            )),
        }
    }
    #[cfg(not(feature = "live"))]
    {
        Ok(cpu_runtime(
            "auto",
            Arc::new(NullBackend::default()),
            Some("built without the live feature".into()),
        ))
    }
}

fn select_gpu() -> Result<GraphicsRuntime, String> {
    #[cfg(feature = "gpu")]
    {
        #[cfg(feature = "live")]
        {
            match crate::live::WaylandBackend::connect() {
                Ok(wayland) => {
                    let preferred_devices = wayland.dmabuf_preferred_devices();
                    let gpu = wallflux_gpu::Gpu::new_with_preferred_devices(&preferred_devices)
                        .map_err(|e| {
                            format!(
                                "graphics.backend = \"gpu\" requested but GPU initialization failed: {e}"
                            )
                        })?;
                    let gpu_info = gpu.info().clone();
                    let compositor_modifiers =
                        wayland.dmabuf_modifiers(wallflux_gpu::DRM_FORMAT_ARGB8888);
                    let filtered = wayland.dmabuf_modifiers_for_gpu(
                        wallflux_gpu::DRM_FORMAT_ARGB8888,
                        &gpu_info.drm_devices,
                    );
                    let ordered = if filtered.is_empty() {
                        &compositor_modifiers
                    } else {
                        &filtered
                    };
                    let modifier = ordered
                        .iter()
                        .copied()
                        .find(|m| gpu_info.dmabuf_modifiers.contains(m));
                    let Some(modifier) = modifier else {
                        let info = gpu_info_from(
                            "gpu",
                            &gpu_info,
                            "wl_shm (gpu readback)",
                            false,
                            false,
                            Some(
                                "no common DMA-BUF format modifier with compositor; \
                                 presenting via wl_shm readback"
                                    .into(),
                            ),
                        );
                        return Ok(GraphicsRuntime {
                            renderer: Arc::new(crate::gpu_render::GpuRenderer::new(gpu)),
                            backend: Arc::new(wayland),
                            info,
                        });
                    };
                    let want_explicit = wayland.explicit_sync_supported();
                    match wayland.attach_gpu(gpu.clone(), modifier, want_explicit) {
                        Ok(()) => {
                            let explicit = wayland.explicit_sync_active();
                            let info = gpu_info_from(
                                "gpu",
                                &gpu_info,
                                if explicit {
                                    "dmabuf (explicit sync)"
                                } else {
                                    "dmabuf (implicit sync)"
                                },
                                true,
                                explicit,
                                None,
                            );
                            Ok(GraphicsRuntime {
                                renderer: Arc::new(crate::gpu_render::GpuRenderer::new(gpu)),
                                backend: Arc::new(wayland),
                                info,
                            })
                        }
                        Err(e) => {
                            let info = gpu_info_from(
                                "gpu",
                                &gpu_info,
                                "wl_shm (gpu readback)",
                                false,
                                false,
                                Some(format!(
                                    "DMA-BUF setup failed ({e}); presenting via wl_shm readback"
                                )),
                            );
                            Ok(GraphicsRuntime {
                                renderer: Arc::new(crate::gpu_render::GpuRenderer::new(gpu)),
                                backend: Arc::new(wayland),
                                info,
                            })
                        }
                    }
                }
                Err(e) => {
                    let gpu = wallflux_gpu::Gpu::new().map_err(|e| {
                        format!(
                            "graphics.backend = \"gpu\" requested but GPU initialization failed: {e}"
                        )
                    })?;
                    let gpu_info = gpu.info().clone();
                    Ok(GraphicsRuntime {
                        renderer: Arc::new(crate::gpu_render::GpuRenderer::new(gpu)),
                        backend: Arc::new(NullBackend::default()),
                        info: gpu_info_from(
                            "gpu",
                            &gpu_info,
                            "headless (gpu readback)",
                            false,
                            false,
                            Some(format!("no compositor: {e}")),
                        ),
                    })
                }
            }
        }
        #[cfg(not(feature = "live"))]
        {
            let gpu = wallflux_gpu::Gpu::new().map_err(|e| {
                format!("graphics.backend = \"gpu\" requested but GPU initialization failed: {e}")
            })?;
            let gpu_info = gpu.info().clone();
            Ok(GraphicsRuntime {
                renderer: Arc::new(crate::gpu_render::GpuRenderer::new(gpu)),
                backend: Arc::new(NullBackend::default()),
                info: gpu_info_from(
                    "gpu",
                    &gpu_info,
                    "headless (gpu readback)",
                    false,
                    false,
                    Some("built without the live feature".into()),
                ),
            })
        }
    }
    #[cfg(not(feature = "gpu"))]
    {
        Err(
            "graphics.backend = \"gpu\" requested but Wallflux was built without the gpu feature"
                .into(),
        )
    }
}

#[cfg(feature = "gpu")]
fn gpu_info_from(
    requested: &'static str,
    gpu: &wallflux_gpu::GpuInfo,
    presentation: &str,
    dmabuf: bool,
    explicit: bool,
    fallback_reason: Option<String>,
) -> GraphicsInfo {
    GraphicsInfo {
        requested,
        selected: "gpu",
        api: Some("vulkan"),
        device_name: Some(gpu.device_name.clone()),
        device_type: Some(gpu.device_type.to_string()),
        vendor_id: Some(gpu.vendor_id),
        device_id: Some(gpu.device_id),
        driver_version: Some(gpu.driver_version.clone()),
        presentation: presentation.to_string(),
        dmabuf,
        explicit_sync: explicit,
        capabilities: crate::render::GraphicsCapabilities {
            scaling: true,
            transitions: true,
            blur: true,
            dmabuf_export: gpu.dmabuf_export,
            explicit_sync: explicit,
        },
        fallback_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::RendererKind;

    #[test]
    fn cpu_selection_has_no_gpu_diagnostics() {
        let runtime = select_graphics(GraphicsKind::Cpu).unwrap();
        assert_eq!(runtime.renderer.kind(), RendererKind::Cpu);
        assert_eq!(runtime.info.selected, "cpu");
        assert_eq!(runtime.info.requested, "cpu");
        assert!(runtime.info.api.is_none());
        assert!(runtime.info.device_name.is_none());
        assert!(!runtime.info.capabilities.scaling);
        assert!(!runtime.info.dmabuf);
    }

    #[test]
    fn explicit_gpu_is_honest() {
        match select_graphics(GraphicsKind::Gpu) {
            Ok(runtime) => {
                assert_eq!(runtime.renderer.kind(), RendererKind::Gpu);
                assert_eq!(runtime.info.selected, "gpu");
                assert_eq!(runtime.info.api, Some("vulkan"));
                assert!(runtime.info.device_name.is_some());
                assert!(runtime.info.capabilities.scaling);
                if runtime.info.dmabuf {
                    assert!(runtime.info.presentation.starts_with("dmabuf"));
                } else {
                    assert!(runtime.info.presentation.contains("readback"));
                }
            }
            Err(e) => assert!(
                e.contains("GPU initialization failed") || e.contains("gpu feature"),
                "{e}"
            ),
        }
    }

    #[test]
    fn auto_selection_diagnostics_are_consistent() {
        let runtime = select_graphics(GraphicsKind::Auto).unwrap();
        assert_eq!(runtime.info.requested, "auto");
        match runtime.info.selected {
            "cpu" => {
                assert_eq!(runtime.renderer.kind(), RendererKind::Cpu);
                assert!(runtime.info.api.is_none());
                assert!(!runtime.info.capabilities.transitions);
            }
            "gpu" => {
                assert_eq!(runtime.renderer.kind(), RendererKind::Gpu);
                assert_eq!(runtime.info.api, Some("vulkan"));
                assert!(runtime.info.dmabuf, "auto only selects GPU with DMA-BUF");
                assert!(runtime.info.presentation.starts_with("dmabuf"));
                assert!(runtime.info.capabilities.scaling);
                assert!(runtime.info.capabilities.explicit_sync == runtime.info.explicit_sync);
            }
            other => panic!("unexpected selected backend {other}"),
        }
    }

    #[cfg(not(feature = "gpu"))]
    #[test]
    fn explicit_gpu_without_gpu_feature_is_an_error() {
        let err = match select_graphics(GraphicsKind::Gpu) {
            Err(e) => e,
            Ok(_) => panic!("gpu feature is disabled"),
        };
        assert!(err.contains("gpu feature"), "{err}");
    }
}

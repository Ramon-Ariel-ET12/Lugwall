use super::*;

impl Engine {
    pub(crate) fn cpu_frame_for_snapshot(
        &self,
        monitor: &str,
        snapshot: &WallpaperSnapshot,
    ) -> Option<Arc<Frame>> {
        let (w, h) = self.output_size(monitor)?;
        if w == 0 || h == 0 {
            return None;
        }
        let source_path = if snapshot.animated {
            snapshot.palette_path.to_string_lossy().into_owned()
        } else {
            snapshot.path.clone()
        };
        let image = locks::read(&self.preloaded)
            .get(&FrameKey::cache(&source_path))
            .and_then(|media| media.image)
            .or_else(|| load(&source_path).ok())
            .or_else(|| {
                media::probe(Path::new(&source_path))
                    .ok()
                    .map(|probe| probe.first)
            })?;
        CpuRenderer.cover_fit(&image, w, h).ok().map(Arc::new)
    }

    /// Swap the renderer to CPU after a GPU failure. Every GPU frame reachable
    /// from an output is dropped or replaced with a CPU frame so active
    /// transitions and cached snapshots cannot pin the failed Vulkan device.
    pub(crate) fn disable_gpu(&self, reason: &str) {
        if self.renderer().kind() != RendererKind::Gpu {
            return;
        }
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let outputs = locks::lock(&self.outputs);
            outputs
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        *locks::write(&self.renderer) = Arc::new(CpuRenderer);
        self.backend.detach_gpu();
        {
            let mut info = locks::write(&self.graphics);
            info.selected = "cpu";
            info.presentation = if self.backend.available() && self.backend.name() == "wayland" {
                "wl_shm".into()
            } else {
                "headless".into()
            };
            info.api = None;
            info.dmabuf = false;
            info.explicit_sync = false;
            info.capabilities = crate::render::GraphicsCapabilities::default();
            info.fallback_reason = Some(reason.to_string());
        }
        locks::lock(&self.frame_cache).map_clear();
        for (monitor, handle) in handles {
            let (top, latest) = {
                let mut out = locks::lock(&handle);
                out.live_frames.clear();
                out.presented_frame = None;
                out.needs_fallback_present = false;
                let top = out.completed_top.take();
                let latest = out.latest_destination.take();
                out.incomplete = true;
                (top, latest)
            };
            let top = top.and_then(|mut layer| {
                layer.snapshot.frame = self.cpu_frame_for_snapshot(&monitor, &layer.snapshot)?;
                Some(layer)
            });
            let latest = latest.and_then(|mut snapshot| {
                snapshot.frame = self.cpu_frame_for_snapshot(&monitor, &snapshot)?;
                Some(snapshot)
            });
            let mut out = locks::lock(&handle);
            out.needs_fallback_present = top.is_some();
            out.completed_top = top;
            out.latest_destination = latest;
        }
        locks::lock(&self.counters).gpu_fallbacks += 1;
    }
}

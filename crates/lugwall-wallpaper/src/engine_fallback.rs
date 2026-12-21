use super::*;

impl Engine {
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
        for (_monitor, handle) in handles {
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
            let top = top.map(|mut layer| {
                layer.snapshot.frame = None;
                layer
            });
            let latest = latest.map(|mut snapshot| {
                snapshot.frame = None;
                snapshot
            });
            let mut out = locks::lock(&handle);
            out.needs_fallback_present = top.is_some();
            out.completed_top = top;
            out.latest_destination = latest;
        }
        locks::lock(&self.counters).gpu_fallbacks += 1;
    }
}

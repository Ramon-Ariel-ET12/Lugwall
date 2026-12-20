use super::*;

impl Live {
    #[cfg(feature = "gpu")]
    pub(super) fn disable_gpu_output(&mut self, monitor: &str) {
        if let Some(idx) = self.find_output(monitor) {
            let id = self.state.outputs[idx].id;
            if let Some(idx) = self.index_of(id) {
                self.state.outputs[idx].gpu_disabled = true;
                self.state.outputs[idx].sync = None;
                if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
                    // Keep in-flight buffers + backing memory alive as retired
                    // slots; output teardown frees any that never release.
                    self.state.outputs[idx].retired_gpu.push(old);
                }
            }
        }
    }

    #[cfg(feature = "gpu")]
    pub(super) fn explicit_sync_available(&self) -> bool {
        self.state.dmabuf.is_some() && self.state.syncobj_mgr.is_some()
    }

    #[cfg(feature = "gpu")]
    pub(super) fn explicit_sync_active(&self) -> bool {
        self.gpu.as_ref().map(|g| g.explicit).unwrap_or(false)
    }

    #[cfg(feature = "gpu")]
    pub(super) fn output_gpu_disabled(&mut self, monitor: &str) -> bool {
        match self.find_output(monitor) {
            Some(idx) => self.state.outputs[idx].gpu_disabled,
            None => false,
        }
    }

    /// Drop the GPU presentation integration and every per-output sync/DMA-BUF
    /// object (used when the engine falls back to CPU frames).
    #[cfg(not(feature = "gpu"))]
    pub(super) fn detach_gpu(&mut self) {}

    #[cfg(feature = "gpu")]
    pub(super) fn detach_gpu(&mut self) {
        let any_gpu = self.gpu.is_some()
            || self
                .state
                .outputs
                .iter()
                .any(|o| o.gpu_slots.is_some() || o.sync.is_some());
        if !any_gpu {
            return;
        }
        self.gpu = None;
        for out in &mut self.state.outputs {
            out.sync = None;
            if let Some(slots) = out.gpu_slots.take() {
                out.retired_gpu.push(slots);
            }
            out.gpu_disabled = false;
        }
    }

    #[cfg(feature = "gpu")]
    pub(super) fn present_gpu(
        &mut self,
        monitor: &str,
        texture: &lugwall_gpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let idx = self.find_output(monitor).ok_or("unknown output")?;
        if self.state.outputs[idx].gpu_disabled {
            return Err("GPU presentation disabled for output".into());
        }
        let output_id = self.state.outputs[idx].id;
        self.ensure_surface(output_id)?;
        self.ensure_gpu_slots(output_id, width, height)?;
        self.draw_gpu(output_id, texture, width, height)
    }

    #[cfg(feature = "gpu")]
    pub(super) fn draw_gpu(
        &mut self,
        output_id: u64,
        texture: &lugwall_gpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if texture.width() != width || texture.height() != height {
            return Err(format!(
                "bad GPU frame: {}x{} for {width}x{height}",
                texture.width(),
                texture.height()
            ));
        }
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        let slot = self.acquire_gpu_slot(output_id)?;
        let idx = self
            .index_of(output_id)
            .ok_or("output removed during GPU paint")?;
        let surface = self.state.outputs[idx]
            .surface
            .clone()
            .ok_or("no surface")?;
        let gpu = self.gpu.as_ref().ok_or("no GPU integration")?.gpu.clone();
        gpu.copy_into(
            texture,
            self.state.outputs[idx]
                .gpu_slots
                .as_ref()
                .ok_or("no GPU slots")?
                .slots[slot]
                .dmabuf
                .texture(),
        )
        .map_err(|e| e.to_string())?;
        // For explicit sync, the GPU copy has completed (copy_into waited its
        // fence), so the acquire point can be signaled immediately. The
        // compositor will signal the release point on that slot's own release
        // timeline when it stops reading the buffer. The slots' timeline
        // session must match the current surface sync: a slot from a retired
        // reset session must never be attached to the new surface sync.
        let mut release_point = None;
        let active_shared = self.state.outputs[idx]
            .gpu_slots
            .as_ref()
            .and_then(|slots| slots.sync.clone());
        if let Some(sync) = self.state.outputs[idx].sync.as_ref() {
            let shared = active_shared
                .as_ref()
                .filter(|shared| Arc::ptr_eq(shared, &sync.shared))
                .ok_or("GPU slots do not belong to the active explicit-sync session")?;
            let acquire = sync
                .shared
                .acquire
                .next_point
                .fetch_add(1, Ordering::SeqCst);
            sync.shared
                .drm
                .signal(sync.shared.acquire.handle, acquire)
                .map_err(|e| format!("drm syncobj timeline signal: {e}"))?;
            sync.surface_sync.set_acquire_point(
                &sync.shared.acquire.proxy,
                (acquire >> 32) as u32,
                acquire as u32,
            );
            let release_timeline = shared
                .release
                .get(slot)
                .ok_or("missing per-slot release timeline")?;
            let release = release_timeline.next_point.fetch_add(1, Ordering::SeqCst);
            sync.surface_sync.set_release_point(
                &release_timeline.proxy,
                (release >> 32) as u32,
                release as u32,
            );
            release_point = Some(release);
        }
        let buffer = {
            let slots = self.state.outputs[idx]
                .gpu_slots
                .as_mut()
                .ok_or("no GPU slots")?;
            let len = slots.slots.len();
            let entry = &mut slots.slots[slot];
            entry.released = false;
            entry.release_point = release_point;
            let buffer = entry.buffer.clone();
            slots.next = (slot + 1) % len;
            buffer
        };
        surface.attach(Some(&buffer), 0, 0);
        surface_damage(&surface, 0, 0, width_i32, height_i32);
        self.request_frame_callback(output_id, &surface);
        surface.commit();
        self.flush()
    }

    #[cfg(feature = "gpu")]
    pub(super) fn acquire_gpu_slot(&mut self, output_id: u64) -> Result<usize, String> {
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while acquiring GPU slot")?;
        let slots = self.state.outputs[idx]
            .gpu_slots
            .as_ref()
            .ok_or("no GPU slots")?;
        for k in 0..slots.slots.len() {
            let s = (slots.next + k) % slots.slots.len();
            let slot = &slots.slots[s];
            let free = match &slots.sync {
                Some(shared) => match shared.release.get(s) {
                    Some(timeline) => {
                        slot_reusable(slot.released, slot.release_point, true, |point| {
                            shared
                                .drm
                                .signaled(timeline.handle, point)
                                .map_err(|e| format!("drm syncobj wait: {e}"))
                        })?
                    }
                    None => false,
                },
                None => slot_reusable(slot.released, slot.release_point, false, |_| Ok(false))?,
            };
            if free {
                return Ok(s);
            }
        }
        Err("no free GPU buffer slot".into())
    }

    #[cfg(feature = "gpu")]
    pub(super) fn ensure_gpu_slots(
        &mut self,
        output_id: u64,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err(format!("invalid GPU frame size {width}x{height}"));
        }
        crate::decode::checked_frame_bytes(width, height)?;
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        let idx = self
            .index_of(output_id)
            .ok_or("unknown output for GPU slots")?;
        if let Some(slots) = &self.state.outputs[idx].gpu_slots {
            if slots.width == width && slots.height == height {
                return Ok(());
            }
        }
        let new_generation = u64::from(width) * u64::from(height) * 4 * SLOTS as u64;
        if self.retained_gpu_bytes().saturating_add(new_generation) > MAX_RETIRED_POOL_BYTES {
            return Err(
                "retired GPU buffer retention limit reached; waiting for compositor release".into(),
            );
        }
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while resizing GPU slots")?;
        let generation = self.state.outputs[idx].next_generation;
        self.state.outputs[idx].next_generation = generation.saturating_add(1);
        // Release timelines are per slot and their points must not be reused
        // across buffer generations (a newer point on the same timeline makes
        // an older release point appear signaled). Start a fresh explicit-sync
        // session for every resized slot generation; old slots keep their old
        // SyncShared Arc alive until their own release points complete.
        if self.state.outputs[idx].sync.is_some() {
            if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
                self.state.outputs[idx].retired_gpu.push(old);
            }
            self.state.outputs[idx].sync = None;
        }
        let (gpu, modifier) = {
            let integration = self.gpu.as_ref().ok_or("no GPU integration")?;
            (integration.gpu.clone(), integration.modifier)
        };
        if self.state.dmabuf_version < 2 {
            return Err(
                "compositor zwp_linux_dmabuf_v1 is older than v2 (create_immed unavailable)".into(),
            );
        }
        let dmabuf_global = self.state.dmabuf.clone().ok_or("no zwp_linux_dmabuf_v1")?;
        let qh = self.qh.clone();
        // Establish the explicit-sync surface/timelines before the first GPU commit.
        let explicit = self.gpu.as_ref().map(|g| g.explicit).unwrap_or(false);
        let mut created_sync = false;
        if explicit && self.state.outputs[idx].sync.is_none() {
            let drm = self
                .gpu
                .as_ref()
                .and_then(|g| g.drm.clone())
                .ok_or("explicit sync enabled without DRM device")?;
            let manager = self
                .state
                .syncobj_mgr
                .clone()
                .ok_or("compositor lacks wp_linux_drm_syncobj_manager_v1")?;
            let surface = self.state.outputs[idx]
                .surface
                .clone()
                .ok_or("no surface for explicit sync")?;
            match create_explicit_sync(&drm, &manager, &surface, &qh) {
                Ok(sync) => {
                    self.state.outputs[idx].sync = Some(sync);
                    created_sync = true;
                }
                Err(e) => {
                    // Explicit sync is an optimization; never throw away the
                    // whole DMA-BUF path because its setup failed. Fall back to
                    // implicit synchronization for this connection.
                    eprintln!(
                        "lugwall: explicit sync setup failed ({e}); falling back to implicit DMA-BUF synchronization"
                    );
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.explicit = false;
                    }
                }
            }
        }
        let mut slots: Vec<GpuSlot> = Vec::with_capacity(SLOTS);
        let mut pending_params = Vec::with_capacity(SLOTS);
        self.state.gpu_import_failed = false;
        let mut build_error: Option<String> = None;
        for slot in 0..SLOTS {
            let dmabuf = match gpu.dmabuf_target_with_modifier(width, height, modifier) {
                Ok(dmabuf) => dmabuf,
                Err(e) => {
                    build_error = Some(e.to_string());
                    break;
                }
            };
            let tag = SlotTag {
                output_id,
                slot,
                generation,
                gpu: true,
            };
            let params = dmabuf_global.create_params(&qh, tag);
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(dmabuf.fd()) };
            params.add(
                fd,
                0,
                dmabuf.offset(),
                dmabuf.stride(),
                (modifier >> 32) as u32,
                modifier as u32,
            );
            let buffer = params.create_immed(
                width_i32,
                height_i32,
                lugwall_gpu::DRM_FORMAT_ARGB8888,
                zwp_linux_buffer_params_v1::Flags::empty(),
                &qh,
                tag,
            );
            pending_params.push(params);
            slots.push(GpuSlot {
                dmabuf,
                buffer,
                released: true,
                release_point: None,
            });
        }
        // Wait for the compositor to process every import before using the
        // buffers: this surfaces fatal protocol errors and lets any `failed`
        // event be dispatched (params stay alive until after the roundtrip).
        if build_error.is_none() {
            let failed = match self.roundtrip_until(Instant::now() + Duration::from_secs(3)) {
                Ok(()) => self.state.gpu_import_failed,
                Err(e) => {
                    self.ready = false;
                    build_error = Some(format!("dmabuf import roundtrip: {e}"));
                    false
                }
            };
            if failed && build_error.is_none() {
                build_error = Some("compositor rejected a DMA-BUF buffer".into());
            }
        }
        for params in pending_params {
            params.destroy();
        }
        if let Some(e) = build_error {
            for slot in slots.drain(..) {
                slot.buffer.destroy();
            }
            if created_sync {
                if let Some(idx) = self.index_of(output_id) {
                    self.state.outputs[idx].sync = None;
                }
            }
            return Err(e);
        }
        let Some(idx) = self.index_of(output_id) else {
            for slot in slots.drain(..) {
                slot.buffer.destroy();
            }
            return Err("output removed during DMA-BUF import".into());
        };
        let slots_sync = self.state.outputs[idx]
            .sync
            .as_ref()
            .map(|sync| Arc::clone(&sync.shared));
        if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
            self.state.outputs[idx].retired_gpu.push(old);
        }
        self.state.outputs[idx].gpu_slots = Some(GpuSlots {
            slots,
            next: 0,
            width,
            height,
            generation,
            sync: slots_sync,
        });
        self.reap_retired();
        Ok(())
    }
}

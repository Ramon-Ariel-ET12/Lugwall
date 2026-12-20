use super::*;

impl Live {
    pub(super) fn retained_shm_bytes(&self) -> u64 {
        let mut total = 0u64;
        for output in &self.state.outputs {
            let generations = std::iter::once(output.shm.as_ref())
                .flatten()
                .chain(output.retired_shm.iter());
            for pool in generations {
                total = total.saturating_add(
                    u64::from(pool.width) * u64::from(pool.height) * 4 * SLOTS as u64,
                );
            }
        }
        for (_, pool) in &self.state.graveyard_shm {
            total = total
                .saturating_add(u64::from(pool.width) * u64::from(pool.height) * 4 * SLOTS as u64);
        }
        total
    }

    #[cfg(feature = "gpu")]
    pub(super) fn retained_gpu_bytes(&self) -> u64 {
        let mut total = 0u64;
        for output in &self.state.outputs {
            let generations = std::iter::once(output.gpu_slots.as_ref())
                .flatten()
                .chain(output.retired_gpu.iter());
            for slots in generations {
                total = total.saturating_add(
                    u64::from(slots.width) * u64::from(slots.height) * 4 * SLOTS as u64,
                );
            }
        }
        for (_, slots) in &self.state.graveyard_gpu {
            total = total.saturating_add(
                u64::from(slots.width) * u64::from(slots.height) * 4 * SLOTS as u64,
            );
        }
        total
    }

    /// Ask the compositor for one frame callback owned by `output_id` before a
    /// commit. The previous callback (if any) is superseded by the sequence id:
    /// a late Done from an old generation is ignored for pacing.
    pub(super) fn request_frame_callback(
        &mut self,
        output_id: u64,
        surface: &wl_surface::WlSurface,
    ) {
        let Some(idx) = self.index_of(output_id) else {
            return;
        };
        let seq = {
            let out = &mut self.state.outputs[idx];
            if out.callback_pending {
                // An earlier commit's callback is still outstanding (including
                // the timed-out fallback case). Do not accumulate wl_callback
                // objects on a compositor that withholds Done.
                return;
            }
            out.callback_seq = out.callback_seq.wrapping_add(1);
            out.callback_pending = true;
            out.callback_done = false;
            out.callback_timed_out = false;
            out.callback_pending_since = Some(Instant::now());
            out.callback_seq
        };
        let qh = self.qh.clone();
        surface.frame(&qh, FrameCallbackTag { output_id, seq });
    }

    /// True when this output may commit its next composed frame. Pumps the
    /// Wayland connection without blocking; a missing callback falls back after
    /// a bounded interval so a lost callback can never freeze active animations.
    pub(super) fn frame_ready(&mut self, monitor: &str) -> bool {
        if !self.ready {
            return true;
        }
        let Some(idx) = self.find_output(monitor) else {
            return true;
        };
        let out = &mut self.state.outputs[idx];
        if !out.callback_pending {
            return true;
        }
        if out.callback_done {
            out.callback_pending = false;
            out.callback_done = false;
            out.callback_pending_since = None;
            out.callback_timed_out = false;
            return true;
        }
        if out
            .callback_pending_since
            .map(|t| t.elapsed() >= FRAME_CALLBACK_FALLBACK)
            .unwrap_or(false)
        {
            if !out.callback_timed_out {
                debug_log(&format!(
                    "frame callback timed out on '{monitor}'; using fallback pacing"
                ));
                out.callback_timed_out = true;
            }
            // Keep `callback_pending` set so request_frame_callback does not
            // arm another callback until this one is acknowledged or the
            // output/surface is reset.
            return true;
        }
        false
    }

    pub(super) fn reap_retired(&mut self) {
        for idx in 0..self.state.outputs.len() {
            let mut keep = Vec::new();
            let old_shm = std::mem::take(&mut self.state.outputs[idx].retired_shm);
            for old in old_shm {
                if old.released.iter().all(|released| *released) {
                    destroy_shm_slots(old);
                } else {
                    keep.push(old);
                }
            }
            self.state.outputs[idx].retired_shm = keep;
            #[cfg(feature = "gpu")]
            {
                let mut keep = Vec::new();
                let old_gpu = std::mem::take(&mut self.state.outputs[idx].retired_gpu);
                for old in old_gpu {
                    if gpu_slots_free(&old) {
                        destroy_gpu_slots(old);
                    } else {
                        keep.push(old);
                    }
                }
                self.state.outputs[idx].retired_gpu = keep;
            }
        }
        let old_shm = std::mem::take(&mut self.state.graveyard_shm);
        for (id, old) in old_shm {
            if old.released.iter().all(|released| *released) {
                destroy_shm_slots(old);
            } else {
                self.state.graveyard_shm.push((id, old));
            }
        }
        #[cfg(feature = "gpu")]
        {
            let old_gpu = std::mem::take(&mut self.state.graveyard_gpu);
            for (id, old) in old_gpu {
                if gpu_slots_free(&old) {
                    destroy_gpu_slots(old);
                } else {
                    self.state.graveyard_gpu.push((id, old));
                }
            }
        }
    }

    pub(super) fn find_output(&mut self, monitor: &str) -> Option<usize> {
        let find = |state: &State| {
            state
                .outputs
                .iter()
                .position(|o| o.name.as_deref() == Some(monitor))
        };
        match find(&self.state) {
            Some(i) => Some(i),
            None => {
                // The name may arrive in a second registry batch (xdg-output).
                self.pump();
                find(&self.state)
            }
        }
    }

    pub(super) fn index_of(&self, output_id: u64) -> Option<usize> {
        self.state.outputs.iter().position(|o| o.id == output_id)
    }

    pub(super) fn show_frame(
        &mut self,
        monitor: &str,
        frame: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let idx = self
            .find_output(monitor)
            .ok_or_else(|| format!("no live output named '{monitor}'"))?;
        let output_id = self.state.outputs[idx].id;
        self.ensure_surface(output_id)?;
        self.draw(output_id, frame, width, height)
    }

    pub(super) fn draw(
        &mut self,
        output_id: u64,
        frame: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let expect = crate::decode::checked_frame_bytes(width, height)?;
        if frame.len() != expect {
            return Err(format!(
                "bad frame: {} bytes for {width}x{height}",
                frame.len()
            ));
        }
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        self.ensure_shm(output_id, width, height)?;
        let slot = self.acquire_slot(output_id)?;
        let idx = self
            .index_of(output_id)
            .ok_or("output removed before SHM write")?;
        let buffer = {
            let shm = self.state.outputs[idx].shm.as_mut().ok_or("no shm")?;
            let frame_bytes = crate::decode::checked_frame_bytes(shm.width, shm.height)?;
            let offset = slot
                .checked_mul(frame_bytes)
                .ok_or("SHM slot offset overflow")?;
            shm.released[slot] = false;
            use std::os::unix::fs::FileExt;
            // The engine stores frames in ARGB8888 byte order already (see
            // `decode::Decoded`), so this is the only copy into the pool.
            if let Err(e) = shm.file.write_all_at(frame, offset as u64) {
                // No buffer was committed, so the compositor can never send
                // release for this slot; restore it immediately.
                shm.released[slot] = true;
                return Err(format!("shm write: {e}"));
            }
            shm.buffers[slot].clone()
        };
        let surface = self.state.outputs[idx]
            .surface
            .clone()
            .ok_or("no surface")?;
        // A live explicit-sync extension forbids SHM commits (unsupported
        // buffer / missing timeline points); drop it before switching back to
        // wl_shm on this surface.
        #[cfg(feature = "gpu")]
        {
            self.state.outputs[idx].sync = None;
        }
        surface.attach(Some(&buffer), 0, 0);
        surface_damage(&surface, 0, 0, width_i32, height_i32);
        self.request_frame_callback(output_id, &surface);
        surface.commit();
        if let Some(shm) = self.state.outputs[idx].shm.as_mut() {
            shm.next = (slot + 1) % SLOTS;
        }
        if let Err(e) = self.flush() {
            self.ready = false;
            return Err(e);
        }
        Ok(())
    }

    /// Pick a free released slot immediately. Backpressure is reported to the
    /// scheduler so it can retry on a later tick; the paint thread never sleeps
    /// here and a busy slot ring is never overwritten.
    pub(super) fn acquire_slot(&mut self, output_id: u64) -> Result<usize, String> {
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while acquiring SHM slot")?;
        let shm = self.state.outputs[idx].shm.as_ref().ok_or("no shm")?;
        free_shm_slot(&shm.released, shm.next).ok_or_else(|| "no free SHM buffer slot".to_string())
    }

    /// Create (or recreate after a resize) the triple-buffered pool.
    pub(super) fn ensure_shm(
        &mut self,
        output_id: u64,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let idx = self
            .index_of(output_id)
            .ok_or("unknown output for SHM pool")?;
        if let Some(shm) = &self.state.outputs[idx].shm {
            if shm.width == width && shm.height == height {
                return Ok(());
            }
        }
        let argb8888: u32 = wl_shm::Format::Argb8888.into();
        if !self.state.shm_formats.is_empty() && !self.state.shm_formats.contains(&argb8888) {
            return Err("compositor wl_shm does not advertise ARGB8888".into());
        }
        let bytes = crate::decode::checked_frame_bytes(width, height)?;
        let total = bytes.checked_mul(SLOTS).ok_or("SHM pool size overflow")?;
        if total > 512 * 1024 * 1024 {
            return Err(format!(
                "SHM pool of {total} bytes exceeds the 512 MiB limit"
            ));
        }
        if self.retained_shm_bytes().saturating_add(total as u64) > MAX_RETIRED_POOL_BYTES {
            return Err(
                "retired SHM buffer retention limit reached; waiting for compositor release".into(),
            );
        }
        let total_i32 = checked_i32(total, "SHM pool size")?;
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        let stride_i32 = checked_i32(
            (width as usize)
                .checked_mul(4)
                .ok_or("SHM stride overflow")?,
            "SHM stride",
        )?;
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while resizing SHM pool")?;
        let generation = self.state.outputs[idx].next_generation;
        self.state.outputs[idx].next_generation = generation.saturating_add(1);
        let shm_global = self.state.shm.clone().ok_or("no wl_shm")?;
        let file = tempfile::tempfile().map_err(|e| format!("shm file: {e}"))?;
        file.set_len(total as u64)
            .map_err(|e| format!("shm size: {e}"))?;
        let pool = shm_global.create_pool(file.as_fd(), total_i32, &self.qh, ());
        let make = |slot: usize| -> Result<wl_buffer::WlBuffer, String> {
            let offset = slot
                .checked_mul(bytes)
                .ok_or("SHM buffer offset overflow")?;
            let offset_i32 = checked_i32(offset, "SHM buffer offset")?;
            Ok(pool.create_buffer(
                offset_i32,
                width_i32,
                height_i32,
                stride_i32,
                wl_shm::Format::Argb8888,
                &self.qh,
                SlotTag {
                    output_id,
                    slot,
                    generation,
                    gpu: false,
                },
            ))
        };
        let mut created = Vec::with_capacity(SLOTS);
        for slot in 0..SLOTS {
            match make(slot) {
                Ok(buffer) => created.push(buffer),
                Err(e) => {
                    for buffer in created {
                        buffer.destroy();
                    }
                    pool.destroy();
                    return Err(e);
                }
            }
        }
        let buffers: [wl_buffer::WlBuffer; SLOTS] = match created.try_into() {
            Ok(buffers) => buffers,
            Err(created) => {
                for buffer in created {
                    buffer.destroy();
                }
                pool.destroy();
                return Err("SHM buffer array size mismatch".into());
            }
        };
        let Some(idx) = self.index_of(output_id) else {
            for buffer in buffers {
                buffer.destroy();
            }
            pool.destroy();
            return Err("output removed during SHM pool creation".into());
        };
        if let Some(old) = self.state.outputs[idx].shm.take() {
            self.state.outputs[idx].retired_shm.push(old);
        }
        self.state.outputs[idx].shm = Some(ShmSlots {
            file,
            pool,
            buffers,
            released: [true; SLOTS],
            next: 0,
            width,
            height,
            generation,
        });
        self.reap_retired();
        Ok(())
    }
}

use super::*;

impl Live {
    pub(super) fn flush(&mut self) -> Result<(), String> {
        // Pushing pending requests to the compositor without waiting.
        match self.conn.flush() {
            Ok(()) => Ok(()),
            Err(e) => {
                // The connection is gone (compositor restart, lost socket).
                // Report it: `status` must stop claiming the wallpaper engine is
                // ready. There is no reconnect; a restart re-creates the backend.
                self.ready = false;
                Err(format!("flush: {e}"))
            }
        }
    }

    /// Bounded wayland roundtrip: equivalent to `EventQueue::roundtrip` but
    /// uses `wl_display.sync` plus a poll deadline, so a wedged compositor
    /// cannot block the paint thread indefinitely.
    #[cfg(feature = "gpu")]
    pub(super) fn roundtrip_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.state.roundtrip_done = false;
        let _callback = self.conn.display().sync(&self.qh, ());
        loop {
            if let Err(e) = self.conn.flush() {
                self.ready = false;
                return Err(format!("roundtrip flush: {e}"));
            }
            if self.state.roundtrip_done {
                return Ok(());
            }
            match self.queue.dispatch_pending(&mut self.state) {
                Ok(_) => {}
                Err(e) => {
                    self.ready = false;
                    return Err(format!("roundtrip dispatch: {e}"));
                }
            }
            if self.state.roundtrip_done {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for Wayland roundtrip".into());
            }
            let remaining = deadline.saturating_duration_since(now);
            if let Some(guard) = self.conn.prepare_read() {
                let mut pfd = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let timeout_ms = remaining.as_millis().clamp(1, 50) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        self.ready = false;
                        return Err(format!("roundtrip poll: {err}"));
                    }
                } else if rc > 0 {
                    if let Err(e) = guard.read() {
                        if !matches!(&e, wayland_client::backend::WaylandError::Io(io)
                            if io.kind() == std::io::ErrorKind::WouldBlock)
                        {
                            self.ready = false;
                            return Err(format!("roundtrip read: {e}"));
                        }
                    }
                }
            } else {
                self.queue.dispatch_pending(&mut self.state).map_err(|e| {
                    self.ready = false;
                    format!("roundtrip dispatch: {e}")
                })?;
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Collect whatever the compositor already sent (buffer releases) without
    /// blocking. Used to find a free slot between animation frames.
    pub(super) fn pump(&mut self) {
        // `dispatch_pending` only drains events that were already read from the
        // socket into the queue; buffer `release` events arrive over the socket,
        // so without this read every slot stayed "busy" forever and each frame
        // paid the full [`SLOT_WAIT`] timeout before reusing a buffer the
        // compositor might still be sampling. `ReadEventsGuard::read` returns
        // `WouldBlock` when nothing is pending, so this stays non-blocking.
        if let Some(guard) = self.conn.prepare_read() {
            if let Err(e) = guard.read() {
                if !matches!(&e, wayland_client::backend::WaylandError::Io(io)
                    if io.kind() == std::io::ErrorKind::WouldBlock)
                {
                    self.ready = false;
                }
            }
        }
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            self.ready = false;
        }
        if self.conn.flush().is_err() {
            self.ready = false;
        }
        self.reap_retired();
    }

    pub(super) fn reset_surface(&mut self, output_id: u64) {
        let Some(idx) = self.index_of(output_id) else {
            return;
        };
        #[cfg(feature = "gpu")]
        {
            self.state.outputs[idx].sync = None;
            if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
                self.state.outputs[idx].retired_gpu.push(old);
            }
        }
        if let Some(old) = self.state.outputs[idx].shm.take() {
            self.state.outputs[idx].retired_shm.push(old);
        }
        if let Some(layer) = self.state.outputs[idx].layer.take() {
            layer.destroy();
        }
        if let Some(surface) = self.state.outputs[idx].surface.take() {
            surface.destroy();
        }
        self.state.outputs[idx].configured = false;
        self.state.outputs[idx].callback_pending = false;
        self.state.outputs[idx].callback_done = false;
        self.state.outputs[idx].callback_pending_since = None;
        self.state.outputs[idx].callback_timed_out = false;
    }

    /// Dispatch with a real deadline: poll the Wayland fd after preparing the
    /// read guard instead of `blocking_dispatch`, which ignores timeouts.
    pub(super) fn dispatch_until(&mut self, deadline: Instant) -> Result<(), String> {
        loop {
            match self.queue.dispatch_pending(&mut self.state) {
                Ok(n) if n > 0 => return Ok(()),
                Ok(_) => {}
                Err(e) => {
                    self.ready = false;
                    return Err(format!("dispatch: {e}"));
                }
            }
            if let Err(e) = self.conn.flush() {
                self.ready = false;
                return Err(format!("flush: {e}"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for layer-surface configure".into());
            }
            let remaining = deadline.saturating_duration_since(now);
            if let Some(guard) = self.conn.prepare_read() {
                let mut pfd = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if rc < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    self.ready = false;
                    return Err(format!("poll: {e}"));
                }
                if rc == 0 {
                    continue;
                }
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(io))
                        if io.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        self.ready = false;
                        return Err(format!("read: {e}"));
                    }
                }
            } else {
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
            }
        }
    }

    pub(super) fn ensure_surface(&mut self, output_id: u64) -> Result<(), String> {
        let idx = self
            .index_of(output_id)
            .ok_or("unknown output for surface")?;
        if self.state.outputs[idx].surface.is_some() && self.state.outputs[idx].configured {
            return Ok(());
        }
        if self.state.outputs[idx].surface.is_some() {
            self.reset_surface(output_id);
        }
        let idx = self
            .index_of(output_id)
            .ok_or("output removed before surface creation")?;
        self.state.outputs[idx].closed = false;
        #[cfg(feature = "gpu")]
        {
            self.state.outputs[idx].gpu_disabled = false;
        }
        let compositor = self.state.compositor.clone().ok_or("no wl_compositor")?;
        let shell = self.state.layer_shell.clone().ok_or("no layer shell")?;
        let wl = self.state.outputs[idx].wl.clone();
        let surface = compositor.create_surface(&self.qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            Some(&wl),
            zwlr_layer_shell_v1::Layer::Background,
            "lugwall".to_string(),
            &self.qh,
            (),
        );
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        surface.commit();
        self.state.outputs[idx].surface = Some(surface);
        self.state.outputs[idx].layer = Some(layer);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let Some(idx) = self.index_of(output_id) else {
                return Err("output removed while waiting for configure".into());
            };
            if self.state.outputs[idx].configured {
                return Ok(());
            }
            if self.state.outputs[idx].closed {
                self.reset_surface(output_id);
                return Err("layer surface closed while waiting for configure".into());
            }
            if Instant::now() >= deadline {
                self.reset_surface(output_id);
                return Err("timed out waiting for layer-surface configure".into());
            }
            if let Err(e) = self.dispatch_until(deadline) {
                self.reset_surface(output_id);
                return Err(e);
            }
        }
    }
}

use super::*;

impl Engine {
    /// Keep native decoder sessions alive for every animated media path still
    /// referenced by an active transition or the completed top layer. Old
    /// sources remain decoded until their outgoing transition releases them.
    pub(crate) fn reconcile_playback(&self, monitor: &str, handle: &Arc<Mutex<OutputRuntime>>) {
        let (referenced, existing, completed_path) = {
            let out = locks::lock(handle);
            let mut referenced = BTreeSet::<String>::new();
            for t in &out.active {
                if !matches!(t.state, TransitionState::Created | TransitionState::Running) {
                    continue;
                }
                if t.source.animated && !t.source.path.is_empty() {
                    referenced.insert(t.source.path.clone());
                }
                if t.destination.animated && !t.destination.path.is_empty() {
                    referenced.insert(t.destination.path.clone());
                }
            }
            if let Some(layer) = &out.completed_top {
                if layer.snapshot.animated && !layer.snapshot.path.is_empty() {
                    referenced.insert(layer.snapshot.path.clone());
                }
            }
            (
                referenced,
                out.playback.keys().cloned().collect::<Vec<_>>(),
                out.completed_top
                    .as_ref()
                    .filter(|layer| layer.snapshot.animated)
                    .map(|layer| layer.snapshot.path.clone()),
            )
        };
        let mut to_stop = Vec::new();
        let mut to_play = Vec::new();
        {
            let mut out = locks::lock(handle);
            for path in &referenced {
                // A recorded failure stays visible in diagnostics; do not
                // silently respawn a broken session every paint step.
                if !out.playback.contains_key(path) {
                    to_play.push(path.clone());
                }
            }
            for path in existing {
                if !referenced.contains(&path) {
                    out.playback.remove(&path);
                    out.live_frames.remove(&path);
                    to_stop.push(path);
                }
            }
            out.playing_path = completed_path;
        }
        for path in to_play {
            match self.player.play(monitor, &path) {
                Ok(()) => {
                    let mut out = locks::lock(handle);
                    out.playback.insert(
                        path,
                        PlaybackRuntime {
                            started: true,
                            ..PlaybackRuntime::default()
                        },
                    );
                }
                Err(e) => {
                    eprintln!("lugwall: native playback failed on {monitor} ({path}): {e}");
                    locks::lock(&self.counters).playback_errors += 1;
                    let mut out = locks::lock(handle);
                    out.playback.insert(
                        path,
                        PlaybackRuntime {
                            started: false,
                            error: Some(e.to_string()),
                            ..PlaybackRuntime::default()
                        },
                    );
                }
            }
        }
        for path in to_stop {
            self.player.stop_path(monitor, &path);
        }
    }

    /// Drain decoder output without blocking, advance each media timeline and
    /// publish newly due frames to the output and active snapshots.
    pub(crate) fn poll_playback(
        &self,
        monitor: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
    ) {
        let keys: Vec<String> = {
            let out = locks::lock(handle);
            out.playback
                .iter()
                .filter(|(_, rt)| rt.started && rt.error.is_none() && rt.pending.is_empty())
                .map(|(path, _)| path.clone())
                .collect()
        };
        let mut polled = Vec::new();
        for path in &keys {
            let events = self.player.poll(monitor, path);
            if !events.is_empty() {
                polled.push((path.clone(), events));
            }
        }
        let mut due_frames: Vec<(String, Arc<Decoded>)> = Vec::new();
        {
            let mut out = locks::lock(handle);
            for (path, events) in polled {
                let Some(rt) = out.playback.get_mut(&path) else {
                    continue;
                };
                for event in events {
                    match event {
                        PlaybackEvent::Frame(frame) => {
                            if rt.origin.is_none() {
                                let back = Duration::from_micros(frame.pts_us.max(0) as u64);
                                rt.origin = Some(now.checked_sub(back).unwrap_or(now));
                            }
                            rt.frames_decoded = rt.frames_decoded.saturating_add(1);
                            locks::lock(&self.counters).playback_frames_decoded += 1;
                            while !rt.pending.is_empty() {
                                rt.pending.pop_front();
                                rt.frames_dropped = rt.frames_dropped.saturating_add(1);
                                locks::lock(&self.counters).playback_frames_dropped += 1;
                            }
                            rt.last_frame_pts_us = Some(frame.pts_us);
                            rt.pending.push_back(QueuedPlaybackFrame {
                                image: frame.image,
                                pts_us: frame.pts_us,
                            });
                        }
                        PlaybackEvent::Error(message) => {
                            if rt.error.is_none() {
                                eprintln!(
                                    "lugwall: native playback error on {monitor} ({path}): {message}"
                                );
                                rt.error = Some(message);
                                rt.started = false;
                                let dropped = rt.pending.len() as u64;
                                if dropped > 0 {
                                    rt.pending.clear();
                                    rt.frames_dropped = rt.frames_dropped.saturating_add(dropped);
                                    locks::lock(&self.counters).playback_frames_dropped += dropped;
                                }
                                rt.next_due = None;
                                locks::lock(&self.counters).playback_errors += 1;
                            }
                        }
                    }
                }
            }
            // A decoder can die without delivering a frame (channel closed);
            // surface that as an error instead of leaving playback frozen.
            let dead: Vec<String> = keys
                .iter()
                .filter(|path| !self.player.session_running(monitor, path))
                .cloned()
                .collect();
            for path in dead {
                if let Some(rt) = out.playback.get_mut(&path) {
                    if rt.started && rt.error.is_none() {
                        eprintln!(
                            "lugwall: native playback stopped unexpectedly on {monitor} ({path})"
                        );
                        rt.started = false;
                        rt.error = Some("decoder stopped unexpectedly".into());
                        rt.next_due = None;
                        locks::lock(&self.counters).playback_errors += 1;
                    }
                }
            }
            for (path, rt) in out.playback.iter_mut() {
                if !rt.started {
                    continue;
                }
                let origin = rt.origin.unwrap_or(now);
                let mut latest_due = None;
                while let Some(front) = rt.pending.front() {
                    let due_at = origin + Duration::from_micros(front.pts_us.max(0) as u64);
                    if due_at > now {
                        break;
                    }
                    let frame = rt.pending.pop_front().expect("front checked");
                    if latest_due.replace(frame).is_some() {
                        rt.frames_dropped = rt.frames_dropped.saturating_add(1);
                        locks::lock(&self.counters).playback_frames_dropped += 1;
                    }
                }
                if let Some(frame) = latest_due {
                    due_frames.push((path.clone(), frame.image));
                }
                rt.next_due = rt
                    .pending
                    .front()
                    .map(|front| origin + Duration::from_micros(front.pts_us.max(0) as u64));
            }
        }
        for (path, image) in due_frames {
            let (w, h) = self
                .output_size(monitor)
                .unwrap_or((image.width, image.height));
            let renderer = self.renderer();
            // When the decoder already produced the output resolution and the
            // frame is no longer shared, move its pixel vector straight into
            // the CPU frame instead of copying a full 1080p/4K image per tick.
            let frame = if renderer.kind() == RendererKind::Cpu
                && image.width == w
                && image.height == h
            {
                match Arc::try_unwrap(image) {
                    Ok(decoded) => Arc::new(Frame::Cpu(Arc::new(decoded.rgba))),
                    Err(image) => match renderer.cover_fit(&image, w, h) {
                        Ok(frame) => Arc::new(frame),
                        Err(e) => {
                            debug_log(&format!("playback frame fit failed on {monitor}: {e}"));
                            if let Some(rt) = locks::lock(handle).playback.get_mut(&path) {
                                rt.frames_dropped = rt.frames_dropped.saturating_add(1);
                                locks::lock(&self.counters).playback_frames_dropped += 1;
                            }
                            self.player.frame_consumed(monitor, &path);
                            continue;
                        }
                    },
                }
            } else {
                match renderer.cover_fit(&image, w, h) {
                    Ok(frame) => Arc::new(frame),
                    Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                        self.disable_gpu(&e.to_string());
                        let renderer = self.renderer();
                        match renderer.cover_fit(&image, w, h) {
                            Ok(frame) => Arc::new(frame),
                            Err(e) => {
                                debug_log(&format!("playback frame fit failed on {monitor}: {e}"));
                                if let Some(rt) = locks::lock(handle).playback.get_mut(&path) {
                                    rt.frames_dropped = rt.frames_dropped.saturating_add(1);
                                    locks::lock(&self.counters).playback_frames_dropped += 1;
                                }
                                self.player.frame_consumed(monitor, &path);
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        debug_log(&format!("playback frame fit failed on {monitor}: {e}"));
                        if let Some(rt) = locks::lock(handle).playback.get_mut(&path) {
                            rt.frames_dropped = rt.frames_dropped.saturating_add(1);
                            locks::lock(&self.counters).playback_frames_dropped += 1;
                        }
                        self.player.frame_consumed(monitor, &path);
                        continue;
                    }
                }
            };
            {
                let mut out = locks::lock(handle);
                out.live_frames.insert(path.clone(), Arc::clone(&frame));
                for t in &mut out.active {
                    if t.source.animated && t.source.path == path {
                        t.source.frame = Some(Arc::clone(&frame));
                    }
                    if t.destination.animated && t.destination.path == path {
                        t.destination.frame = Some(Arc::clone(&frame));
                    }
                }
                let is_top = out
                    .completed_top
                    .as_ref()
                    .is_some_and(|layer| layer.snapshot.path == path && layer.snapshot.animated);
                if is_top {
                    out.live_pending_present = true;
                }
            }
            // The frame is now owned by the output/active-transition snapshot
            // (one live frame) and the worker may decode the next timestamp.
            // Presentation still gates what reaches the compositor; acking on
            // consumption keeps playback progressing while a transition covers
            // the layer without piing frames up in the decoder channel.
            self.player.frame_consumed(monitor, &path);
        }
    }

    /// Earliest time the paint loop should call `step_presentations` again.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        let mut earliest: Option<Instant> = None;
        let mut consider = |at: Instant| {
            earliest = Some(match earliest {
                Some(current) => current.min(at),
                None => at,
            });
        };
        for handle in handles {
            let out = locks::lock(&handle);
            if out.needs_fallback_present {
                consider(now);
            }
            if let Some(retry) = out.retry_at {
                consider(retry);
            }
            if !out.pending.is_empty() {
                let head_admissible = out
                    .pending
                    .values()
                    .next()
                    .map(|p| match p.prepared.as_ref() {
                        Some(Ok(_)) => self.pending_head_fits_budget(&out),
                        Some(Err(_)) => true,
                        None => false,
                    })
                    .unwrap_or(false);
                if head_admissible && out.active.len() < MAX_ACTIVE_TRANSITIONS_PER_OUTPUT {
                    consider(now);
                }
            }
            let completed_seq = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id)
                .unwrap_or(0);
            let top_active_seq = out
                .active
                .iter()
                .filter(|t| matches!(t.state, TransitionState::Created | TransitionState::Running))
                .map(|t| t.sequence_id)
                .max();
            let visible_seq = top_active_seq.filter(|s| *s > completed_seq);
            for t in &out.active {
                if !matches!(t.state, TransitionState::Created | TransitionState::Running) {
                    continue;
                }
                let occluded = out.active.iter().any(|x| {
                    x.sequence_id > t.sequence_id
                        && matches!(x.state, TransitionState::Created | TransitionState::Running)
                }) || completed_seq > t.sequence_id;
                if t.terminal_frame_rendered && occluded {
                    consider(now);
                }
                if let Some(start) = t.started_at {
                    let end = start + t.duration;
                    let progress = t.progress_at(now);
                    let final_due = progress >= 1.0 || t.duration.is_zero();
                    let wants_present = Some(t.sequence_id) == visible_seq
                        && (t.terminal_frame_rendered || (t.front.is_some() && !t.front_presented));
                    if final_due && !t.terminal_frame_rendered {
                        consider(now);
                    } else if !final_due {
                        consider(t.next_due.max(now));
                    } else if end > now && !t.terminal_frame_rendered {
                        consider(end);
                    }
                    if wants_present && out.retry_at.is_none() {
                        consider(now);
                    }
                } else {
                    if t.front.is_none() || (!t.duration.is_zero() && occluded) {
                        consider(now);
                    }
                    let wants_present = Some(t.sequence_id) == visible_seq
                        && (t.terminal_frame_rendered || (t.front.is_some() && !t.front_presented));
                    if wants_present && out.retry_at.is_none() {
                        consider(now);
                    }
                }
            }
            if out.live_pending_present && out.retry_at.is_none() {
                consider(now);
            }
            for rt in out.playback.values() {
                if let Some(due) = rt.next_due {
                    consider(due.max(now));
                }
            }
        }
        earliest
    }

    pub fn diagnostics(&self) -> EngineDiagnostics {
        let now = *locks::lock(&self.last_step);
        let mut outputs = BTreeMap::new();
        let mut prep_in_flight = 0usize;
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let map = locks::lock(&self.outputs);
            map.iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        for (name, handle) in handles {
            let out = locks::lock(&handle);
            prep_in_flight += out
                .pending
                .values()
                .filter(|p| p.prepared.is_none())
                .count();
            let mut active_transitions = out
                .active
                .iter()
                .map(|t| t.diagnostics(now, self.epoch))
                .collect::<Vec<_>>();
            if let Some(presenting) = &out.presenting {
                active_transitions.push(presenting.clone());
                active_transitions.sort_by_key(|t| t.sequence_id);
            }
            let playback_paths: Vec<String> = out.playback.keys().cloned().collect();
            let mut playback_sessions = Vec::new();
            for (path, rt) in &out.playback {
                let pending_bytes: usize = rt.pending.iter().map(|f| f.image.rgba.len()).sum();
                let origin_ms = rt
                    .origin
                    .map(|at| at.saturating_duration_since(self.epoch).as_millis() as u64)
                    .unwrap_or(0);
                let next_due_ms = rt
                    .next_due
                    .map(|at| at.saturating_duration_since(self.epoch).as_millis() as u64)
                    .unwrap_or(0);
                playback_sessions.push(PlaybackSessionDiagnostics {
                    path: path.clone(),
                    started: rt.started,
                    decoder_running: self.player.session_running(&name, path),
                    frames_decoded: rt.frames_decoded,
                    frames_presented: rt.frames_presented,
                    frames_dropped: rt.frames_dropped,
                    pending_frames: rt.pending.len(),
                    pending_bytes,
                    last_frame_pts_us: rt.last_frame_pts_us,
                    origin_ms,
                    next_due_ms,
                    error: rt.error.clone(),
                });
            }
            let active_decoder_sessions = playback_sessions
                .iter()
                .filter(|s| s.decoder_running)
                .count();
            let live_frame_paths: Vec<String> = out.live_frames.keys().cloned().collect();
            let live_frame_bytes: usize = out
                .live_frames
                .values()
                .map(|frame| match frame.as_ref() {
                    Frame::Cpu(bytes) => bytes.len(),
                    #[cfg(feature = "gpu")]
                    Frame::Gpu(tex) => (tex.width() as usize)
                        .saturating_mul(tex.height() as usize)
                        .saturating_mul(4),
                })
                .sum();
            let pool_stats = self.backend.output_pool_stats(&name);
            let playback_frames_decoded: u64 =
                out.playback.values().map(|rt| rt.frames_decoded).sum();
            let playback_frames_presented: u64 =
                out.playback.values().map(|rt| rt.frames_presented).sum();
            let playback_frames_dropped: u64 =
                out.playback.values().map(|rt| rt.frames_dropped).sum();
            let playback_errors: Vec<String> = out
                .playback
                .values()
                .filter_map(|rt| rt.error.clone())
                .collect();
            outputs.insert(
                name,
                OutputDiagnostics {
                    output_id: out.output_id.clone(),
                    active_transitions,
                    pending_transitions: out.pending.len(),
                    last_received_sequence: out.last_received_sequence,
                    last_activated_sequence: out.last_activated_sequence,
                    last_completed_sequence: out.last_completed_sequence,
                    requested_workspace: out.requested_workspace.clone(),
                    presented_workspace: out.presented_workspace.clone(),
                    presented_wallpaper: out.presented_path.clone(),
                    presented_sequence: out.presented_sequence,
                    incomplete: out.incomplete,
                    frame_callback_ready: out.last_frame_ready,
                    presentation_backpressure: out.retry_at.is_some(),
                    playing_path: out.playing_path.clone(),
                    playback_paths,
                    playback_sessions,
                    active_decoder_sessions,
                    live_frame_paths,
                    live_frame_bytes,
                    live_shm_pool_bytes: pool_stats.live_shm_bytes,
                    retired_shm_pool_bytes: pool_stats.retired_shm_bytes,
                    graveyard_shm_pool_bytes: pool_stats.graveyard_shm_bytes,
                    live_gpu_pool_bytes: pool_stats.live_gpu_bytes,
                    retired_gpu_pool_bytes: pool_stats.retired_gpu_bytes,
                    graveyard_gpu_pool_bytes: pool_stats.graveyard_gpu_bytes,
                    frame_callbacks_outstanding: pool_stats.frame_callbacks_outstanding,
                    callback_timed_out: pool_stats.callback_timed_out,
                    playback_frames_decoded,
                    playback_frames_presented,
                    playback_frames_dropped,
                    playback_errors,
                    active_peak: out.active_peak,
                    active_render_targets: out
                        .active
                        .iter()
                        .map(|t| {
                            usize::from(t.front.is_some())
                                + usize::from(t.scratch.is_some())
                                + usize::from(t.recycle.is_some())
                        })
                        .sum(),
                    active_frame_bytes: out.active_reserved_bytes(),
                    pending_prepared_bytes: out.pending_prepared_bytes,
                    pending_prep_reserved_bytes: out.pending_prep_scheduled_bytes,
                    playback_pending_frames: out.playback.values().map(|rt| rt.pending.len()).sum(),
                    playback_pending_bytes: out
                        .playback
                        .values()
                        .flat_map(|rt| rt.pending.iter())
                        .map(|frame| frame.image.rgba.len())
                        .sum(),
                },
            );
        }
        EngineDiagnostics {
            outputs,
            counters: locks::lock(&self.counters).clone(),
            prep_in_flight,
        }
    }

    pub fn active_transitions(&self, monitor: &str) -> Vec<TransitionDiagnostics> {
        let now = *locks::lock(&self.last_step);
        let Some(handle) = self.get_output_handle(monitor) else {
            return Vec::new();
        };
        let out = locks::lock(&handle);
        let mut active = out
            .active
            .iter()
            .map(|t| t.diagnostics(now, self.epoch))
            .collect::<Vec<_>>();
        if let Some(presenting) = &out.presenting {
            active.push(presenting.clone());
            active.sort_by_key(|t| t.sequence_id);
        }
        active
    }
}

use super::*;

impl Engine {
    fn recycle_scratch(t: &mut ActiveTransition) {
        if t.scratch.is_some() {
            t.recycle = None;
            return;
        }
        if let Some(old) = t.recycle.take() {
            match Arc::try_unwrap(old) {
                Ok(frame) => t.scratch = Some(frame),
                Err(arc) => t.recycle = Some(arc),
            }
        }
    }

    /// Render one independent animation frame into the transition's own
    /// scratch target, then make it the transition's latest rendered frame.
    /// No output/surface state is touched here; composition happens later.
    fn render_transition_frame(
        &self,
        t: &mut ActiveTransition,
        old_frame: &Frame,
        new_frame: &Frame,
        progress: f64,
        now: Instant,
    ) -> Result<(), (String, bool)> {
        Self::recycle_scratch(t);
        let renderer = self.renderer();
        if t.scratch.is_none() {
            match renderer.create_target(t.width, t.height) {
                Ok(frame) => t.scratch = Some(frame),
                Err(e) => {
                    let gpu = is_gpu_render_error(&e) && renderer.kind() == RendererKind::Gpu;
                    return Err((e.to_string(), gpu));
                }
            }
        }
        let render_result = {
            let Some(job) = t.render.as_mut() else {
                return Err(("missing transition renderer".into(), false));
            };
            let Some(scratch) = t.scratch.as_mut() else {
                return Err(("missing transition target".into(), false));
            };
            job.render(scratch, old_frame, new_frame, progress)
        };
        if let Err(e) = render_result {
            let gpu = is_gpu_render_error(&e) && renderer.kind() == RendererKind::Gpu;
            return Err((e.to_string(), gpu));
        }
        let frame = t.scratch.take().expect("rendered target");
        let new_front = Arc::new(frame);
        if let Some(old) = t.front.replace(Arc::clone(&new_front)) {
            match Arc::try_unwrap(old) {
                Ok(frame) => {
                    if t.scratch.is_none() {
                        t.scratch = Some(frame);
                    }
                }
                Err(arc) => t.recycle = Some(arc),
            }
        }
        t.rendered_frames = t.rendered_frames.saturating_add(1);
        t.last_frame_at = Some(now);
        t.last_reported_progress = progress;
        t.front_presented = false;
        if progress >= 1.0 || t.duration.is_zero() {
            t.terminal_frame_rendered = true;
            t.next_due = now;
        } else {
            t.next_due = t.next_sample_deadline(now);
        }
        Ok(())
    }

    pub(crate) fn advance_and_present(
        &self,
        name: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let ready = self.backend.frame_ready(name);
        {
            let mut out = locks::lock(handle);
            out.last_frame_ready = ready;
        }

        // Phase 1: every active transition advances its own clock and renders
        // its due frame independently, whether it is visible or occluded by a
        // newer opaque layer. One transition is removed at a time so no output
        // or global lock is held across renderer work.
        loop {
            let next = {
                let mut out = locks::lock(handle);
                let mut due = None;
                for (index, t) in out.active.iter().enumerate() {
                    if t.state != TransitionState::Running {
                        continue;
                    }
                    let progress = t.progress_at(now);
                    let final_due = progress >= 1.0 || t.duration.is_zero();
                    let due_now = if final_due {
                        !t.terminal_frame_rendered
                    } else {
                        now >= t.next_due
                    };
                    if due_now {
                        due = Some((index, progress, final_due));
                        break;
                    }
                }
                due.map(|(index, progress, final_due)| {
                    let t = out.active.remove(index);
                    let old_frame = if t.source.animated {
                        out.live_frames
                            .get(&t.source.path)
                            .cloned()
                            .or_else(|| t.source.frame.clone())
                    } else {
                        t.source.frame.clone()
                    };
                    let new_frame = if t.destination.animated {
                        out.live_frames
                            .get(&t.destination.path)
                            .cloned()
                            .or_else(|| t.destination.frame.clone())
                    } else {
                        t.destination.frame.clone()
                    };
                    (t, old_frame, new_frame, progress, final_due)
                })
            };
            let Some((mut t, old_frame, new_frame, progress, final_due)) = next else {
                break;
            };
            t.source.frame = old_frame.clone();
            t.destination.frame = new_frame.clone();

            if final_due && t.duration.is_zero() {
                // Instant cuts have no renderer job; the current destination
                // frame (when present) is their terminal frame. Animated cuts
                // may complete without a poster frame and let the first live
                // playback frame reach the screen.
                t.front = new_frame.clone();
                t.front_presented = false;
                t.terminal_frame_rendered = true;
                t.rendered_frames = t.rendered_frames.saturating_add(1);
                t.last_frame_at = Some(now);
                t.last_reported_progress = 1.0;
                t.next_due = now;
            } else if let Err((error, gpu)) = {
                let (tw, th) = (t.width, t.height);
                let new = new_frame.unwrap_or_else(|| {
                    Arc::new(self.renderer().blank(tw, th).expect("validated frame size"))
                });
                let old = old_frame.unwrap_or_else(|| {
                    Arc::new(self.renderer().blank(tw, th).expect("validated frame size"))
                });
                self.render_transition_frame(&mut t, &old, &new, progress, now)
            } {
                self.finish_failed(t, error, gpu, name, handle, now, report);
                continue;
            }

            let seq = t.sequence_id;
            let terminal = t.terminal_frame_rendered;
            let mut pending = Some(t);
            let mut flow = 0u8; // 0 = reinserted, 1 = occluded completion
            {
                let mut out = locks::lock(handle);
                let higher_active = out
                    .active
                    .iter()
                    .any(|x| x.state == TransitionState::Running && x.sequence_id > seq);
                let higher_completed = out
                    .completed_top
                    .as_ref()
                    .is_some_and(|c| c.sequence_id > seq);
                let occluded = higher_active || higher_completed;
                if occluded {
                    pending.as_mut().expect("transition").occluded_frames += 1;
                    locks::lock(&self.counters).occluded_frames += 1;
                    if terminal {
                        flow = 1;
                    } else {
                        out.active.push(pending.take().expect("transition"));
                        out.active.sort_by_key(|x| x.sequence_id);
                    }
                } else {
                    pending.as_mut().expect("transition").composited_frames += 1;
                    locks::lock(&self.counters).composited_frames += 1;
                    out.active.push(pending.take().expect("transition"));
                    out.active.sort_by_key(|x| x.sequence_id);
                }
            }
            if flow == 1 {
                let mut t = pending.take().expect("transition");
                t.state = TransitionState::Completed;
                self.finish_occluded(t, handle, now, report);
            }
        }

        // Phase 2: compose one coherent frame for the output. Layers are
        // ordered oldest -> newest and every layer is full-screen opaque, so
        // the highest-sequence running layer (if newer than completed_top) is
        // the visible layer; otherwise the newest completed layer is the
        // fallback. At most one frame reaches the backend per step.
        enum Presentation {
            None,
            Transition {
                t: Box<ActiveTransition>,
                final_frame: bool,
            },
            LiveFrame {
                layer: CompletedLayer,
                frame: Arc<Frame>,
            },
            Fallback(CompletedLayer),
            CompleteOnly {
                t: Box<ActiveTransition>,
            },
        }
        let mut stall_failed: Option<ActiveTransition> = None;
        let action = {
            let mut out = locks::lock(handle);
            let completed_seq = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id)
                .unwrap_or(0);
            let visible_index = out
                .active
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.state == TransitionState::Running && t.sequence_id > completed_seq
                })
                .max_by_key(|(_, t)| t.sequence_id)
                .map(|(index, _)| index);
            if let Some(index) = visible_index {
                let wants_present = {
                    let t = &out.active[index];
                    t.terminal_frame_rendered || (t.front.is_some() && !t.front_presented)
                };
                if wants_present {
                    let stalled = out.stall_since.is_some_and(|since| {
                        now.saturating_duration_since(since) >= MAX_PRESENTATION_STALL
                    });
                    if stalled {
                        stall_failed = Some(out.active.remove(index));
                        Presentation::None
                    } else if ready {
                        let t = out.active.remove(index);
                        let final_frame = t.terminal_frame_rendered;
                        if t.front.is_none() && t.destination.frame.is_none() {
                            Presentation::CompleteOnly { t: Box::new(t) }
                        } else {
                            Presentation::Transition {
                                t: Box::new(t),
                                final_frame,
                            }
                        }
                    } else {
                        if out.stall_since.is_none() {
                            out.stall_since = Some(now);
                        }
                        out.retry_at = Some(now + FRAME_RETRY);
                        Presentation::None
                    }
                } else {
                    Presentation::None
                }
            } else if out.live_pending_present {
                if !ready {
                    out.retry_at = Some(now + FRAME_RETRY);
                    Presentation::None
                } else if let Some(layer) = out.completed_top.clone() {
                    match out.live_frames.get(&layer.snapshot.path).cloned() {
                        Some(frame) => Presentation::LiveFrame { layer, frame },
                        None => {
                            out.live_pending_present = false;
                            Presentation::None
                        }
                    }
                } else {
                    out.live_pending_present = false;
                    Presentation::None
                }
            } else if out.needs_fallback_present {
                if !ready {
                    if out.stall_since.is_none() {
                        out.stall_since = Some(now);
                    }
                    out.retry_at = Some(now + FRAME_RETRY);
                    Presentation::None
                } else if let Some(layer) = out.completed_top.clone() {
                    out.needs_fallback_present = false;
                    Presentation::Fallback(layer)
                } else {
                    out.needs_fallback_present = false;
                    Presentation::None
                }
            } else {
                Presentation::None
            }
        };

        if let Some(t) = stall_failed {
            self.finish_failed(
                t,
                "presentation stalled for 5s".into(),
                false,
                name,
                handle,
                now,
                report,
            );
            return;
        }

        match action {
            Presentation::None => {}
            Presentation::LiveFrame { layer, frame } => {
                let (w, h) = self.output_size(name).unwrap_or((0, 0));
                let path = layer.snapshot.path.clone();
                match self.backend.present_frame(name, &frame, w, h) {
                    Ok(()) => {
                        {
                            let mut out = locks::lock(handle);
                            out.presented_frame = None;
                            out.presented_path = Some(layer.snapshot.path.clone());
                            out.presented_workspace = layer.snapshot.workspace.clone();
                            out.presented_workspace_id = layer.snapshot.workspace_id;
                            out.presented_sequence = Some(layer.sequence_id);
                            out.presented_animated = layer.snapshot.animated;
                            out.presented_palette_path = layer.snapshot.palette_path.clone();
                            out.incomplete = false;
                            out.retry_at = None;
                            out.stall_since = None;
                            out.live_pending_present = false;
                            // The compositor holds its own reference to the
                            // SHM/DMA-BUF buffer now. Release the CPU frame
                            // reference so the decoder can reuse one frame
                            // worth of memory while continuous playback runs.
                            out.live_frames.remove(&layer.snapshot.path);
                            if let Some(rt) = out.playback.get_mut(&layer.snapshot.path) {
                                rt.frames_presented = rt.frames_presented.saturating_add(1);
                            }
                        }
                        {
                            let mut counters = locks::lock(&self.counters);
                            counters.presented_frames += 1;
                            counters.playback_frames_presented += 1;
                        }
                        drop(frame);
                        self.player.frame_consumed(name, &path);
                    }
                    Err(RenderError::Backpressure(_)) => {
                        let mut out = locks::lock(handle);
                        out.retry_at = Some(now + FRAME_RETRY);
                        locks::lock(&self.counters).backpressure_retries += 1;
                    }
                    Err(e) => {
                        {
                            let mut out = locks::lock(handle);
                            out.live_pending_present = false;
                            out.incomplete = true;
                            out.live_frames.remove(&path);
                        }
                        drop(frame);
                        self.player.frame_consumed(name, &path);
                        debug_log(&format!("live playback presentation failed on {name}: {e}"));
                    }
                }
            }
            Presentation::Fallback(layer) => {
                let (w, h) = self.output_size(name).unwrap_or((0, 0));
                let fallback_frame = layer.snapshot.frame.clone().or_else(|| {
                    let pixel_path = if layer.snapshot.animated {
                        self.poster_pixel_path(&layer.snapshot.path)
                    } else {
                        layer.snapshot.path.clone()
                    };
                    self.lazy_frame_from_path(&pixel_path, w, h, &self.renderer())
                });
                let Some(fallback_frame) = fallback_frame else {
                    let mut out = locks::lock(handle);
                    out.incomplete = true;
                    out.needs_fallback_present = false;
                    return;
                };
                match self.backend.present_frame(name, &fallback_frame, w, h) {
                    Ok(()) => {
                        {
                            let mut out = locks::lock(handle);
                            out.presented_frame = None;
                            out.presented_path = Some(layer.snapshot.path.clone());
                            out.presented_workspace = layer.snapshot.workspace.clone();
                            out.presented_workspace_id = layer.snapshot.workspace_id;
                            out.presented_sequence = Some(layer.sequence_id);
                            out.presented_animated = layer.snapshot.animated;
                            out.presented_palette_path = layer.snapshot.palette_path.clone();
                            out.incomplete = false;
                            out.retry_at = None;
                            out.stall_since = None;
                        }
                        locks::lock(&self.counters).presented_frames += 1;
                        report.events.push(EngineEvent::WallpaperCommitted {
                            sequence_id: layer.sequence_id,
                            output_id: name.to_string(),
                            workspace: layer.snapshot.workspace.clone(),
                            workspace_id: layer.snapshot.workspace_id,
                            path: layer.snapshot.path.clone(),
                            palette_path: layer.snapshot.palette_path.clone(),
                            animated: layer.snapshot.animated,
                            presented: true,
                            kind: layer.kind,
                        });
                    }
                    Err(RenderError::Backpressure(_)) => {
                        let mut out = locks::lock(handle);
                        out.needs_fallback_present = true;
                        out.retry_at = Some(now + FRAME_RETRY);
                        if out.stall_since.is_none() {
                            out.stall_since = Some(now);
                        }
                        locks::lock(&self.counters).backpressure_retries += 1;
                    }
                    Err(e) => {
                        let mut out = locks::lock(handle);
                        out.incomplete = true;
                        out.needs_fallback_present = false;
                        debug_log(&format!("fallback presentation failed on {name}: {e}"));
                    }
                }
            }
            Presentation::CompleteOnly { mut t } => {
                t.state = TransitionState::Completed;
                self.finish_completed(*t, false, true, handle, now, report);
            }
            Presentation::Transition { mut t, final_frame } => {
                let (w, h) = (t.width, t.height);
                let frame = if final_frame {
                    t.front
                        .clone()
                        .or_else(|| t.destination.frame.clone())
                        .unwrap_or_else(|| {
                            Arc::new(
                                self.renderer()
                                    .blank(t.width, t.height)
                                    .expect("validated frame size"),
                            )
                        })
                } else {
                    match t.front.as_ref() {
                        Some(frame) => Arc::clone(frame),
                        None => {
                            let mut out = locks::lock(handle);
                            out.active.push(*t);
                            out.active.sort_by_key(|x| x.sequence_id);
                            return;
                        }
                    }
                };
                match self.backend.present_frame(name, &frame, w, h) {
                    Ok(()) => {
                        t.note_presented(now);
                        t.front_presented = true;
                        t.last_reported_progress = t.progress_at(now);
                        if final_frame {
                            let mut t = *t;
                            t.state = TransitionState::Completed;
                            self.finish_completed(t, true, true, handle, now, report);
                        } else {
                            let seq = t.sequence_id;
                            let dest_path = t.destination.path.clone();
                            let dest_ws = t.destination.workspace.clone();
                            let dest_ws_id = t.destination.workspace_id;
                            let dest_animated = t.destination.animated;
                            let dest_palette = t.destination.palette_path.clone();
                            {
                                let mut out = locks::lock(handle);
                                out.presented_frame = None;
                                out.presented_path = Some(dest_path);
                                out.presented_workspace = dest_ws;
                                out.presented_workspace_id = dest_ws_id;
                                out.presented_animated = dest_animated;
                                out.presented_palette_path = dest_palette;
                                out.presented_sequence = Some(seq);
                                out.retry_at = None;
                                out.stall_since = None;
                                // The presented frame is now the backend's
                                // responsibility. Reuse the older front as the
                                // next scratch target instead of retaining two
                                // full-resolution targets per transition.
                                if let Some(previous) = t.front.take() {
                                    match Arc::try_unwrap(previous) {
                                        Ok(frame) => {
                                            if t.scratch.is_none() {
                                                t.scratch = Some(frame);
                                            }
                                        }
                                        Err(arc) => t.recycle = Some(arc),
                                    }
                                }
                                let _ = seq;
                                out.active.push(*t);
                                out.active.sort_by_key(|x| x.sequence_id);
                            }
                            drop(frame);
                            locks::lock(&self.counters).presented_frames += 1;
                        }
                    }
                    Err(RenderError::Backpressure(msg)) => {
                        debug_log(&format!("{name}: presentation backpressure: {msg}"));
                        {
                            let mut out = locks::lock(handle);
                            out.retry_at = Some(now + FRAME_RETRY);
                            if out.stall_since.is_none() {
                                out.stall_since = Some(now);
                            }
                            if final_frame {
                                out.incomplete = true;
                            }
                            out.active.push(*t);
                            out.active.sort_by_key(|x| x.sequence_id);
                        }
                        locks::lock(&self.counters).backpressure_retries += 1;
                    }
                    Err(e) => {
                        let gpu =
                            is_gpu_render_error(&e) && self.renderer().kind() == RendererKind::Gpu;
                        self.finish_failed(*t, e.to_string(), gpu, name, handle, now, report);
                    }
                }
            }
        }
    }

    fn finish_occluded(
        &self,
        t: ActiveTransition,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let update_fallback = {
            let mut out = locks::lock(handle);
            let newer = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id < t.sequence_id)
                .unwrap_or(true);
            if newer {
                out.completed_top = Some(CompletedLayer {
                    sequence_id: t.sequence_id,
                    snapshot: t.destination.metadata(),
                    kind: t.request_kind,
                });
            }
            out.last_completed_sequence = out.last_completed_sequence.max(t.sequence_id);
            newer
        };
        let _ = update_fallback;
        self.record_transition_completed(&t, now, report);
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Completed,
            outcome: Some(SetOutcome {
                monitor: t.output_id.clone(),
                workspace: t.destination.workspace.clone().unwrap_or_default(),
                path: PathBuf::from(&t.destination.path),
                animated: t.destination.animated,
                palette_path: t.destination.palette_path.clone(),
            }),
            error: None,
            kind: t.request_kind,
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
        });
        locks::lock(&self.counters).released_transitions += 1;
    }

    fn record_transition_completed(
        &self,
        t: &ActiveTransition,
        now: Instant,
        report: &mut StepReport,
    ) {
        locks::lock(&self.counters).completed_transitions += 1;
        debug_log(&format!(
            "transition: completed seq={} output={} src_ws={:?} dst_ws={:?} dst={} rendered={} presented={} max_interval={:.1}ms elapsed={:.1}ms kind={:?}",
            t.sequence_id,
            t.output_id,
            t.source.workspace,
            t.destination.workspace,
            t.destination.path,
            t.rendered_frames,
            t.presented_frames,
            t.max_frame_interval
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0),
            now.saturating_duration_since(t.started_at).as_secs_f64() * 1000.0,
            t.request_kind,
        ));
        report.events.push(EngineEvent::TransitionCompleted {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            source_workspace: t.source.workspace.clone(),
            destination_workspace: t.destination.workspace.clone(),
            source_workspace_id: t.source.workspace_id,
            destination_workspace_id: t.destination.workspace_id,
            source_path: t.source.path.clone(),
            destination_path: t.destination.path.clone(),
            palette_path: t.destination.palette_path.clone(),
            animated: t.destination.animated,
            kind: t.request_kind,
            started_at: t.started_at,
            completed_at: now,
            rendered_frames: t.rendered_frames,
            composited_frames: t.composited_frames,
            occluded_frames: t.occluded_frames,
            presented_frames: t.presented_frames,
            terminal_frame_rendered: t.terminal_frame_rendered,
            progress: 1.0,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_completed(
        &self,
        t: ActiveTransition,
        presented: bool,
        emit_commit: bool,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let is_new_top;
        let destination_snapshot = t.destination.metadata();
        {
            let mut out = locks::lock(handle);
            is_new_top = out
                .completed_top
                .as_ref()
                .map(|c| t.sequence_id > c.sequence_id)
                .unwrap_or(true);
            if is_new_top {
                out.completed_top = Some(CompletedLayer {
                    sequence_id: t.sequence_id,
                    snapshot: destination_snapshot.metadata(),
                    kind: t.request_kind,
                });
                out.live_pending_present = false;
                out.latest_destination = Some(destination_snapshot.metadata());
            }
            out.last_completed_sequence = out.last_completed_sequence.max(t.sequence_id);
            out.presented_frame = None;
            out.presented_path = Some(t.destination.path.clone());
            out.presented_workspace = t.destination.workspace.clone();
            out.presented_workspace_id = t.destination.workspace_id;
            out.presented_sequence = Some(t.sequence_id);
            out.presented_animated = t.destination.animated;
            out.presented_palette_path = t.destination.palette_path.clone();
            out.incomplete = false;
            out.retry_at = None;
            out.stall_since = None;
        }
        self.record_transition_completed(&t, now, report);
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Completed,
            outcome: Some(SetOutcome {
                monitor: t.output_id.clone(),
                workspace: t.destination.workspace.clone().unwrap_or_default(),
                path: PathBuf::from(&t.destination.path),
                animated: t.destination.animated,
                palette_path: t.destination.palette_path.clone(),
            }),
            error: None,
            kind: t.request_kind,
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
        });
        locks::lock(&self.counters).released_transitions += 1;
        if emit_commit {
            if presented {
                locks::lock(&self.counters).presented_frames += 1;
            }
            if is_new_top {
                report.events.push(EngineEvent::WallpaperCommitted {
                    sequence_id: t.sequence_id,
                    output_id: t.output_id.clone(),
                    workspace: t.destination.workspace.clone(),
                    workspace_id: t.destination.workspace_id,
                    path: t.destination.path.clone(),
                    palette_path: t.destination.palette_path.clone(),
                    animated: t.destination.animated,
                    presented,
                    kind: t.request_kind,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_failed(
        &self,
        mut t: ActiveTransition,
        error: String,
        gpu_error: bool,
        monitor: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        if gpu_error && self.renderer().kind() == RendererKind::Gpu {
            self.disable_gpu(&error);
            // Fail other active transitions that hold invalid GPU resources.
            self.fail_other_gpu_transitions(monitor, t.sequence_id, now, report);
            // Present this transition's destination as a CPU fallback so the
            // latest accepted wallpaper still reaches the screen.
            if let Ok(cpu_frame) = self.load_cpu_destination(&t) {
                let (w, h) = (t.width, t.height);
                if self
                    .backend
                    .present_frame(monitor, &cpu_frame, w, h)
                    .is_ok()
                {
                    t.state = TransitionState::Completed;
                    t.destination.frame = Some(Arc::clone(&cpu_frame));
                    self.finish_completed(t, true, true, handle, now, report);
                    return;
                }
            }
        }
        t.state = TransitionState::Failed;
        locks::lock(&self.counters).failed_transitions += 1;
        locks::lock(&self.counters).released_transitions += 1;
        debug_log(&format!(
            "transition: failed seq={} output={} dst_ws={:?} dst={} error={} kind={:?}",
            t.sequence_id,
            t.output_id,
            t.destination.workspace,
            t.destination.path,
            error,
            t.request_kind,
        ));
        report.events.push(EngineEvent::TransitionFailed {
            sequence_id: t.sequence_id,
            output_id: monitor.to_string(),
            destination_workspace: t.destination.workspace.clone(),
            destination_workspace_id: t.destination.workspace_id,
            destination_path: t.destination.path.clone(),
            error: error.clone(),
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: monitor.to_string(),
        });
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: monitor.to_string(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Failed,
            outcome: None,
            error: Some(error),
            kind: t.request_kind,
        });
        let mut out = locks::lock(handle);
        out.incomplete = true;
        out.needs_fallback_present = out.completed_top.is_some();
        out.retry_at = Some(now);
    }

    fn load_cpu_destination(&self, t: &ActiveTransition) -> Result<Arc<Frame>, EngineError> {
        let source_path = if t.destination.animated {
            t.destination.palette_path.to_string_lossy().into_owned()
        } else {
            t.destination.path.clone()
        };
        let image = load(&source_path).map_err(EngineError::Decode)?;
        let (w, h) = self
            .output_size(&t.output_id)
            .unwrap_or((t.width, t.height));
        let cpu = CpuRenderer;
        Ok(Arc::new(
            cpu.cover_fit(&image, w, h)
                .map_err(|e| EngineError::Render(e.to_string()))?,
        ))
    }

    fn fail_other_gpu_transitions(
        &self,
        current_monitor: &str,
        current_seq: u64,
        now: Instant,
        report: &mut StepReport,
    ) {
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let outputs = locks::lock(&self.outputs);
            outputs
                .iter()
                .map(|(name, h)| (name.clone(), Arc::clone(h)))
                .collect()
        };
        for (name, handle) in handles {
            let drained: Vec<ActiveTransition> = {
                let mut out = locks::lock(&handle);
                let mut keep = Vec::new();
                let mut drained = Vec::new();
                for t in out.active.drain(..) {
                    if name == current_monitor && t.sequence_id == current_seq {
                        keep.push(t);
                    } else {
                        drained.push(t);
                    }
                }
                out.active = keep;
                if name != current_monitor {
                    out.presented_frame = None;
                    out.completed_top = None;
                    out.incomplete = true;
                }
                drained
            };
            for t in drained {
                self.record_result(RequestResult {
                    sequence_id: t.sequence_id,
                    output_id: name.clone(),
                    workspace: t.destination.workspace.clone(),
                    workspace_id: t.destination.workspace_id,
                    path: t.destination.path.clone(),
                    state: RequestState::Failed,
                    outcome: None,
                    error: Some("GPU fallback".into()),
                    kind: t.request_kind,
                });
                report.events.push(EngineEvent::TransitionFailed {
                    sequence_id: t.sequence_id,
                    output_id: name.clone(),
                    destination_workspace: t.destination.workspace.clone(),
                    destination_workspace_id: t.destination.workspace_id,
                    destination_path: t.destination.path.clone(),
                    error: "GPU fallback".into(),
                });
                locks::lock(&self.counters).failed_transitions += 1;
                locks::lock(&self.counters).released_transitions += 1;
                let _ = now;
            }
        }
    }
}

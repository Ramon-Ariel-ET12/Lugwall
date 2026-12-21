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

    /// Render one animation frame into the transition's scratch target, then
    /// make it the transition's latest rendered frame.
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
        } else if t.started_at.is_some() {
            t.next_due = t.next_sample_deadline(now);
        } else {
            t.next_due = now;
        }
        Ok(())
    }

    /// Keep a superseded transition's accepted destination frame available as
    /// the source of the replacement transition, then drop all other buffers.
    fn remember_superseded_source(out: &mut OutputRuntime, t: &ActiveTransition) {
        if t.request_kind == RequestKind::Preview {
            out.latest_destination = out.completed_top.as_ref().map(|c| c.snapshot.metadata());
            return;
        }
        let frame = if t.front_presented {
            t.front
                .clone()
                .or_else(|| t.destination.frame.clone())
                .or_else(|| t.source.frame.clone())
        } else {
            t.destination
                .frame
                .clone()
                .or_else(|| t.front.clone())
                .or_else(|| t.source.frame.clone())
        };
        let mut snapshot = t.destination.metadata();
        snapshot.frame = frame;
        out.latest_destination = Some(t.destination.metadata());
        out.superseded_source = Some(SupersededSource {
            sequence_id: t.sequence_id,
            snapshot,
            kind: t.request_kind,
        });
    }

    fn discard_taken_transition(
        &self,
        t: ActiveTransition,
        reason: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        report: &mut StepReport,
    ) {
        let mut events = Vec::new();
        {
            let mut out = locks::lock(handle);
            Self::remember_superseded_source(&mut out, &t);
            out.presenting = None;
        }
        self.record_discarded_transition(&t, reason, &mut events);
        report.events.extend(events);
        drop(t);
    }

    pub(crate) fn advance_and_present(
        &self,
        name: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let mut now = self.step_timestamp(now);
        let ready = self.backend.frame_ready(name);
        {
            let mut out = locks::lock(handle);
            out.last_frame_ready = ready;
        }

        // Phase 1: advance the single active transition one due frame. The
        // output lock is dropped while rendering; a newer request arriving in
        // the meantime supersedes the transition instead of resurrecting it.
        let due = {
            let out = locks::lock(handle);
            match out.active.as_ref() {
                Some(t)
                    if matches!(t.state, TransitionState::Created | TransitionState::Running) =>
                {
                    let due_now = if t.started_at.is_none() {
                        if t.duration.is_zero() {
                            !t.terminal_frame_rendered
                        } else {
                            t.front.is_none() && !t.terminal_frame_rendered
                        }
                    } else {
                        let progress = t.progress_at(now);
                        let final_due = progress >= 1.0;
                        if final_due {
                            !t.terminal_frame_rendered
                        } else {
                            now >= t.next_due
                        }
                    };
                    if due_now {
                        let progress = if t.started_at.is_none() && !t.duration.is_zero() {
                            0.0
                        } else {
                            t.progress_at(now)
                        };
                        let final_due = t.duration.is_zero() || progress >= 1.0;
                        Some((progress, final_due))
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some((progress, final_due)) = due {
            let taken = {
                let mut out = locks::lock(handle);
                match out.active.take() {
                    None => None,
                    Some(t) if out.last_received_sequence > t.sequence_id => {
                        drop(out);
                        self.discard_taken_transition(
                            t,
                            "superseded by newer request",
                            handle,
                            report,
                        );
                        None
                    }
                    Some(t) => {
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
                        out.presenting = Some(t.diagnostics(now, self.epoch));
                        Some((t, old_frame, new_frame))
                    }
                }
            };
            if let Some((mut t, old_frame, new_frame)) = taken {
                now = self.step_timestamp(now);
                t.source.frame = old_frame.clone();
                t.destination.frame = new_frame.clone();
                let failed = if final_due && t.duration.is_zero() {
                    t.front = new_frame.clone();
                    t.front_presented = false;
                    t.terminal_frame_rendered = true;
                    t.rendered_frames = t.rendered_frames.saturating_add(1);
                    t.last_frame_at = Some(now);
                    t.last_reported_progress = 1.0;
                    t.next_due = now;
                    None
                } else {
                    let (tw, th) = (t.width, t.height);
                    let new = new_frame.unwrap_or_else(|| {
                        Arc::new(self.renderer().blank(tw, th).expect("validated frame size"))
                    });
                    let old = old_frame.unwrap_or_else(|| {
                        Arc::new(self.renderer().blank(tw, th).expect("validated frame size"))
                    });
                    self.render_transition_frame(&mut t, &old, &new, progress, now)
                        .err()
                };
                let superseded = {
                    let out = locks::lock(handle);
                    out.last_received_sequence > t.sequence_id
                };
                if superseded {
                    self.discard_taken_transition(t, "superseded by newer request", handle, report);
                } else if let Some((error, gpu)) = failed {
                    {
                        let mut out = locks::lock(handle);
                        out.presenting = None;
                    }
                    self.finish_failed(t, error, gpu, name, handle, now, report);
                } else {
                    t.composited_frames = t.composited_frames.saturating_add(1);
                    locks::lock(&self.counters).composited_frames += 1;
                    let mut out = locks::lock(handle);
                    out.presenting = None;
                    out.active = Some(t);
                }
            }
        }

        // Phase 2: present at most one coherent frame for this output.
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
            let active_visible = out.active.as_ref().is_some_and(|t| {
                matches!(t.state, TransitionState::Created | TransitionState::Running)
                    && t.sequence_id > completed_seq
            });
            if active_visible {
                let wants_present = out
                    .active
                    .as_ref()
                    .map(|t| {
                        if t.duration.is_zero() {
                            t.terminal_frame_rendered
                        } else {
                            t.terminal_frame_rendered || (t.front.is_some() && !t.front_presented)
                        }
                    })
                    .unwrap_or(false);
                if wants_present {
                    let stalled = out.stall_since.is_some_and(|since| {
                        now.saturating_duration_since(since) >= MAX_PRESENTATION_STALL
                    });
                    if stalled {
                        stall_failed = out.active.take();
                        Presentation::None
                    } else if ready {
                        let t = out.active.take().expect("checked active");
                        let final_frame = t.terminal_frame_rendered;
                        if t.front.is_none() && t.destination.frame.is_none() {
                            Presentation::CompleteOnly { t: Box::new(t) }
                        } else {
                            out.presenting = Some(t.diagnostics(now, self.epoch));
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
                    }
                    Err(RenderError::Backpressure(_)) => {
                        let mut out = locks::lock(handle);
                        out.retry_at = Some(now + FRAME_RETRY);
                        locks::lock(&self.counters).backpressure_retries += 1;
                    }
                    Err(e) => {
                        let message = e.to_string();
                        {
                            let mut out = locks::lock(handle);
                            out.live_pending_present = false;
                            out.incomplete = true;
                            out.live_frames.remove(&path);
                            if let Some(rt) = out.playback.get_mut(&path) {
                                if rt.error.is_none() {
                                    rt.error = Some(format!("presentation failed: {message}"));
                                    rt.frames_dropped = rt.frames_dropped.saturating_add(1);
                                    let mut counters = locks::lock(&self.counters);
                                    counters.playback_errors += 1;
                                    counters.playback_frames_dropped += 1;
                                }
                            }
                        }
                        drop(frame);
                        debug_log(&format!(
                            "live playback presentation failed on {name}: {message}"
                        ));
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
                let superseded = {
                    let out = locks::lock(handle);
                    out.last_received_sequence > t.sequence_id
                };
                if superseded {
                    self.discard_taken_transition(
                        *t,
                        "superseded by newer request",
                        handle,
                        report,
                    );
                } else {
                    t.state = TransitionState::Completed;
                    let stamp = self.step_timestamp(now);
                    self.finish_completed(*t, false, true, handle, stamp, report);
                }
            }
            Presentation::Transition { mut t, final_frame } => {
                now = self.step_timestamp(now);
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
                            out.presenting = None;
                            out.active = Some(*t);
                            return;
                        }
                    }
                };
                let submitted_at = self.step_timestamp(now);
                match self.backend.present_frame(name, &frame, w, h) {
                    Ok(()) => {
                        let presented_at = self.step_timestamp(now);
                        t.note_presented(presented_at);
                        t.front_presented = true;
                        if t.first_submit_at.is_none() {
                            t.first_submit_at = Some(submitted_at);
                        }
                        if t.first_presented_at.is_none() {
                            t.first_presented_at = Some(presented_at);
                        }
                        let superseded = {
                            let out = locks::lock(handle);
                            out.last_received_sequence > t.sequence_id
                        };
                        if superseded {
                            self.discard_taken_transition(
                                *t,
                                "superseded during presentation",
                                handle,
                                report,
                            );
                        } else if final_frame {
                            let mut t = *t;
                            t.state = TransitionState::Completed;
                            self.finish_completed(t, true, true, handle, presented_at, report);
                        } else {
                            if t.started_at.is_none() && !t.duration.is_zero() {
                                // The visible animation clock starts only now,
                                // after the first progress-0 frame reached the
                                // backend.
                                t.started_at = Some(presented_at);
                                t.state = TransitionState::Running;
                                t.next_due = presented_at + transition::frame_period();
                                t.last_reported_progress = 0.0;
                            } else {
                                if t.started_at.is_none() {
                                    t.started_at = Some(presented_at);
                                }
                                t.last_reported_progress = t.progress_at(presented_at);
                                if !t.terminal_frame_rendered && t.started_at.is_some() {
                                    t.next_due = t.next_sample_deadline(presented_at);
                                }
                            }
                            let seq = t.sequence_id;
                            let dest_path = t.destination.path.clone();
                            let dest_ws = t.destination.workspace.clone();
                            let dest_ws_id = t.destination.workspace_id;
                            let dest_animated = t.destination.animated;
                            let dest_palette = t.destination.palette_path.clone();
                            {
                                let mut out = locks::lock(handle);
                                out.presenting = None;
                                out.presented_frame = None;
                                out.presented_path = Some(dest_path);
                                out.presented_workspace = dest_ws;
                                out.presented_workspace_id = dest_ws_id;
                                out.presented_animated = dest_animated;
                                out.presented_palette_path = dest_palette;
                                out.presented_sequence = Some(seq);
                                out.retry_at = None;
                                out.stall_since = None;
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
                                out.active = Some(*t);
                            }
                            drop(frame);
                            locks::lock(&self.counters).presented_frames += 1;
                        }
                    }
                    Err(RenderError::Backpressure(msg)) => {
                        debug_log(&format!("{name}: presentation backpressure: {msg}"));
                        {
                            let mut out = locks::lock(handle);
                            out.presenting = None;
                            out.retry_at = Some(now + FRAME_RETRY);
                            if out.stall_since.is_none() {
                                out.stall_since = Some(now);
                            }
                            if final_frame {
                                out.incomplete = true;
                            }
                            out.active = Some(*t);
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

        // Return allocator pages once the whole engine is idle (no output has
        // transitions, pending preparation or playback).
        let all_idle = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().all(|handle| {
                let out = locks::lock(handle);
                out.active.is_none()
                    && out.pending.is_none()
                    && out.playback.is_empty()
                    && !out.needs_fallback_present
            })
        };
        if all_idle {
            release_idle_heap();
        }
    }

    fn record_transition_completed(
        &self,
        t: &ActiveTransition,
        now: Instant,
        report: &mut StepReport,
    ) {
        locks::lock(&self.counters).completed_transitions += 1;
        let visible_elapsed = t
            .started_at
            .map(|start| now.saturating_duration_since(start).as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let admitted_elapsed = now.saturating_duration_since(t.admitted_at).as_secs_f64() * 1000.0;
        debug_log(&format!(
            "transition: completed seq={} output={} src_ws={:?} dst_ws={:?} dst={} rendered={} presented={} max_interval={:.1}ms visible={:.1}ms admitted_elapsed={:.1}ms kind={:?}",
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
            visible_elapsed,
            admitted_elapsed,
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
            admitted_at: t.admitted_at,
            received_at: t.received_at,
            prep_started_at: t.prep_started_at,
            prep_finished_at: t.prep_finished_at,
            prep_duration: t.prep_duration,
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
            out.presenting = None;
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
        out.presenting = None;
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
}

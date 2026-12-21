use super::*;

impl Engine {
    pub(crate) fn ingest_prep_results(&self) {
        while let Some(result) = self.prep.try_recv() {
            let PrepResult {
                sequence_id,
                output_id,
                path,
                result,
                prep_started_at,
                prep_finished_at,
                prep_duration,
            } = result;
            let Some(handle) = self.get_output_handle(&output_id) else {
                continue;
            };
            let mut out = locks::lock(&handle);
            let is_head = out.pending.keys().next().copied() == Some(sequence_id);
            let current_prepared = out.pending_prepared_bytes;
            let mut scheduled_release = 0usize;
            let mut prepared_add = 0usize;
            let mut matched = false;
            if let Some(pending) = out.pending.get_mut(&sequence_id) {
                if pending.request.path == path && pending.prepared.is_none() {
                    matched = true;
                    pending.prep_started_at = Some(prep_started_at);
                    pending.prep_finished_at = Some(prep_finished_at);
                    pending.prep_duration = Some(prep_duration);
                    if pending.prep_scheduled {
                        scheduled_release = pending.prep_bytes;
                        pending.prep_scheduled = false;
                        pending.prep_bytes = 0;
                    }
                    match result {
                        Ok(media) => {
                            let bytes = prepared_bytes(&media);
                            let fits = current_prepared.saturating_add(bytes)
                                <= MAX_PENDING_PREPARED_BYTES_PER_OUTPUT;
                            if fits || is_head || current_prepared == 0 {
                                pending.prepared = Some(Ok(media));
                                pending.prepared_bytes = bytes;
                                pending.deferred_hint = 0;
                                prepared_add = bytes;
                            } else {
                                // Hold the decoded size as a hint; the ordered
                                // queue will retry when earlier prepared media
                                // leaves the pending set.
                                pending.prepared = None;
                                pending.deferred_hint = bytes;
                            }
                        }
                        Err(error) => {
                            pending.prepared = Some(Err(error));
                            pending.prepared_bytes = 0;
                        }
                    }
                }
            }
            if matched {
                out.pending_prep_scheduled_bytes = out
                    .pending_prep_scheduled_bytes
                    .saturating_sub(scheduled_release);
                out.pending_prepared_bytes = current_prepared.saturating_add(prepared_add);
            }
        }
    }

    /// Submit preparation jobs in sequence order while the pending prepared
    /// media budget has room. A queue-full error is returned for the first job
    /// that could not be reserved; the caller may ignore it and retry later.
    pub(crate) fn schedule_pending_preps(
        &self,
        handle: &Arc<Mutex<OutputRuntime>>,
    ) -> Result<(), (u64, String)> {
        let output_frame_bytes = {
            let out = locks::lock(handle);
            self.output_size(&out.output_id)
                .and_then(|(w, h)| decode::checked_frame_bytes(w, h).ok())
                .unwrap_or(16 * 1024 * 1024)
        };
        let mut out = locks::lock(handle);
        let output_id = out.output_id.clone();
        let prepared = out.pending_prepared_bytes;
        let mut scheduled = out.pending_prep_scheduled_bytes;
        let mut jobs: Vec<(u64, PrepJob)> = Vec::new();
        for (&seq, pending) in out.pending.iter_mut() {
            if pending.prepared.is_some() || pending.prep_scheduled {
                continue;
            }
            let cost = pending.deferred_hint.max(output_frame_bytes).max(1);
            let used = prepared.saturating_add(scheduled);
            if used > 0 && used.saturating_add(cost) > MAX_PENDING_PREPARED_BYTES_PER_OUTPUT {
                break;
            }
            pending.prep_scheduled = true;
            pending.prep_bytes = cost;
            scheduled = scheduled.saturating_add(cost);
            jobs.push((
                seq,
                PrepJob {
                    sequence_id: seq,
                    output_id: output_id.clone(),
                    path: pending.request.path.clone(),
                    poster_dir: self.poster_dir.clone(),
                },
            ));
        }
        out.pending_prep_scheduled_bytes = scheduled;
        for (seq, job) in jobs {
            if let Err(err) = self.prep.submit(job) {
                let reserved = if let Some(pending) = out.pending.get_mut(&seq) {
                    if pending.prep_scheduled {
                        pending.prep_scheduled = false;
                        let bytes = pending.prep_bytes;
                        pending.prep_bytes = 0;
                        bytes
                    } else {
                        0
                    }
                } else {
                    0
                };
                out.pending_prep_scheduled_bytes =
                    out.pending_prep_scheduled_bytes.saturating_sub(reserved);
                return Err((seq, err));
            }
        }
        Ok(())
    }

    fn active_dimensions(&self, request: &PaintRequest, media: &PreparedMedia) -> (u32, u32) {
        self.output_size(&request.output_id)
            .or_else(|| {
                media
                    .image
                    .as_ref()
                    .map(|image| (image.width, image.height))
            })
            .unwrap_or((0, 0))
    }

    fn image_for_media(
        &self,
        request: &PaintRequest,
        media: &PreparedMedia,
    ) -> Result<Arc<Decoded>, String> {
        if let Some(image) = &media.image {
            return Ok(Arc::clone(image));
        }
        let job = PrepJob {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            path: request.path.clone(),
            poster_dir: self.poster_dir.clone(),
        };
        self.preparer
            .prepare(&job)?
            .image
            .ok_or_else(|| "preparer returned no image".to_string())
    }

    /// Number of transitions currently active across every output.
    fn active_transition_count(&self) -> usize {
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        handles
            .iter()
            .map(|handle| {
                let out = locks::lock(handle);
                out.active
                    .iter()
                    .filter(|t| {
                        matches!(t.state, TransitionState::Created | TransitionState::Running)
                    })
                    .count()
            })
            .sum()
    }

    /// Discard the oldest active transition across all outputs so a newly
    /// prepared transition can start immediately without a FIFO wait queue.
    /// All frames, renderer state and playback references owned by the
    /// discarded transition are dropped before this returns.
    fn discard_oldest_active(&self, report: &mut StepReport) -> bool {
        let oldest: Option<(String, Arc<Mutex<OutputRuntime>>, u64)> = {
            let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
                let outputs = locks::lock(&self.outputs);
                let mut list: Vec<(String, Arc<Mutex<OutputRuntime>>)> = outputs
                    .iter()
                    .map(|(name, handle)| (name.clone(), Arc::clone(handle)))
                    .collect();
                list.sort_by(|a, b| a.0.cmp(&b.0));
                list
            };
            let mut oldest: Option<(String, Arc<Mutex<OutputRuntime>>, u64)> = None;
            for (name, handle) in handles {
                let out = locks::lock(&handle);
                let candidate = out
                    .active
                    .iter()
                    .filter(|t| {
                        matches!(t.state, TransitionState::Created | TransitionState::Running)
                    })
                    .map(|t| t.sequence_id)
                    .min();
                if let Some(seq) = candidate {
                    if oldest
                        .as_ref()
                        .map(|(_, _, seen)| seq < *seen)
                        .unwrap_or(true)
                    {
                        oldest = Some((name, Arc::clone(&handle), seq));
                    }
                }
            }
            oldest
        };
        let Some((name, handle, sequence_id)) = oldest else {
            return false;
        };
        let discarded = {
            let mut out = locks::lock(&handle);
            let Some(index) = out.active.iter().position(|t| t.sequence_id == sequence_id) else {
                return false;
            };
            let t = out.active.remove(index);
            if out
                .presenting
                .as_ref()
                .is_some_and(|p| p.sequence_id == sequence_id)
            {
                out.presenting = None;
            }
            let newer_active = out.active.iter().any(|x| {
                x.sequence_id > t.sequence_id
                    && matches!(x.state, TransitionState::Created | TransitionState::Running)
            });
            let newer_completed = out
                .completed_top
                .as_ref()
                .is_some_and(|c| c.sequence_id > t.sequence_id);
            let was_presented =
                t.presented_frames > 0 || t.started_at.is_some() || t.front_presented;
            let mut fallback = false;
            if t.request_kind != RequestKind::Preview {
                let is_new_top = out
                    .completed_top
                    .as_ref()
                    .map(|c| t.sequence_id > c.sequence_id)
                    .unwrap_or(true);
                if !newer_completed && is_new_top {
                    // The workspace/assignment target was accepted; discarding
                    // its animation must still leave that destination on screen.
                    out.completed_top = Some(CompletedLayer {
                        sequence_id: t.sequence_id,
                        snapshot: t.destination.metadata(),
                        kind: t.request_kind,
                    });
                    if !newer_active {
                        fallback = true;
                    }
                } else if !newer_active && was_presented && out.completed_top.is_some() {
                    fallback = true;
                }
            } else if !newer_active {
                if out.completed_top.is_some() && (was_presented || t.front.is_some()) {
                    fallback = true;
                } else if out.completed_top.is_none() && was_presented {
                    out.incomplete = true;
                }
            }
            out.latest_destination = out
                .active
                .iter()
                .max_by_key(|x| x.sequence_id)
                .map(|x| x.destination.metadata())
                .or_else(|| out.completed_top.as_ref().map(|c| c.snapshot.metadata()));
            if fallback {
                out.needs_fallback_present = true;
            }
            if t.request_kind == RequestKind::Preview {
                // A discarded preview must not become the source snapshot for
                // the next real transition on this output.
                out.requested_workspace = out
                    .completed_top
                    .as_ref()
                    .and_then(|c| c.snapshot.workspace.clone());
            }
            t
        };
        let reason = format!(
            "discarded to make room for a newer transition (active limit {MAX_ACTIVE_TRANSITIONS})"
        );
        debug_log(&format!(
            "transition: discarded seq={} output={} dst_ws={:?} dst={} reason={reason} kind={:?}",
            discarded.sequence_id,
            discarded.output_id,
            discarded.destination.workspace,
            discarded.destination.path,
            discarded.request_kind,
        ));
        self.record_result(RequestResult {
            sequence_id: discarded.sequence_id,
            output_id: name.clone(),
            workspace: discarded.destination.workspace.clone(),
            workspace_id: discarded.destination.workspace_id,
            path: discarded.destination.path.clone(),
            state: RequestState::Discarded,
            outcome: None,
            error: Some(reason.clone()),
            kind: discarded.request_kind,
        });
        report.events.push(EngineEvent::TransitionDiscarded {
            sequence_id: discarded.sequence_id,
            output_id: name.clone(),
            destination_workspace: discarded.destination.workspace.clone(),
            destination_workspace_id: discarded.destination.workspace_id,
            destination_path: discarded.destination.path.clone(),
            reason: reason.clone(),
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: discarded.sequence_id,
            output_id: name,
        });
        {
            let mut counters = locks::lock(&self.counters);
            counters.discarded_transitions += 1;
            counters.released_transitions += 1;
        }
        // Dropping the ActiveTransition here releases its immutable source and
        // destination frames, front buffer, scratch/recycle targets and
        // renderer job immediately. The following reconcile_playback pass stops
        // decoder sessions that lost their last reference.
        drop(discarded);
        true
    }

    /// Enforce the global active-transition limit before admitting a prepared
    /// request. At the limit the oldest active transition is evicted; the other
    /// active transitions are untouched and keep their existing progress.
    fn ensure_active_transition_capacity(&self, report: &mut StepReport) {
        let limit = MAX_ACTIVE_TRANSITIONS.max(1);
        while self.active_transition_count() >= limit {
            if !self.discard_oldest_active(report) {
                break;
            }
        }
    }

    /// Advance every active transition on every output and present one
    /// coherent composed frame where one is due and the backend is ready.
    pub fn step_presentations(&self, now: Instant) -> StepReport {
        let _stepping = locks::lock(&self.stepping);
        if self.is_stopping() {
            self.abort_for_shutdown("daemon stopping");
            return StepReport::default();
        }
        self.ingest_prep_results();
        let mut now = self.step_timestamp(now);
        *locks::lock(&self.last_step) = now;
        let mut report = StepReport::default();
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let outputs = locks::lock(&self.outputs);
            let mut list: Vec<(String, Arc<Mutex<OutputRuntime>>)> = outputs
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            list
        };
        for (name, handle) in handles {
            // Live mode refreshes the timestamp so synchronous work on an
            // earlier output does not age clocks on the next one.
            now = self.step_timestamp(now);
            let _ = self.schedule_pending_preps(&handle);
            self.admit_ready(&name, &handle, now, &mut report);
            self.reconcile_playback(&name, &handle);
            self.poll_playback(&name, &handle, now);
            self.advance_and_present(&name, &handle, now, &mut report);
            self.reconcile_playback(&name, &handle);
        }
        // Aggregate counts.
        let mut active = 0usize;
        let mut pending = 0usize;
        for (_, handle) in {
            let outputs = locks::lock(&self.outputs);
            outputs
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect::<Vec<_>>()
        } {
            let out = locks::lock(&handle);
            active += out.active.len();
            pending += out.pending.len();
        }
        report.active_transitions = active;
        report.pending_requests = pending;
        self.bump_results();
        report
    }

    fn admit_ready(
        &self,
        _name: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        loop {
            let ready = {
                let out = locks::lock(handle);
                let Some(head) = out.pending.values().next() else {
                    break;
                };
                // Only media preparation gates admission. Once prepared there
                // is no FIFO behind active transitions: the concurrency guard
                // evicts the oldest active transition if necessary.
                head.prepared.is_some()
            };
            if !ready {
                break;
            }
            let admitted_at = self.step_timestamp(now);
            let (request, prepared, timing) = {
                let mut out = locks::lock(handle);
                let Some((&seq, _)) = out.pending.iter().next() else {
                    break;
                };
                let Some(pending) = out.remove_pending(seq) else {
                    break;
                };
                let prepared = pending.prepared.expect("checked ready");
                let timing = RequestTiming {
                    received_at: pending.received_at,
                    prep_started_at: pending.prep_started_at,
                    prep_finished_at: pending.prep_finished_at,
                    prep_duration: pending.prep_duration,
                    admitted_at,
                };
                (pending.request, prepared, timing)
            };
            let media = match prepared {
                Ok(media) => media,
                Err(error) => {
                    self.fail_request(&request, error, report);
                    continue;
                }
            };
            let media_animated = media.animated;
            let media_palette = media.palette_path.clone();
            let built = self.build_active(handle, &request, media, timing);
            let active = match built {
                Ok(active) => active,
                Err(error) => {
                    self.fail_request(&request, error, report);
                    continue;
                }
            };
            if request.persist_assignment {
                if let Some(workspace) = &request.workspace {
                    if let Err(e) = locks::lock(&self.assignments).set(
                        &request.output_id,
                        workspace,
                        &request.path,
                    ) {
                        self.fail_request(&request, e.to_string(), report);
                        continue;
                    }
                }
            }
            let outcome = SetOutcome {
                monitor: request.output_id.clone(),
                workspace: request.workspace.clone().unwrap_or_default(),
                path: PathBuf::from(&request.path),
                animated: media_animated,
                palette_path: media_palette.clone(),
            };
            let started_event = EngineEvent::TransitionStarted {
                sequence_id: request.sequence_id,
                output_id: request.output_id.clone(),
                source_workspace: active.source.workspace.clone(),
                destination_workspace: active.destination.workspace.clone(),
                source_workspace_id: active.source.workspace_id,
                destination_workspace_id: active.destination.workspace_id,
                source_path: active.source.path.clone(),
                destination_path: active.destination.path.clone(),
                effect: active.effect,
                easing: active.easing,
                direction: active.direction,
                duration_ms: active.duration.as_millis() as u64,
                kind: active.request_kind,
                admitted_at: active.admitted_at,
                received_at: active.received_at,
                prep_started_at: active.prep_started_at,
                prep_finished_at: active.prep_finished_at,
                prep_duration: active.prep_duration,
            };
            let destination_snapshot = active.destination.metadata();
            self.ensure_active_transition_capacity(report);
            {
                let mut out = locks::lock(handle);
                out.active.push(active);
                out.active.sort_by_key(|t| t.sequence_id);
                out.last_activated_sequence = out.last_activated_sequence.max(request.sequence_id);
                out.last_activated_workspace = request.workspace.clone();
                out.last_activated_workspace_id = request.workspace_id;
                out.last_activated_path = Some(request.path.clone());
                out.latest_destination = Some(destination_snapshot);
                out.active_peak = out.active_peak.max(out.active.len());
            }
            {
                let active_count = self.active_transition_count();
                let mut counters = locks::lock(&self.counters);
                counters.started_transitions += 1;
                counters.prepared_requests += 1;
                counters.max_concurrent_transitions =
                    counters.max_concurrent_transitions.max(active_count);
            }
            self.record_result(RequestResult {
                sequence_id: request.sequence_id,
                output_id: request.output_id.clone(),
                workspace: request.workspace.clone(),
                workspace_id: request.workspace_id,
                path: request.path.clone(),
                state: RequestState::Prepared,
                outcome: Some(outcome),
                error: None,
                kind: request.kind,
            });
            report.events.push(EngineEvent::RequestPrepared {
                sequence_id: request.sequence_id,
                output_id: request.output_id.clone(),
                workspace: request.workspace.clone(),
                workspace_id: request.workspace_id,
                path: request.path.clone(),
                animated: media_animated,
                palette_path: media_palette,
                kind: request.kind,
            });
            if let EngineEvent::TransitionStarted {
                sequence_id,
                output_id,
                source_workspace,
                destination_workspace,
                source_path,
                destination_path,
                effect,
                duration_ms,
                kind,
                ..
            } = &started_event
            {
                debug_log(&format!(
                    "transition: started seq={sequence_id} output={output_id} src_ws={source_workspace:?} dst_ws={destination_workspace:?} src={source_path} dst={destination_path} effect={effect:?} duration={duration_ms}ms kind={kind:?}"
                ));
            }
            report.events.push(started_event);
        }
    }

    fn fail_request(&self, request: &PaintRequest, error: String, report: &mut StepReport) {
        locks::lock(&self.counters).failed_requests += 1;
        self.record_result(RequestResult {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            workspace: request.workspace.clone(),
            workspace_id: request.workspace_id,
            path: request.path.clone(),
            state: RequestState::Failed,
            outcome: None,
            error: Some(error.clone()),
            kind: request.kind,
        });
        report.events.push(EngineEvent::RequestFailed {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            workspace: request.workspace.clone(),
            workspace_id: request.workspace_id,
            path: request.path.clone(),
            error,
            kind: request.kind,
        });
    }

    pub(crate) fn lazy_frame_from_path(
        &self,
        path: &str,
        w: u32,
        h: u32,
        renderer: &Arc<dyn FrameRenderer>,
    ) -> Option<Arc<Frame>> {
        if path.is_empty() {
            return None;
        }
        let image = crate::decode::load(path).ok()?;
        renderer.cover_fit(&image, w, h).ok().map(Arc::new)
    }

    pub(crate) fn poster_pixel_path(&self, path: &str) -> String {
        player::poster_path(&self.poster_dir, Path::new(path))
            .to_string_lossy()
            .into_owned()
    }

    fn build_active(
        &self,
        handle: &Arc<Mutex<OutputRuntime>>,
        request: &PaintRequest,
        media: PreparedMedia,
        timing: RequestTiming,
    ) -> Result<ActiveTransition, String> {
        let now = timing.admitted_at;
        let (
            source_frame_hint,
            source_ws,
            source_ws_id,
            source_path,
            source_animated,
            source_palette,
        ) = {
            let out = locks::lock(handle);
            // Prefer a cover-fitted frame already owned by a live transition
            // that targeted this source; rapid switching then shares the Arc
            // instead of re-decoding the outgoing still on the paint thread.
            let active_destination_frame = |path: &str, workspace: Option<&str>| {
                out.active
                    .iter()
                    .filter(|t| {
                        matches!(t.state, TransitionState::Created | TransitionState::Running)
                            && t.destination.path == path
                            && t.destination.workspace.as_deref() == workspace
                    })
                    .max_by_key(|t| t.sequence_id)
                    .and_then(|t| t.destination.frame.clone())
            };
            if let Some(snapshot) = &out.latest_destination {
                let active_hint =
                    active_destination_frame(&snapshot.path, snapshot.workspace.as_deref());
                let frame = if snapshot.animated {
                    out.live_frames
                        .get(&snapshot.path)
                        .cloned()
                        .or_else(|| snapshot.frame.clone())
                        .or(active_hint)
                } else {
                    snapshot.frame.clone().or(active_hint)
                };
                (
                    frame,
                    snapshot.workspace.clone(),
                    snapshot.workspace_id,
                    snapshot.path.clone(),
                    snapshot.animated,
                    snapshot.palette_path.clone(),
                )
            } else {
                let path = out
                    .last_activated_path
                    .clone()
                    .or_else(|| out.presented_path.clone())
                    .unwrap_or_default();
                let workspace = out
                    .last_activated_workspace
                    .clone()
                    .or_else(|| out.presented_workspace.clone());
                let active_hint = active_destination_frame(&path, workspace.as_deref());
                (
                    out.presented_frame.clone().or(active_hint),
                    workspace,
                    out.last_activated_workspace_id
                        .or(out.presented_workspace_id),
                    path,
                    out.presented_animated,
                    out.presented_palette_path.clone(),
                )
            }
        };
        let destination_frame_hint = {
            let out = locks::lock(handle);
            out.active
                .iter()
                .filter(|t| {
                    matches!(t.state, TransitionState::Created | TransitionState::Running)
                        && t.destination.path == request.path
                        && t.destination.workspace == request.workspace
                })
                .max_by_key(|t| t.sequence_id)
                .and_then(|t| t.destination.frame.clone())
        };
        let (w, h) = self.active_dimensions(request, &media);
        decode::checked_frame_bytes(w, h)?;
        let mut renderer = self.renderer();
        let mut instant =
            request.effect.is_instant() || !self.backend.available() || request.duration_ms == 0;

        // Destination pixels: stills arrive from the preparer; animated media
        // only retains a small poster path, decoded here (and released after
        // this transition) until the live playback pipeline takes over. An
        // instant Cut to animated media does not decode the poster at all:
        // playback supplies its first live frame instead of keeping an extra
        // full-resolution startup image alive.
        let skip_initial_frame = instant && media.animated;
        let mut dest_image = if skip_initial_frame {
            None
        } else {
            media.image.clone()
        };
        if !skip_initial_frame && dest_image.is_none() && media.animated {
            dest_image = crate::decode::load(&self.poster_pixel_path(&request.path)).ok();
        }
        if !skip_initial_frame && dest_image.is_none() && !media.animated {
            dest_image = Some(self.image_for_media(request, &media)?);
        }
        let reused_destination = destination_frame_hint
            .filter(|frame| frame.matches_size(w, h) && frame_matches_kind(frame, renderer.kind()));
        let mut dest_frame: Option<Arc<Frame>> = if skip_initial_frame {
            None
        } else if let Some(frame) = reused_destination {
            // Consecutive switches to the same wallpaper can share the immutable
            // cover-fitted destination instead of resizing it again on the
            // presentation owner.
            Some(frame)
        } else {
            Some(match dest_image.as_ref() {
                Some(image) => match self.frame_for(
                    &renderer,
                    &request.output_id,
                    &request.path,
                    Some(image),
                    w,
                    h,
                ) {
                    Ok(frame) => frame,
                    Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                        self.disable_gpu(&e.to_string());
                        renderer = self.renderer();
                        Arc::new(renderer.cover_fit(image, w, h).map_err(|e| e.to_string())?)
                    }
                    Err(e) => return Err(e.to_string()),
                },
                None => Arc::new(renderer.blank(w, h).map_err(|e| e.to_string())?),
            })
        };
        // A Cut presents only its destination; no blank source frame is
        // allocated. Non-instant transitions decode the previous wallpaper
        // lazily when its metadata snapshot no longer carries pixels.
        let mut source_frame = if instant {
            None
        } else {
            let hint = source_frame_hint
                .filter(|f| f.matches_size(w, h) && frame_matches_kind(f, renderer.kind()));
            Some(hint.unwrap_or_else(|| {
                let pixel_path = if source_animated {
                    self.poster_pixel_path(&source_path)
                } else {
                    source_path.clone()
                };
                self.lazy_frame_from_path(&pixel_path, w, h, &renderer)
                    .unwrap_or_else(|| {
                        Arc::new(renderer.blank(w, h).expect("validated frame size"))
                    })
            }))
        };
        let direction = request
            .direction
            .unwrap_or_else(|| direction_for(source_ws_id, request.workspace_id.unwrap_or(0)));
        let mut render_job: Option<Box<dyn crate::render::FrameTransition>> = None;
        if !instant {
            let old = source_frame.as_ref().expect("non-instant source frame");
            let new_frame = dest_frame.as_ref().expect("non-instant destination frame");
            match renderer.transition(
                old,
                new_frame,
                w,
                h,
                request.effect,
                direction,
                request.easing,
            ) {
                Ok(mut job) => match job.prepare() {
                    Ok(()) => render_job = Some(job),
                    Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                        self.disable_gpu(&e.to_string());
                        renderer = self.renderer();
                        if let Some(image) = dest_image.as_ref() {
                            dest_frame = Some(Arc::new(
                                renderer.cover_fit(image, w, h).map_err(|e| e.to_string())?,
                            ));
                        }
                        source_frame = None;
                        instant = true;
                    }
                    Err(e) => return Err(e.to_string()),
                },
                Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                    self.disable_gpu(&e.to_string());
                    renderer = self.renderer();
                    if let Some(image) = dest_image.as_ref() {
                        dest_frame = Some(Arc::new(
                            renderer.cover_fit(image, w, h).map_err(|e| e.to_string())?,
                        ));
                    }
                    source_frame = None;
                    instant = true;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        let duration = if instant {
            Duration::ZERO
        } else {
            Duration::from_millis(request.duration_ms.clamp(50, 2000))
        };
        let source = WallpaperSnapshot {
            path: source_path,
            workspace: source_ws,
            workspace_id: source_ws_id,
            animated: source_animated,
            palette_path: source_palette,
            frame: if instant { None } else { source_frame },
        };
        let destination = WallpaperSnapshot {
            path: request.path.clone(),
            workspace: request.workspace.clone(),
            workspace_id: request.workspace_id,
            animated: media.animated,
            palette_path: media.palette_path,
            frame: dest_frame,
        };
        Ok(ActiveTransition {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            source,
            destination,
            effect: if instant { Effect::Cut } else { request.effect },
            direction,
            easing: request.easing,
            duration,
            admitted_at: timing.admitted_at,
            started_at: None,
            received_at: Some(timing.received_at),
            prep_started_at: timing.prep_started_at,
            prep_finished_at: timing.prep_finished_at,
            prep_duration: timing.prep_duration,
            first_submit_at: None,
            first_presented_at: None,
            state: TransitionState::Created,
            width: w,
            height: h,
            render: render_job,
            front: None,
            scratch: None,
            recycle: None,
            next_due: now,
            terminal_frame_rendered: false,
            front_presented: false,
            rendered_frames: 0,
            composited_frames: 0,
            occluded_frames: 0,
            presented_frames: 0,
            last_frame_at: None,
            last_presented_at: None,
            last_frame_interval: None,
            max_frame_interval: None,
            last_reported_progress: 0.0,
            request_kind: request.kind,
            reserved_bytes: active_frame_reservation(
                w,
                h,
                if instant { Effect::Cut } else { request.effect },
                instant,
            ),
        })
    }
}

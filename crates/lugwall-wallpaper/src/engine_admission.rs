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
            let mut matched = false;
            if let Some(pending) = out.pending.as_mut() {
                if pending.request.sequence_id == sequence_id
                    && pending.request.path == path
                    && pending.prepared.is_none()
                {
                    matched = true;
                    pending.prep_started_at = Some(prep_started_at);
                    pending.prep_finished_at = Some(prep_finished_at);
                    pending.prep_duration = Some(prep_duration);
                    pending.prep_scheduled = false;
                    pending.prep_bytes = 0;
                    match result {
                        Ok(media) => {
                            let bytes = prepared_bytes(&media);
                            pending.prepared = Some(Ok(media));
                            pending.prepared_bytes = bytes;
                        }
                        Err(error) => {
                            pending.prepared = Some(Err(error));
                            pending.prepared_bytes = 0;
                        }
                    }
                }
            }
            if matched {
                out.pending_prep_scheduled_bytes = 0;
                out.pending_prepared_bytes = out
                    .pending
                    .as_ref()
                    .map_or(0, |pending| pending.prepared_bytes);
            }
        }
    }

    /// Queue preparation for the single pending request on this output.
    pub(crate) fn schedule_pending_preps(
        &self,
        handle: &Arc<Mutex<OutputRuntime>>,
    ) -> Result<(), (u64, String)> {
        let job = {
            let mut out = locks::lock(handle);
            let output_frame_bytes = self
                .output_size(&out.output_id)
                .and_then(|(w, h)| decode::checked_frame_bytes(w, h).ok())
                .unwrap_or(16 * 1024 * 1024);
            let output_id = out.output_id.clone();
            let Some(pending) = out.pending.as_mut() else {
                return Ok(());
            };
            if pending.prepared.is_some() || pending.prep_scheduled {
                return Ok(());
            }
            pending.prep_scheduled = true;
            pending.prep_bytes = output_frame_bytes.max(1);
            let seq = pending.request.sequence_id;
            let path = pending.request.path.clone();
            let reserved = pending.prep_bytes;
            out.pending_prep_scheduled_bytes = reserved;
            PrepJob {
                sequence_id: seq,
                output_id,
                path,
                poster_dir: self.poster_dir.clone(),
            }
        };
        let sequence_id = job.sequence_id;
        if let Err(err) = self.prep.submit(job) {
            let mut out = locks::lock(handle);
            if let Some(pending) = out.pending.as_mut() {
                if pending.request.sequence_id == sequence_id {
                    pending.prep_scheduled = false;
                    pending.prep_bytes = 0;
                }
            }
            out.pending_prep_scheduled_bytes = 0;
            return Err((sequence_id, err));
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

    fn active_transition_count(&self) -> usize {
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        handles
            .iter()
            .filter(|handle| {
                let out = locks::lock(handle);
                out.active.as_ref().is_some_and(|t| {
                    matches!(t.state, TransitionState::Created | TransitionState::Running)
                })
            })
            .count()
    }

    /// Advance the active transition on every output and present one coherent
    /// frame where one is due and the backend is ready.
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
        report
            .events
            .extend(std::mem::take(&mut *locks::lock(&self.queued_events)));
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
        let mut active = 0usize;
        let mut pending = 0usize;
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        for handle in handles {
            let out = locks::lock(&handle);
            active += usize::from(out.active.is_some());
            pending += usize::from(out.pending.is_some());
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
                out.active.is_none()
                    && out
                        .pending
                        .as_ref()
                        .is_some_and(|pending| pending.prepared.is_some())
            };
            if !ready {
                break;
            }
            let admitted_at = self.step_timestamp(now);
            let (request, prepared, timing) = {
                let mut out = locks::lock(handle);
                let Some(pending) = out.take_pending() else {
                    break;
                };
                let Some(prepared) = pending.prepared else {
                    out.pending = Some(pending);
                    break;
                };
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
            // A newer request may have arrived while frames were being built;
            // latest-request-wins drops this stale transition before it starts.
            let superseded_before_start = {
                let out = locks::lock(handle);
                out.last_received_sequence > request.sequence_id || out.active.is_some()
            };
            if superseded_before_start {
                // The request never reached the started lifecycle, so it is
                // discarded without incrementing transition lifecycle counters.
                self.record_result(RequestResult {
                    sequence_id: active.sequence_id,
                    output_id: active.output_id.clone(),
                    workspace: active.destination.workspace.clone(),
                    workspace_id: active.destination.workspace_id,
                    path: active.destination.path.clone(),
                    state: RequestState::Discarded,
                    outcome: None,
                    error: Some("superseded before admission".into()),
                    kind: active.request_kind,
                });
                continue;
            }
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
            {
                let mut out = locks::lock(handle);
                out.active = Some(active);
                out.superseded_source = None;
                out.last_activated_sequence = out.last_activated_sequence.max(request.sequence_id);
                out.last_activated_workspace = request.workspace.clone();
                out.last_activated_workspace_id = request.workspace_id;
                out.last_activated_path = Some(request.path.clone());
                out.latest_destination = Some(destination_snapshot);
                out.active_peak = out.active_peak.max(1);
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
        // If the failed request superseded a started transition, leave the
        // previous accepted destination on screen instead of a stale
        // intermediate frame.
        if let Some(handle) = self.get_output_handle(&request.output_id) {
            let mut out = locks::lock(&handle);
            if out.active.is_none()
                && out.pending.is_none()
                && out.last_received_sequence == request.sequence_id
            {
                if let Some(source) = out.superseded_source.take() {
                    out.completed_top = Some(CompletedLayer {
                        sequence_id: source.sequence_id,
                        snapshot: source.snapshot.metadata(),
                        kind: source.kind,
                    });
                    out.latest_destination = Some(source.snapshot.metadata());
                    out.needs_fallback_present = true;
                }
            }
        }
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
            if let Some(source) = out.superseded_source.clone() {
                let snapshot = source.snapshot;
                let frame = if snapshot.animated {
                    out.live_frames
                        .get(&snapshot.path)
                        .cloned()
                        .or_else(|| snapshot.frame.clone())
                } else {
                    snapshot.frame.clone()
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
                let active_destination_frame = |path: &str, workspace: Option<&str>| {
                    out.active.as_ref().and_then(|t| {
                        if matches!(t.state, TransitionState::Created | TransitionState::Running)
                            && t.destination.path == path
                            && t.destination.workspace.as_deref() == workspace
                        {
                            t.destination.frame.clone()
                        } else {
                            None
                        }
                    })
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
            }
        };
        let destination_frame_hint = {
            let out = locks::lock(handle);
            out.active.as_ref().and_then(|t| {
                if t.destination.path == request.path
                    && t.destination.workspace == request.workspace
                {
                    t.destination.frame.clone()
                } else {
                    None
                }
            })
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
        // allocated. Non-instant transitions reuse the superseded transition's
        // fitted frame when available, otherwise decode the previous wallpaper
        // lazily.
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

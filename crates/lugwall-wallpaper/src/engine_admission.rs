use super::*;

impl Engine {
    pub(crate) fn ingest_prep_results(&self) {
        while let Some(result) = self.prep.try_recv() {
            let Some(handle) = self.get_output_handle(&result.output_id) else {
                continue;
            };
            let mut out = locks::lock(&handle);
            let is_head = out.pending.keys().next().copied() == Some(result.sequence_id);
            let current_prepared = out.pending_prepared_bytes;
            let mut scheduled_release = 0usize;
            let mut prepared_add = 0usize;
            let mut matched = false;
            if let Some(pending) = out.pending.get_mut(&result.sequence_id) {
                if pending.request.path == result.path && pending.prepared.is_none() {
                    matched = true;
                    if pending.prep_scheduled {
                        scheduled_release = pending.prep_bytes;
                        pending.prep_scheduled = false;
                        pending.prep_bytes = 0;
                    }
                    match result.result {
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

    fn request_reservation(&self, request: &PaintRequest, media: &PreparedMedia) -> usize {
        let (w, h) = self.active_dimensions(request, media);
        let instant =
            request.effect.is_instant() || !self.backend.available() || request.duration_ms == 0;
        active_frame_reservation(w, h, request.effect, instant)
    }

    /// True when the ordered head pending request fits the active frame byte
    /// budget (or can always start when the output is idle).
    pub(crate) fn pending_head_fits_budget(&self, out: &OutputRuntime) -> bool {
        let Some(pending) = out.pending.values().next() else {
            return false;
        };
        let media = match &pending.prepared {
            None => return false,
            Some(Err(_)) => return true,
            Some(Ok(media)) => media,
        };
        if out.active.is_empty() {
            return true;
        }
        let reserve = self.request_reservation(&pending.request, media);
        out.active_reserved_bytes().saturating_add(reserve) <= MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT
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
                if out.active.len() >= MAX_ACTIVE_TRANSITIONS_PER_OUTPUT {
                    break;
                }
                if head.prepared.is_none() {
                    break;
                }
                if !self.pending_head_fits_budget(&out) {
                    break;
                }
                true
            };
            if !ready {
                break;
            }
            let (request, prepared) = {
                let mut out = locks::lock(handle);
                let Some((&seq, _)) = out.pending.iter().next() else {
                    break;
                };
                let Some(pending) = out.remove_pending(seq) else {
                    break;
                };
                let prepared = pending.prepared.expect("checked ready");
                (pending.request, prepared)
            };
            let media = match prepared {
                Ok(media) => media,
                Err(error) => {
                    self.fail_request(&request, error, report);
                    continue;
                }
            };
            let media_bytes = prepared_bytes(&media);
            if media.image.is_some() {
                locks::write(&self.preloaded).insert(
                    FrameKey::cache(&request.path),
                    media.clone(),
                    media_bytes,
                );
            }
            let built = self.build_active(handle, &request, media.clone(), now);
            let active = match built {
                Ok(mut active) => {
                    active.state = TransitionState::Running;
                    active
                }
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
                animated: media.animated,
                palette_path: media.palette_path.clone(),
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
                started_at: active.started_at,
            };
            let destination_snapshot = active.destination.clone();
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
                let mut counters = locks::lock(&self.counters);
                counters.started_transitions += 1;
                counters.prepared_requests += 1;
                let active_count = locks::lock(handle).active.len();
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
                animated: media.animated,
                palette_path: media.palette_path,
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

    fn build_active(
        &self,
        handle: &Arc<Mutex<OutputRuntime>>,
        request: &PaintRequest,
        media: PreparedMedia,
        now: Instant,
    ) -> Result<ActiveTransition, String> {
        let (
            source_frame_hint,
            source_ws,
            source_ws_id,
            source_path,
            source_animated,
            source_palette,
        ) = {
            let out = locks::lock(handle);
            if let Some(snapshot) = &out.latest_destination {
                let frame = if snapshot.animated {
                    out.live_frames
                        .get(&snapshot.path)
                        .cloned()
                        .unwrap_or_else(|| Arc::clone(&snapshot.frame))
                } else {
                    Arc::clone(&snapshot.frame)
                };
                (
                    Some(frame),
                    snapshot.workspace.clone(),
                    snapshot.workspace_id,
                    snapshot.path.clone(),
                    snapshot.animated,
                    snapshot.palette_path.clone(),
                )
            } else {
                (
                    out.presented_frame.clone(),
                    out.last_activated_workspace
                        .clone()
                        .or_else(|| out.presented_workspace.clone()),
                    out.last_activated_workspace_id
                        .or(out.presented_workspace_id),
                    out.last_activated_path
                        .clone()
                        .or_else(|| out.presented_path.clone())
                        .unwrap_or_default(),
                    out.presented_animated,
                    out.presented_palette_path.clone(),
                )
            }
        };
        let w_h = self.active_dimensions(request, &media);
        let (w, h) = w_h;
        decode::checked_frame_bytes(w, h)?;
        let mut renderer = self.renderer();
        let mut dest_frame = match self.frame_for(
            &renderer,
            &request.output_id,
            &request.path,
            media.image.as_ref(),
            w,
            h,
        ) {
            Ok(frame) => frame,
            Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                self.disable_gpu(&e.to_string());
                renderer = self.renderer();
                let image = self.image_for_media(request, &media)?;
                let frame = renderer
                    .cover_fit(&image, w, h)
                    .map_err(|e| e.to_string())?;
                Arc::new(frame)
            }
            Err(_e) if media.image.is_none() => {
                // The frame cache entry was evicted after the metadata-only
                // cache hit. Decode once on the paint path instead of failing.
                let image = self.image_for_media(request, &media)?;
                let frame = renderer
                    .cover_fit(&image, w, h)
                    .map_err(|e| e.to_string())?;
                let bytes = frame_bytes(&frame);
                let key = FrameKey::new(&request.output_id, &request.path, w, h);
                let frame = Arc::new(frame);
                locks::lock(&self.frame_cache).insert(key, Arc::clone(&frame), bytes);
                frame
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut source_frame = source_frame_hint
            .filter(|f| f.matches_size(w, h) && frame_matches_kind(f, renderer.kind()))
            .unwrap_or_else(|| Arc::new(renderer.blank(w, h).expect("validated frame size")));
        let direction = request
            .direction
            .unwrap_or_else(|| direction_for(source_ws_id, request.workspace_id.unwrap_or(0)));
        let mut instant =
            request.effect.is_instant() || !self.backend.available() || request.duration_ms == 0;
        let mut render_job: Option<Box<dyn crate::render::FrameTransition>> = None;
        if !instant {
            match renderer.transition(
                &source_frame,
                &dest_frame,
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
                        let image = self.image_for_media(request, &media)?;
                        dest_frame = Arc::new(
                            renderer
                                .cover_fit(&image, w, h)
                                .map_err(|e| e.to_string())?,
                        );
                        source_frame = Arc::new(renderer.blank(w, h).map_err(|e| e.to_string())?);
                        instant = true;
                    }
                    Err(e) => return Err(e.to_string()),
                },
                Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                    self.disable_gpu(&e.to_string());
                    renderer = self.renderer();
                    let image = self.image_for_media(request, &media)?;
                    dest_frame = Arc::new(
                        renderer
                            .cover_fit(&image, w, h)
                            .map_err(|e| e.to_string())?,
                    );
                    source_frame = Arc::new(renderer.blank(w, h).map_err(|e| e.to_string())?);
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
            frame: source_frame,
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
            started_at: now,
            state: TransitionState::Created,
            width: w,
            height: h,
            render: render_job,
            front: None,
            scratch: None,
            recycle: None,
            next_due: if instant {
                now
            } else {
                now + transition::frame_period()
            },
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

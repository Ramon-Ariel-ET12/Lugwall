use super::*;

impl Engine {
    pub fn submit_workspace_event(
        &self,
        event: WorkspaceEvent,
        effect: Effect,
        duration_ms: u64,
        easing: Easing,
    ) -> Result<Option<u64>, EngineError> {
        // Resolve the assignment with the captured workspace identity. Never
        // substitute a later global active-workspace query result.
        let Some(path) = self.get(&event.output_id, &event.workspace) else {
            locks::lock(&self.counters).unmapped_events += 1;
            return Ok(None);
        };
        let request = PaintRequest {
            sequence_id: event.sequence_id,
            output_id: event.output_id,
            workspace: Some(event.workspace),
            workspace_id: Some(event.workspace_id),
            path,
            effect,
            direction: None,
            duration_ms,
            easing,
            kind: RequestKind::Workspace,
            persist_assignment: false,
            received_at: Some(event.received_at),
        };
        self.submit_request(request).map(Some)
    }

    /// Submit an explicit set/preview/startup/reassert request asynchronously.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_set(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
        effect: Effect,
        duration_ms: u64,
        easing: Easing,
        kind: RequestKind,
        persist_assignment: bool,
    ) -> Result<u64, EngineError> {
        let workspace_id = workspace.and_then(|ws| ws.parse::<i32>().ok());
        let request = PaintRequest {
            sequence_id: 0,
            output_id: monitor.to_string(),
            workspace: workspace.map(str::to_string),
            workspace_id,
            path: path.to_string(),
            effect,
            direction: Some(Direction::Flat),
            duration_ms,
            easing,
            kind,
            persist_assignment,
            received_at: None,
        };
        self.submit_request(request)
    }

    /// Queue one paint request. Media preparation starts immediately on a
    /// bounded worker; admission happens in sequence order inside
    /// [`Engine::step_presentations`].
    pub fn submit_request(&self, mut request: PaintRequest) -> Result<u64, EngineError> {
        if self.is_stopping() {
            return Err(EngineError::Stopping);
        }
        if !assign::valid_monitor(&request.output_id) {
            return Err(EngineError::Assign(assign::AssignError::InvalidMonitor(
                request.output_id,
            )));
        }
        if request.path.is_empty() {
            return Err(EngineError::Decode(decode::DecodeError::Decode {
                path: String::new(),
                detail: "empty wallpaper path".into(),
            }));
        }
        if is_animated(&request.path) && !self.player.available() {
            return Err(EngineError::Player(player::PlayerError::Missing));
        }
        request.sequence_id = self.reserve_sequence(request.sequence_id);
        if request.workspace_id.is_none() {
            request.workspace_id = request
                .workspace
                .as_deref()
                .and_then(|ws| ws.parse::<i32>().ok());
        }
        // Per-output ordered admission: in addition to the global monotonic
        // sequence, reject regressions for this output.
        let handle = self.output_handle(&request.output_id);
        let sequence_id = request.sequence_id;
        let output_id = request.output_id.clone();
        // A cover-fitted frame already in the frame cache makes a full source
        // decode unnecessary. Build metadata-only PreparedMedia for it; the
        // cached frame holds all pixels the transition needs.
        let frame_cached = self.output_size(&output_id).is_some_and(|(w, h)| {
            let key = FrameKey::new(&output_id, &request.path, w, h);
            locks::lock(&self.frame_cache).contains(&key)
        });
        let cached_media = if frame_cached {
            let animated = is_animated(&request.path);
            let palette_path = if animated {
                player::poster_path(&self.poster_dir, Path::new(&request.path))
            } else {
                PathBuf::from(&request.path)
            };
            Some(PreparedMedia {
                image: None,
                palette_path,
                animated,
            })
        } else {
            locks::read(&self.preloaded).get(&FrameKey::cache(&request.path))
        };
        let cache_hit = cached_media.is_some();
        {
            let mut out = locks::lock(&handle);
            if sequence_id <= out.last_received_sequence {
                drop(out);
                locks::lock(&self.counters).stale_events += 1;
                return Err(EngineError::StaleSequence {
                    sequence: sequence_id,
                    last: self
                        .get_output_handle(&output_id)
                        .map(|h| locks::lock(&h).last_received_sequence)
                        .unwrap_or(0),
                });
            }
            if out.pending.len() >= MAX_PENDING_REQUESTS_PER_OUTPUT {
                drop(out);
                locks::lock(&self.counters).overload_events += 1;
                return Err(EngineError::Overloaded(format!(
                    "pending request limit {MAX_PENDING_REQUESTS_PER_OUTPUT} reached on {output_id}"
                )));
            }
            out.last_received_sequence = sequence_id;
            if request.kind == RequestKind::Workspace || request.kind == RequestKind::Set {
                out.requested_workspace = request.workspace.clone();
            }
            let pending_count = out.pending.len() + 1;
            // A cached prepared image is shared (no new allocation), so it
            // satisfies preparation immediately without another decode.
            out.pending.insert(
                sequence_id,
                PendingRequest {
                    request: request.clone(),
                    prepared: cached_media.map(Ok),
                    prep_scheduled: false,
                    prep_bytes: 0,
                    prepared_bytes: 0,
                    deferred_hint: 0,
                },
            );
            drop(out);
            let mut counters = locks::lock(&self.counters);
            counters.max_pending_requests = counters.max_pending_requests.max(pending_count);
        }
        if !cache_hit {
            if let Err((failed_seq, err)) = self.schedule_pending_preps(&handle) {
                if failed_seq == sequence_id {
                    if let Some(handle) = self.get_output_handle(&output_id) {
                        let mut out = locks::lock(&handle);
                        out.remove_pending(sequence_id);
                    }
                    locks::lock(&self.counters).overload_events += 1;
                    return Err(EngineError::Overloaded(err));
                }
            }
        }
        self.notify_wake();
        Ok(sequence_id)
    }
}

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
        let sequence = self.submit_request(request)?;
        Ok(Some(sequence))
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
        // Allocate and insert under one lock: allocating a sequence and then
        // inserting it later let a fast concurrent submitter take a higher
        // sequence first, turning the earlier request into a stale regression.
        let _submit = locks::lock(&self.submit_lock);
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
        let received_at = request.received_at.unwrap_or_else(Instant::now);
        // Every request prepares its media asynchronously; there is no
        // persistent full-frame cache to short-circuit or retain. A decoder
        // for an outgoing animated layer stays alive until no active transition
        // or completed top layer references it (reconcile_playback stops it).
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
            out.pending.insert(
                sequence_id,
                PendingRequest {
                    request: request.clone(),
                    prepared: None,
                    prep_scheduled: false,
                    prep_bytes: 0,
                    prepared_bytes: 0,
                    deferred_hint: 0,
                    received_at,
                    prep_started_at: None,
                    prep_finished_at: None,
                    prep_duration: None,
                },
            );
            drop(out);
            let mut counters = locks::lock(&self.counters);
            counters.max_pending_requests = counters.max_pending_requests.max(pending_count);
        }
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
        self.notify_wake();
        Ok(sequence_id)
    }

    /// Latest-request-wins for daemon workspace events: cancel pending and
    /// running workspace transitions older than `keep_sequence` on one output.
    /// Other kinds (explicit sets, previews, startup/reassert cuts) are never
    /// superseded. Resources are dropped here; the next paint step also
    /// reconciles any playback sessions that lost their last reference.
    pub fn supersede_workspace_requests(&self, output_id: &str, keep_sequence: u64) -> usize {
        let Some(handle) = self.get_output_handle(output_id) else {
            return 0;
        };
        let (removed_pending, removed_active) = {
            let mut out = locks::lock(&handle);
            out.workspace_floor = out.workspace_floor.max(keep_sequence);
            let stale_pending: Vec<u64> = out
                .pending
                .iter()
                .filter(|(seq, p)| {
                    **seq < keep_sequence && p.request.kind == RequestKind::Workspace
                })
                .map(|(seq, _)| *seq)
                .collect();
            let removed_pending: Vec<PendingRequest> = stale_pending
                .into_iter()
                .filter_map(|seq| out.remove_pending(seq))
                .collect();
            let mut removed_active = Vec::new();
            let mut keep = Vec::with_capacity(out.active.len());
            for t in out.active.drain(..) {
                if t.request_kind == RequestKind::Workspace && t.sequence_id < keep_sequence {
                    removed_active.push(t);
                } else {
                    keep.push(t);
                }
            }
            out.active = keep;
            out.active.sort_by_key(|t| t.sequence_id);
            if !removed_active.is_empty() {
                // The screen is still showing the previous committed layer;
                // the next transition must animate from that, not from an
                // obsolete intermediate destination that never reached it.
                out.latest_destination = out.completed_top.as_ref().map(|l| l.snapshot.metadata());
            }
            (removed_pending, removed_active)
        };
        let superseded = removed_pending.len() + removed_active.len();
        for pending in removed_pending {
            self.record_result(RequestResult {
                sequence_id: pending.request.sequence_id,
                output_id: output_id.to_string(),
                workspace: pending.request.workspace.clone(),
                workspace_id: pending.request.workspace_id,
                path: pending.request.path.clone(),
                state: RequestState::Prepared,
                outcome: None,
                error: None,
                kind: pending.request.kind,
            });
        }
        for t in removed_active {
            self.record_result(RequestResult {
                sequence_id: t.sequence_id,
                output_id: output_id.to_string(),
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
            let mut counters = locks::lock(&self.counters);
            counters.completed_transitions += 1;
            counters.released_transitions += 1;
        }
        if superseded > 0 {
            self.notify_wake();
        }
        superseded
    }
}

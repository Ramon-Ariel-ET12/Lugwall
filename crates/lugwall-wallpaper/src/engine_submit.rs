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

    /// Record one superseded active transition as discarded, releasing all its
    /// frames/renderer state immediately after the caller drops it.
    pub(crate) fn record_discarded_transition(
        &self,
        t: &ActiveTransition,
        reason: &str,
        events: &mut Vec<EngineEvent>,
    ) {
        debug_log(&format!(
            "transition: discarded seq={} output={} dst_ws={:?} dst={} reason={reason} kind={:?}",
            t.sequence_id, t.output_id, t.destination.workspace, t.destination.path, t.request_kind,
        ));
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Discarded,
            outcome: None,
            error: Some(reason.to_string()),
            kind: t.request_kind,
        });
        events.push(EngineEvent::TransitionDiscarded {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            destination_workspace: t.destination.workspace.clone(),
            destination_workspace_id: t.destination.workspace_id,
            destination_path: t.destination.path.clone(),
            reason: reason.to_string(),
        });
        events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
        });
        let mut counters = locks::lock(&self.counters);
        counters.discarded_transitions += 1;
        counters.released_transitions += 1;
    }

    /// Queue one paint request. Latest-request-wins per output: any older
    /// pending request or active transition on the same output is discarded
    /// immediately so only one transition ever computes/render frames there.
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
        // Allocate and insert under one lock so concurrent submitters cannot
        // regress the per-output sequence.
        let _submit = locks::lock(&self.submit_lock);
        request.sequence_id = self.reserve_sequence(request.sequence_id);
        if request.workspace_id.is_none() {
            request.workspace_id = request
                .workspace
                .as_deref()
                .and_then(|ws| ws.parse::<i32>().ok());
        }
        let handle = self.output_handle(&request.output_id);
        let sequence_id = request.sequence_id;
        let output_id = request.output_id.clone();
        let received_at = request.received_at.unwrap_or_else(Instant::now);

        let old_pending: Option<PendingRequest>;
        let mut discarded: Option<ActiveTransition> = None;
        let mut dropped_presenting = false;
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

            // A newer request replaces not-yet-started preparation instead of
            // queuing behind it.
            old_pending = out.take_pending();

            if let Some(t) = out.active.take() {
                if t.request_kind == RequestKind::Preview {
                    // A preview is never committed or used as the next source.
                    out.latest_destination =
                        out.completed_top.as_ref().map(|c| c.snapshot.metadata());
                    if (t.presented_frames > 0 || t.front_presented || t.started_at.is_some())
                        && out.completed_top.is_some()
                    {
                        out.needs_fallback_present = true;
                    }
                    out.requested_workspace = out
                        .completed_top
                        .as_ref()
                        .and_then(|c| c.snapshot.workspace.clone());
                } else {
                    // Keep the accepted destination (and its already fitted
                    // frame when available) as the source of the replacement
                    // transition, so rapid switches do not re-decode history.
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
                out.presenting = None;
                out.retry_at = None;
                out.stall_since = None;
                discarded = Some(t);
            } else if let Some(presenting) = out.presenting.clone() {
                // The paint thread has an older transition taken out for
                // synchronous render/presentation. Remember its destination as
                // source; the paint thread drops it when it sees the newer
                // sequence.
                dropped_presenting = true;
                if presenting.request_kind != RequestKind::Preview
                    && out.superseded_source.is_none()
                {
                    if let Some(snapshot) = out.latest_destination.clone() {
                        out.superseded_source = Some(SupersededSource {
                            sequence_id: presenting.sequence_id,
                            snapshot,
                            kind: presenting.request_kind,
                        });
                    }
                }
            }

            out.last_received_sequence = sequence_id;
            if request.kind == RequestKind::Workspace || request.kind == RequestKind::Set {
                out.requested_workspace = request.workspace.clone();
            }
            out.pending = Some(PendingRequest {
                request: request.clone(),
                prepared: None,
                prep_scheduled: false,
                prep_bytes: 0,
                prepared_bytes: 0,
                received_at,
                prep_started_at: None,
                prep_finished_at: None,
                prep_duration: None,
            });
            out.pending_prepared_bytes = 0;
            out.pending_prep_scheduled_bytes = 0;
            let mut counters = locks::lock(&self.counters);
            counters.max_pending_requests = counters.max_pending_requests.max(1);
        }

        let mut queued_events = Vec::new();
        if let Some(old) = old_pending {
            // Pending requests never started a transition; release any decoded
            // media and unblock waiters with an explicit discarded result.
            let state = RequestState::Discarded;
            self.record_result(RequestResult {
                sequence_id: old.request.sequence_id,
                output_id: old.request.output_id.clone(),
                workspace: old.request.workspace.clone(),
                workspace_id: old.request.workspace_id,
                path: old.request.path.clone(),
                state,
                outcome: None,
                error: Some("superseded by newer request".into()),
                kind: old.request.kind,
            });
        }
        if let Some(t) = discarded {
            self.record_discarded_transition(&t, "superseded by newer request", &mut queued_events);
        }
        if !queued_events.is_empty() || dropped_presenting {
            locks::lock(&self.queued_events).extend(queued_events);
        }

        if let Err((failed_seq, err)) = self.schedule_pending_preps(&handle) {
            if failed_seq == sequence_id {
                if let Some(handle) = self.get_output_handle(&output_id) {
                    let mut out = locks::lock(&handle);
                    out.take_pending();
                    out.pending_prepared_bytes = 0;
                    out.pending_prep_scheduled_bytes = 0;
                }
                locks::lock(&self.counters).overload_events += 1;
                return Err(EngineError::Overloaded(err));
            }
        }
        self.notify_wake();
        Ok(sequence_id)
    }
}

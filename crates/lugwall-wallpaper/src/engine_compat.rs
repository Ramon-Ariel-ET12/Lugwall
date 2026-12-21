use super::*;

impl Engine {
    // -----------------------------------------------------------------------
    // Compatibility synchronous helpers
    // -----------------------------------------------------------------------

    pub(crate) fn drive_until(
        &self,
        sequence_id: u64,
        terminal: bool,
        timeout: Duration,
    ) -> Result<RequestResult, EngineError> {
        let deadline = Instant::now() + timeout;
        loop {
            let observed = self.wake_generation();
            let now = Instant::now();
            let _ = self.step_presentations(now);
            if let Some(result) = self.request_result(sequence_id) {
                match result.state {
                    RequestState::Failed | RequestState::Discarded => {
                        return Err(EngineError::Preparation(
                            result.error.unwrap_or_else(|| "paint failed".into()),
                        ))
                    }
                    RequestState::Completed => return Ok(result),
                    RequestState::Prepared if !terminal => return Ok(result),
                    RequestState::Prepared => {}
                }
            }
            if self.is_stopping() {
                return Err(EngineError::Stopping);
            }
            if Instant::now() >= deadline {
                return Err(EngineError::Preparation(
                    "timed out waiting for transition".into(),
                ));
            }
            let wait = match self.next_deadline(now) {
                Some(next) => next
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1))
                    .min(Duration::from_millis(50)),
                None => Duration::from_millis(50),
            };
            let _ = self.wait_for_wake(observed, Some(wait));
        }
    }

    pub(crate) fn outcome_from_result(result: RequestResult) -> Result<SetOutcome, EngineError> {
        if matches!(result.state, RequestState::Failed | RequestState::Discarded) {
            return Err(EngineError::Preparation(
                result.error.unwrap_or_else(|| "paint failed".into()),
            ));
        }
        result
            .outcome
            .ok_or_else(|| EngineError::Preparation("request prepared without an outcome".into()))
    }

    pub(crate) fn present_directed(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
        effect: Effect,
        dir: Direction,
    ) -> Result<SetOutcome, EngineError> {
        let settings = *locks::lock(&self.transition);
        let workspace_id = workspace.and_then(|ws| ws.parse::<i32>().ok());
        let request = PaintRequest {
            sequence_id: self.next_sequence_id(),
            output_id: monitor.to_string(),
            workspace: workspace.map(str::to_string),
            workspace_id,
            path: path.to_string(),
            effect,
            direction: Some(dir),
            duration_ms: settings.duration_ms,
            easing: settings.easing,
            kind: RequestKind::Preview,
            persist_assignment: false,
            received_at: None,
        };
        let seq = self.submit_request(request)?;
        let result = self.drive_until(seq, true, Duration::from_secs(30))?;
        Self::outcome_from_result(result)
    }

    pub fn present(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
    ) -> Result<SetOutcome, EngineError> {
        self.present_directed(monitor, workspace, path, self.effect(), Direction::Flat)
    }

    pub fn set_wallpaper(
        &self,
        monitor: &str,
        workspace: &str,
        path: &str,
    ) -> Result<SetOutcome, EngineError> {
        if !assign::valid_monitor(monitor) {
            return Err(EngineError::Assign(assign::AssignError::InvalidMonitor(
                monitor.to_string(),
            )));
        }
        self.validate_wallpaper(path)?;
        let settings = *locks::lock(&self.transition);
        let request = PaintRequest {
            sequence_id: self.next_sequence_id(),
            output_id: monitor.to_string(),
            workspace: Some(workspace.to_string()),
            workspace_id: workspace.parse::<i32>().ok(),
            path: path.to_string(),
            effect: settings.effect,
            direction: Some(Direction::Flat),
            duration_ms: settings.duration_ms,
            easing: settings.easing,
            kind: RequestKind::Set,
            persist_assignment: true,
            received_at: None,
        };
        let seq = self.submit_request(request)?;
        let result = self.drive_until(seq, true, Duration::from_secs(30))?;
        Self::outcome_from_result(result)
    }

    pub(crate) fn validate_batch_entries(
        &self,
        entries: &[(String, String)],
    ) -> Result<(), EngineError> {
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        for (workspace, path) in entries {
            if workspace.is_empty() || workspace.chars().any(|c| c.is_control()) {
                return Err(EngineError::Decode(decode::DecodeError::Decode {
                    path: path.clone(),
                    detail: format!("invalid workspace '{workspace}'"),
                }));
            }
            if !seen.insert(workspace.as_str()) {
                return Err(EngineError::Decode(decode::DecodeError::Decode {
                    path: path.clone(),
                    detail: format!("duplicate workspace '{workspace}'"),
                }));
            }
            self.validate_wallpaper(path)?;
        }
        Ok(())
    }

    /// Restore a saved assignment map (batch rollback after asynchronous
    /// preparation failure).
    pub fn restore_assignments(
        &self,
        monitor: &str,
        previous: BTreeMap<String, String>,
    ) -> Result<(), EngineError> {
        locks::lock(&self.assignments)
            .replace_monitor(monitor, previous)
            .map_err(EngineError::from)
    }

    /// Validate and persist a batch atomically, then submit (without waiting)
    /// the paint request for the active workspace when it is part of the
    /// batch. The caller waits for the preparation result on its own thread
    /// while the paint thread keeps stepping animations.
    pub fn set_wallpapers_batch_async(
        &self,
        monitor: &str,
        entries: &[(String, String)],
        active_workspace: Option<&str>,
    ) -> Result<Option<u64>, EngineError> {
        if !assign::valid_monitor(monitor) {
            return Err(EngineError::Assign(assign::AssignError::InvalidMonitor(
                monitor.to_string(),
            )));
        }
        self.validate_batch_entries(entries)?;
        let active =
            active_workspace.and_then(|ws| entries.iter().find(|(workspace, _)| workspace == ws));
        let previous_map = locks::lock(&self.assignments).workspaces_for(monitor);
        if let Some((_, path)) = active {
            if !is_animated(path) && self.still(path).is_none() {
                return Err(EngineError::Decode(decode::DecodeError::Decode {
                    path: path.clone(),
                    detail: "unsupported or corrupt image".into(),
                }));
            }
        }
        locks::lock(&self.assignments).set_many(monitor, entries.iter().cloned())?;
        let Some((workspace, path)) = active else {
            return Ok(None);
        };
        let settings = *locks::lock(&self.transition);
        let request = PaintRequest {
            sequence_id: self.next_sequence_id(),
            output_id: monitor.to_string(),
            workspace: Some(workspace.clone()),
            workspace_id: workspace.parse::<i32>().ok(),
            path: path.clone(),
            effect: settings.effect,
            direction: Some(Direction::Flat),
            duration_ms: settings.duration_ms,
            easing: settings.easing,
            kind: RequestKind::Preview,
            persist_assignment: false,
            received_at: None,
        };
        match self.submit_request(request) {
            Ok(seq) => Ok(Some(seq)),
            Err(e) => {
                let _ = locks::lock(&self.assignments).replace_monitor(monitor, previous_map);
                Err(e)
            }
        }
    }

    pub fn set_wallpapers_batch(
        &self,
        monitor: &str,
        entries: &[(String, String)],
        active_workspace: Option<&str>,
    ) -> Result<Option<SetOutcome>, EngineError> {
        let previous_active = active_workspace.and_then(|ws| self.get(monitor, ws));
        let previous_map = locks::lock(&self.assignments).workspaces_for(monitor);
        let Some(seq) = self.set_wallpapers_batch_async(monitor, entries, active_workspace)? else {
            return Ok(None);
        };
        match self
            .drive_until(seq, true, Duration::from_secs(30))
            .and_then(Self::outcome_from_result)
        {
            Ok(outcome) => Ok(Some(outcome)),
            Err(e) => {
                let _ = self.restore_assignments(monitor, previous_map);
                if let Some(workspace) = active_workspace {
                    if let Some(previous) = previous_active {
                        let _ = self.present_directed(
                            monitor,
                            Some(workspace),
                            &previous,
                            self.effect(),
                            Direction::Flat,
                        );
                    }
                }
                Err(e)
            }
        }
    }

    pub(crate) fn latest_target(&self, monitor: &str, workspace: i32) -> Option<String> {
        self.get(monitor, &workspace.to_string())
    }

    pub(crate) fn should_skip_repaint(&self, monitor: &str, workspace: i32, path: &str) -> bool {
        let Some(handle) = self.get_output_handle(monitor) else {
            return false;
        };
        let out = locks::lock(&handle);
        if out.incomplete {
            return false;
        }
        if out.requested_workspace.as_deref() == Some(workspace.to_string().as_str()) {
            if let Some(pending) = out.pending.values().last() {
                if pending.request.workspace.as_deref() == Some(workspace.to_string().as_str())
                    && pending.request.path == path
                {
                    return true;
                }
            }
            if let Some(active) = out.active.iter().max_by_key(|t| t.sequence_id) {
                if active.destination.workspace.as_deref() == Some(workspace.to_string().as_str())
                    && active.destination.path == path
                {
                    return true;
                }
            }
        }
        out.presented_workspace.as_deref() == Some(workspace.to_string().as_str())
            && out.presented_path.as_deref() == Some(path)
    }

    pub fn apply_current(&self) {
        let mons = crate::monitor::discover().unwrap_or_default();
        let active: Vec<(String, i32)> = mons.into_iter().map(|m| (m.name, m.workspace)).collect();
        self.apply_current_known(&active);
    }

    pub fn apply_current_known(&self, active: &[(String, i32)]) -> Vec<(String, i32)> {
        self.repaint_active(active, None)
    }

    pub fn repaint_active(
        &self,
        active: &[(String, i32)],
        effect: Option<Effect>,
    ) -> Vec<(String, i32)> {
        let settings = *locks::lock(&self.transition);
        let eff = effect.unwrap_or(settings.effect);
        let mut submitted = Vec::new();
        let mut painted = Vec::new();
        for (name, workspace) in active {
            let Some(path) = self.latest_target(name, *workspace) else {
                continue;
            };
            if effect.is_none() && self.should_skip_repaint(name, *workspace, &path) {
                continue;
            }
            let request = PaintRequest {
                sequence_id: self.next_sequence_id(),
                output_id: name.clone(),
                workspace: Some(workspace.to_string()),
                workspace_id: Some(*workspace),
                path,
                effect: eff,
                direction: None,
                duration_ms: settings.duration_ms,
                easing: settings.easing,
                kind: if effect.is_some() {
                    RequestKind::Reassert
                } else {
                    RequestKind::Workspace
                },
                persist_assignment: false,
                received_at: None,
            };
            match self.submit_request(request) {
                Ok(seq) => {
                    submitted.push(seq);
                    painted.push((name.clone(), *workspace));
                }
                Err(e) => debug_log(&format!("repaint submit failed for {name}: {e}")),
            }
        }
        for seq in submitted {
            if let Err(e) = self.drive_until(seq, true, Duration::from_secs(30)) {
                debug_log(&format!("repaint sequence {seq} failed: {e}"));
            }
        }
        painted
    }
}

use super::*;

impl Engine {
    pub fn refresh_sizes(&self) {
        if let Ok(mons) = crate::monitor::discover() {
            let mut sizes = locks::lock(&self.sizes);
            for m in mons {
                if m.width > 0 && m.height > 0 {
                    sizes.insert(m.name, (m.width, m.height));
                }
            }
        }
    }

    /// Set output sizes without querying hyprctl (tests and deterministic
    /// harnesses).
    pub fn set_output_size(&self, monitor: &str, width: u32, height: u32) {
        locks::lock(&self.sizes).insert(monitor.to_string(), (width, height));
    }

    pub fn stop_monitor_player(&self, monitor: &str) {
        if let Some(handle) = self.get_output_handle(monitor) {
            let mut out = locks::lock(&handle);
            out.playing_path = None;
            out.playback.clear();
            out.live_frames.clear();
            out.live_pending_present = false;
        }
        self.player.stop(monitor);
    }

    pub fn stop_all_players(&self) {
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        for handle in handles {
            let monitor = {
                let mut out = locks::lock(&handle);
                let monitor = out.output_id.clone();
                let had = out.playing_path.take().is_some() || !out.playback.is_empty();
                out.playback.clear();
                out.live_frames.clear();
                out.live_pending_present = false;
                (monitor, had)
            };
            if monitor.1 {
                self.player.stop(&monitor.0);
            }
        }
    }

    /// Forget outputs that disappeared (hotplug). Active/pending transitions on
    /// removed outputs are failed/released explicitly (exceptional lifecycle
    /// case); remaining outputs are untouched.
    pub fn retain_monitors(&self, present: &[String]) {
        let keep = |monitor: &str| present.iter().any(|p| p == monitor);
        let removed: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let mut outputs = locks::lock(&self.outputs);
            let names: Vec<String> = outputs.keys().filter(|name| !keep(name)).cloned().collect();
            names
                .into_iter()
                .filter_map(|n| outputs.remove(&n).map(|h| (n, h)))
                .collect()
        };
        for (name, handle) in removed {
            let (pending, active, playing, output_id) = {
                let mut out = locks::lock(&handle);
                let pending = out.take_pending();
                let active: Option<ActiveTransition> = out.active.take();
                out.presenting = None;
                out.superseded_source = None;
                out.incomplete = true;
                out.live_frames.clear();
                out.live_pending_present = false;
                (
                    pending,
                    active,
                    out.playing_path
                        .take()
                        .or_else(|| out.playback.keys().next().cloned()),
                    out.output_id.clone(),
                )
            };
            if let Some(p) = pending {
                locks::lock(&self.counters).failed_requests += 1;
                self.record_result(RequestResult {
                    sequence_id: p.request.sequence_id,
                    output_id: name.clone(),
                    workspace: p.request.workspace.clone(),
                    workspace_id: p.request.workspace_id,
                    path: p.request.path.clone(),
                    state: RequestState::Failed,
                    outcome: None,
                    error: Some("output removed".to_string()),
                    kind: p.request.kind,
                });
            }
            if let Some(t) = active {
                locks::lock(&self.counters).failed_transitions += 1;
                locks::lock(&self.counters).released_transitions += 1;
                self.record_result(RequestResult {
                    sequence_id: t.sequence_id,
                    output_id: name.clone(),
                    workspace: t.destination.workspace.clone(),
                    workspace_id: t.destination.workspace_id,
                    path: t.destination.path.clone(),
                    state: RequestState::Failed,
                    outcome: None,
                    error: Some("output removed".to_string()),
                    kind: t.request_kind,
                });
            }
            if playing.is_some() {
                self.player.stop(&output_id);
            }
            debug_log(&format!("retain_monitors: removed output {name}"));
        }
        locks::lock(&self.sizes).retain(|monitor, _| keep(monitor));
    }

    pub(crate) fn output_size(&self, monitor: &str) -> Option<(u32, u32)> {
        locks::lock(&self.sizes).get(monitor).copied()
    }

    #[cfg(test)]
    pub(crate) fn assignments_dir(&self) -> PathBuf {
        locks::lock(&self.assignments).dir().to_path_buf()
    }

    pub fn player_name(&self) -> Option<&'static str> {
        self.player.available().then(|| self.player.name())
    }

    pub fn degraded(&self) -> bool {
        !self.backend.available()
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    pub fn set_transition_ms(&self, ms: u64) {
        locks::lock(&self.transition).duration_ms = ms.clamp(50, 2000);
    }

    pub fn transition_ms(&self) -> u64 {
        locks::lock(&self.transition).duration_ms
    }

    pub fn set_easing(&self, easing: Easing) {
        locks::lock(&self.transition).easing = easing;
    }

    pub fn easing(&self) -> Easing {
        locks::lock(&self.transition).easing
    }

    pub fn set_effect(&self, effect: Effect) {
        locks::lock(&self.transition).effect = effect;
    }

    pub fn effect(&self) -> Effect {
        locks::lock(&self.transition).effect
    }

    pub fn get(&self, monitor: &str, workspace: &str) -> Option<String> {
        locks::lock(&self.assignments)
            .get(monitor, workspace)
            .map(str::to_string)
    }

    pub fn workspaces_for(&self, monitor: &str) -> BTreeMap<String, String> {
        locks::lock(&self.assignments).workspaces_for(monitor)
    }

    pub fn monitors(&self) -> Vec<String> {
        locks::lock(&self.assignments).monitors()
    }

    pub fn palette_input(&self, path: &str) -> PathBuf {
        match palette_source_for(path) {
            PaletteSource::Still(p) => p,
            PaletteSource::PosterNeeded(p) => {
                let thumb = player::palette_thumb_path(&self.poster_dir, &p);
                if thumb.is_file() {
                    thumb
                } else {
                    player::poster_path(&self.poster_dir, &p)
                }
            }
        }
    }
}

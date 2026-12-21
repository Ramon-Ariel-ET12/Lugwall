use super::chains::{run_batch, run_chain, sync_committed_theme};
use super::*;

/// What a batch of queued jobs asks for.
pub(crate) struct SetPlan {
    pub(crate) job: Job,
    /// Older requests for the same target, answered with an explicit
    /// superseded error (never the newer request's report or path).
    pub(crate) superseded: Vec<mpsc::Sender<Result<(ChainReport, EventOperation), String>>>,
}

pub(crate) enum PlanOp {
    Set(SetPlan),
    SetBatch(Job),
    Preview(PreviewJob),
    Repaint { switches: Vec<Switch>, force: bool },
    Reconcile,
}

#[allow(dead_code)]
pub(crate) struct Drain {
    /// Newest `Set` for compatibility with the coalescing tests.
    pub(crate) set_job: Option<Job>,
    pub(crate) superseded: Vec<()>,
    /// Ordered operations; preserves arrival order between Sets, previews
    /// and repaints while still coalescing repeated targets.
    pub(crate) ops: Vec<PlanOp>,
    /// At least one repaint was queued.
    pub(crate) want_current: bool,
    /// Paint even when the engine believes the monitor already shows the
    /// target (used by the startup pass).
    pub(crate) force_current: bool,
    /// Every switch queued in this batch, in arrival order. One slot could
    /// only describe one monitor, so a simultaneous two-output change lost one
    /// side.
    pub(crate) switches: Vec<Switch>,
    /// A monitor was added or removed: re-discover instead of trusting caches.
    pub(crate) monitors_changed: bool,
    /// Newest preview per monitor (summary; execution uses `ops`).
    pub(crate) previews: Vec<PreviewJob>,
    /// Startup waiters signalled after the batch's palette priming and paint.
    pub(crate) startup_done: Vec<mpsc::Sender<()>>,
}

#[allow(dead_code)]
impl Drain {
    /// True when the batch cannot be attributed from the events alone: a
    /// hotplug, or any switch that does not name both monitor and workspace.
    pub(crate) fn needs_discovery(&self) -> bool {
        self.monitors_changed
            || self.switches.iter().any(|s| {
                s.monitor.is_none() && (s.workspace.is_some() || !s.workspace_list_changed)
            })
    }

    /// A workspace was created/destroyed. On a single output the workspace
    /// events already describe everything; with several outputs another
    /// monitor's active workspace can change without its own event.
    pub(crate) fn has_workspace_list_change(&self) -> bool {
        self.switches.iter().any(|s| s.workspace_list_changed)
    }
}

/// Collapse queued jobs into the work that must run.
///
/// Split out of the worker loop so the rule that matters is testable: a `Set`
/// is a promise to paint and answer, so it is never dropped in favour of a
/// repaint.
pub(crate) fn target(job: &Job) -> Option<(String, String)> {
    match job {
        Job::Set {
            monitor, workspace, ..
        } => Some((monitor.clone(), workspace.clone())),
        _ => None,
    }
}

pub(crate) fn drain(queued: Vec<Job>) -> Drain {
    let mut out = Drain {
        set_job: None,
        superseded: Vec::new(),
        ops: Vec::new(),
        want_current: false,
        force_current: false,
        switches: Vec::new(),
        monitors_changed: false,
        previews: Vec::new(),
        startup_done: Vec::new(),
    };
    for job in queued {
        match job {
            Job::Set { .. } => {
                let key = target(&job).expect("set job has a target");
                let mut superseded = Vec::new();
                if let Some(pos) = out.ops.iter().position(
                    |op| matches!(op, PlanOp::Set(plan) if target(&plan.job) == Some(key.clone())),
                ) {
                    if let PlanOp::Set(plan) = out.ops.remove(pos) {
                        superseded = plan.superseded;
                        if let Job::Set { reply, .. } = plan.job {
                            superseded.push(reply);
                        }
                        out.superseded.push(());
                    }
                }
                out.set_job = Some(job.clone());
                out.ops.push(PlanOp::Set(SetPlan { job, superseded }));
            }
            Job::SetBatch { .. } => {
                out.ops.push(PlanOp::SetBatch(job));
            }
            Job::ApplyCurrent { switch } => {
                out.want_current = true;
                out.monitors_changed |= switch.monitors_changed;
                out.switches.push(switch.clone());
                if let Some(PlanOp::Repaint { switches, .. }) = out.ops.last_mut() {
                    switches.push(switch);
                } else {
                    out.ops.push(PlanOp::Repaint {
                        switches: vec![switch],
                        force: false,
                    });
                }
            }
            Job::StartupPaint { done } => {
                out.want_current = true;
                out.force_current = true;
                out.switches.push(Switch::default());
                out.startup_done.push(done);
                if let Some(PlanOp::Repaint { switches, force }) = out.ops.last_mut() {
                    switches.push(Switch::default());
                    *force = true;
                } else {
                    out.ops.push(PlanOp::Repaint {
                        switches: vec![Switch::default()],
                        force: true,
                    });
                }
            }
            Job::Reconcile => {
                out.ops.push(PlanOp::Reconcile);
            }
            Job::Stop => {}
            Job::Preview {
                monitor,
                path,
                reply,
            } => {
                if let Some(pos) = out
                    .ops
                    .iter()
                    .position(|op| matches!(op, PlanOp::Preview(p) if p.monitor == monitor))
                {
                    if let PlanOp::Preview(old) = out.ops.remove(pos) {
                        let _ = old
                            .reply
                            .send(Err("preview superseded by a newer request".into()));
                    }
                }
                if let Some(pos) = out.previews.iter().position(|p| p.monitor == monitor) {
                    out.previews.remove(pos);
                }
                out.previews.push(PreviewJob {
                    monitor: monitor.clone(),
                    path: path.clone(),
                    reply: reply.clone(),
                });
                out.ops.push(PlanOp::Preview(PreviewJob {
                    monitor,
                    path,
                    reply,
                }));
            }
        }
    }
    // A Set in the same batch already paints the target; never let a forced
    // startup repaint override it with an older mapping.
    let has_set = out.ops.iter().any(|op| matches!(op, PlanOp::Set(_)));
    if has_set {
        for op in &mut out.ops {
            if let PlanOp::Repaint { force, .. } = op {
                *force = false;
            }
        }
        out.force_current = false;
    }
    out
}

pub(crate) fn switches_need_discovery(switches: &[Switch], monitors_changed: bool) -> bool {
    monitors_changed
        || switches
            .iter()
            .any(|s| s.monitor.is_none() && (s.workspace.is_some() || !s.workspace_list_changed))
}

pub(crate) fn wait_paint_prepared(
    inner: &Inner,
    sequence: u64,
    terminal: bool,
) -> Result<lugwall_wallpaper::RequestResult, String> {
    inner
        .engine
        .wait_for_request(sequence, terminal, Duration::from_secs(30))
        .ok_or_else(|| "timed out waiting for wallpaper preparation".to_string())
}

pub(crate) fn run_preview(
    inner: &Inner,
    monitor: &str,
    path: Option<String>,
) -> Result<(), String> {
    if inner.stopping.load(Ordering::SeqCst) {
        return Err("daemon is stopping".to_string());
    }
    let resolved = match path {
        Some(path) => Some(path),
        None => {
            let active_workspace = lugwall_wallpaper::monitor::discover()
                .ok()
                .and_then(|mons| {
                    mons.into_iter()
                        .find(|m| m.name == monitor)
                        .map(|m| m.workspace.to_string())
                });
            active_workspace
                .and_then(|ws| inner.engine.get(monitor, &ws))
                .or_else(|| inner.engine.get(monitor, "1"))
                .or_else(|| inner.engine.workspaces_for(monitor).into_values().next())
        }
    };
    let Some(path) = resolved else {
        inner.engine.stop_monitor_player(monitor);
        return Ok(());
    };
    let seq = inner
        .engine
        .submit_set(
            monitor,
            None,
            &path,
            inner.engine.effect(),
            inner.engine.transition_ms(),
            inner.engine.easing(),
            RequestKind::Preview,
            false,
        )
        .map_err(|e| e.to_string())?;
    let result = wait_paint_prepared(inner, seq, true)?;
    if matches!(result.state, RequestState::Failed | RequestState::Discarded) {
        return Err(result.error.unwrap_or_else(|| "preview failed".to_string()));
    }
    Ok(())
}

pub(crate) fn submit_workspace_transition(
    inner: &Inner,
    monitor: &str,
    workspace: i32,
    path: &str,
    force_cut: bool,
) -> Result<u64, String> {
    let request = PaintRequest {
        sequence_id: 0,
        output_id: monitor.to_string(),
        workspace: Some(workspace.to_string()),
        workspace_id: Some(workspace),
        path: path.to_string(),
        effect: if force_cut {
            Effect::Cut
        } else {
            inner.engine.effect()
        },
        direction: if force_cut {
            Some(lugwall_wallpaper::transition::Direction::Flat)
        } else {
            None
        },
        duration_ms: inner.engine.transition_ms(),
        easing: inner.engine.easing(),
        kind: if force_cut {
            RequestKind::Reassert
        } else {
            RequestKind::Workspace
        },
        persist_assignment: false,
        received_at: Some(Instant::now()),
    };
    inner
        .engine
        .submit_request(request)
        .map_err(|e| e.to_string())
}

pub(crate) fn reconcile_monitors(inner: &Inner) {
    if inner.stopping.load(Ordering::SeqCst) {
        return;
    }
    let mons = match lugwall_wallpaper::monitor::discover() {
        Ok(mons) if !mons.is_empty() => mons,
        Ok(_) => {
            debug_log("discovery returned no monitors; keeping previous mapping");
            return;
        }
        Err(e) => {
            debug_log(&format!("discovery failed ({e}); keeping previous mapping"));
            return;
        }
    };
    if let Some(focused) = mons.iter().find(|m| m.focused) {
        *lugwall_wallpaper::locks::lock(&inner.focused_monitor) = Some(focused.name.clone());
    }
    *lugwall_wallpaper::locks::lock(&inner.known_active) =
        mons.iter().map(|m| (m.name.clone(), m.workspace)).collect();
    let present: Vec<String> = mons.iter().map(|m| m.name.clone()).collect();
    inner.engine.retain_monitors(&present);
    inner.engine.refresh_sizes();
    inner.set_known_monitors(&present);
    for m in &mons {
        let Some(path) = inner.engine.get(&m.name, &m.workspace.to_string()) else {
            continue;
        };
        if inner.engine.shows(&m.name, m.workspace) {
            continue;
        }
        if let Err(e) = submit_workspace_transition(inner, &m.name, m.workspace, &path, false) {
            debug_log(&format!(
                "reconcile switch {} ws {} failed: {e}",
                m.name, m.workspace
            ));
        }
    }
    inner.note_backend_change();
}

pub(crate) fn apply_repaint_plan(
    inner: &Inner,
    active: &mut Vec<(String, i32)>,
    switches: &[Switch],
    force: bool,
) -> bool {
    if inner.stopping.load(Ordering::SeqCst) {
        return false;
    }
    let monitors_changed = switches.iter().any(|s| s.monitors_changed);
    let needs_discovery = switches_need_discovery(switches, monitors_changed);
    let soft_discovery = switches.iter().any(|s| s.workspace_list_changed);
    if force {
        let mons = match lugwall_wallpaper::monitor::discover() {
            Ok(m) => m,
            Err(e) => {
                debug_log(&format!("startup discovery failed: {e}"));
                return false;
            }
        };
        if let Some(focused) = mons.iter().find(|m| m.focused) {
            *lugwall_wallpaper::locks::lock(&inner.focused_monitor) = Some(focused.name.clone());
        }
        *lugwall_wallpaper::locks::lock(&inner.known_active) =
            mons.iter().map(|m| (m.name.clone(), m.workspace)).collect();
        *active = mons.iter().map(|m| (m.name.clone(), m.workspace)).collect();
        let present: Vec<String> = mons.iter().map(|m| m.name.clone()).collect();
        inner.engine.retain_monitors(&present);
        inner.engine.refresh_sizes();
        inner.set_known_monitors(&present);
        let mut sequences = Vec::new();
        for m in &mons {
            let Some(path) = inner.engine.get(&m.name, &m.workspace.to_string()) else {
                continue;
            };
            match submit_workspace_transition(inner, &m.name, m.workspace, &path, true) {
                Ok(seq) => sequences.push(seq),
                Err(e) => debug_log(&format!("startup paint {} failed: {e}", m.name)),
            }
        }
        for seq in sequences {
            let _ = wait_paint_prepared(inner, seq, true);
        }
    } else if needs_discovery || (soft_discovery && active.len() > 1) {
        reconcile_monitors(inner);
    } else {
        let mut named: Vec<(String, i32)> = Vec::new();
        for switch in switches {
            let (Some(monitor), Some(workspace)) = (&switch.monitor, switch.workspace) else {
                continue;
            };
            named.retain(|(m, _)| m != monitor);
            named.push((monitor.clone(), workspace));
        }
        for (monitor, workspace) in &named {
            if let Some(entry) = active.iter_mut().find(|(m, _)| m == monitor) {
                entry.1 = *workspace;
            } else {
                active.push((monitor.clone(), *workspace));
            }
            if let Some(path) = inner.engine.get(monitor, &workspace.to_string()) {
                if let Err(e) =
                    submit_workspace_transition(inner, monitor, *workspace, &path, force)
                {
                    debug_log(&format!("switch {monitor} ws {workspace} failed: {e}"));
                }
            }
        }
    }
    inner.note_backend_change();
    debug_log(&format!("switch -> {active:?}"));
    true
}

pub(crate) fn worker_loop(inner: Arc<Inner>, rx: mpsc::Receiver<Job>) {
    let mut active: Vec<(String, i32)> = Vec::new();
    loop {
        let first = match rx.recv() {
            Ok(job) => job,
            Err(_) => break,
        };
        if matches!(first, Job::Stop) || inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        let mut queued = vec![first];
        while queued.len() < DRAIN_BATCH_MAX {
            match rx.try_recv() {
                Ok(job) => queued.push(job),
                Err(_) => break,
            }
        }
        let mut plan = drain(queued);
        let has_set = plan
            .ops
            .iter()
            .any(|op| matches!(op, PlanOp::Set(_) | PlanOp::SetBatch(_)));
        for op in std::mem::take(&mut plan.ops) {
            match op {
                PlanOp::Set(SetPlan { job, superseded }) => {
                    if let Job::Set {
                        monitor,
                        workspace,
                        path,
                        ..
                    } = &job
                    {
                        debug_log(&format!("set: {monitor} ws {workspace} -> {path}"));
                    }
                    let op = inner.hub.begin_operation();
                    let seq = op.seq();
                    let report = run_chain(&inner, &job, seq);
                    if let Job::Set { reply, .. } = &job {
                        let _ = reply.send(Ok((report, op)));
                    }
                    for w in superseded {
                        let _ = w.send(Err("superseded by a newer wallpaper request".into()));
                    }
                }
                PlanOp::SetBatch(job) => {
                    if let Job::SetBatch {
                        monitor,
                        assignments,
                        ..
                    } = &job
                    {
                        debug_log(&format!(
                            "set_batch: {monitor} {} assignments",
                            assignments.len()
                        ));
                    }
                    let op = inner.hub.begin_operation();
                    let seq = op.seq();
                    let result = run_batch(&inner, &job, seq);
                    if let Job::SetBatch { reply, .. } = &job {
                        match result {
                            Ok(report) => {
                                let _ = reply.send(Ok((report, op)));
                            }
                            Err(e) => {
                                let _ = reply.send(Err((e, Some(op))));
                            }
                        }
                    } else {
                        op.finish();
                    }
                }
                PlanOp::Preview(PreviewJob {
                    monitor,
                    path,
                    reply,
                }) => {
                    let result = run_preview(&inner, &monitor, path);
                    let _ = reply.send(result);
                }
                PlanOp::Repaint { switches, force } => {
                    apply_repaint_plan(&inner, &mut active, &switches, force);
                }
                PlanOp::Reconcile => {
                    reconcile_monitors(&inner);
                }
            }
        }
        // Prime the palette after the startup paint has prepared its media:
        // an animated wallpaper's poster/thumbnail does not exist until then.
        if !plan.startup_done.is_empty() && !has_set {
            inner.prime_palette();
        }
        for done in plan.startup_done {
            let _ = done.send(());
        }
        inner.engine.trim_idle_heap();
    }
    inner.engine.stop_all_players();
}

/// The single presentation owner. It advances all active transitions,
/// evaluates the per-output compositor and presents at most one coherent frame
/// per output per available frame callback. Palette/template work never runs
/// on this thread.
pub(crate) fn paint_loop(inner: Arc<Inner>, engine: Arc<Engine>) {
    let settle = lugwall_wallpaper::watch::settle();
    let mut reasserts: HashMap<String, ReassertState> = HashMap::new();
    loop {
        let observed = engine.wake_generation();
        if inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        let report = engine.step_presentations_live();
        let now = Instant::now();
        for event in report.events {
            match event {
                EngineEvent::TransitionStarted {
                    output_id, kind, ..
                } => match kind {
                    RequestKind::Workspace | RequestKind::Startup => {
                        reasserts.insert(
                            output_id,
                            ReassertState {
                                remaining: 2,
                                due: now + settle / 2,
                            },
                        );
                    }
                    RequestKind::Set => {
                        reasserts.remove(&output_id);
                    }
                    RequestKind::Preview | RequestKind::Reassert => {}
                },
                EngineEvent::WallpaperCommitted {
                    output_id,
                    workspace: Some(workspace),
                    path,
                    palette_path,
                    kind: RequestKind::Workspace | RequestKind::Reassert,
                    ..
                } => {
                    inner.enqueue_theme_notice(ThemeNotice {
                        output_id,
                        workspace: Some(workspace),
                        path,
                        palette_path,
                    });
                }
                EngineEvent::RequestFailed {
                    output_id,
                    workspace_id,
                    ..
                }
                | EngineEvent::TransitionDiscarded {
                    output_id,
                    destination_workspace_id: workspace_id,
                    ..
                } => {
                    // A failed or discarded target must be retryable when the
                    // user returns to that workspace instead of being
                    // suppressed forever.
                    let mut last = lugwall_wallpaper::locks::lock(&inner.last_event_target);
                    if last
                        .get(&output_id)
                        .is_some_and(|(seen, _)| Some(*seen) == workspace_id)
                    {
                        last.remove(&output_id);
                    }
                }
                _ => {}
            }
        }
        // Post-switch correction cuts: only when no transition is active on
        // the output, so a correction never visually interrupts a running
        // animation. They are new transitions and never cancel older ones.
        let now = Instant::now();
        let due: Vec<String> = reasserts
            .iter()
            .filter(|(_, state)| state.due <= now)
            .map(|(monitor, _)| monitor.clone())
            .collect();
        for monitor in due {
            if inner.stopping.load(Ordering::SeqCst) {
                break;
            }
            if engine.has_activity(&monitor) {
                if let Some(state) = reasserts.get_mut(&monitor) {
                    state.due = now + Duration::from_millis(16);
                }
                continue;
            }
            let Some((workspace, workspace_id, path)) = engine.latest_committed_target(&monitor)
            else {
                reasserts.remove(&monitor);
                continue;
            };
            let request = PaintRequest {
                sequence_id: 0,
                output_id: monitor.clone(),
                workspace,
                workspace_id,
                path,
                effect: Effect::Cut,
                direction: Some(lugwall_wallpaper::transition::Direction::Flat),
                duration_ms: engine.transition_ms(),
                easing: engine.easing(),
                kind: RequestKind::Reassert,
                persist_assignment: false,
                received_at: Some(now),
            };
            if let Err(e) = engine.submit_request(request) {
                debug_log(&format!("reassert submit failed on {monitor}: {e}"));
                reasserts.remove(&monitor);
                continue;
            }
            if let Some(state) = reasserts.get_mut(&monitor) {
                if state.remaining > 1 {
                    state.remaining -= 1;
                    state.due = now + settle / 2;
                } else {
                    reasserts.remove(&monitor);
                }
            }
        }
        if inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        let deadline = engine.next_deadline(now);
        let reassert_due = reasserts.values().map(|state| state.due).min();
        let timeout = match (deadline, reassert_due) {
            (Some(a), Some(b)) => Some(
                a.min(b)
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            ),
            (Some(a), None) | (None, Some(a)) => Some(
                a.saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            ),
            (None, None) => None,
        };
        engine.wait_for_wake(observed, timeout);
    }
    engine.abort_for_shutdown("daemon stopping");
}

pub(crate) fn theme_loop(inner: Arc<Inner>) {
    while let Some(notice) = inner.theme_queue.take() {
        if inner.stopping.load(Ordering::SeqCst) {
            inner.theme_queue.finish();
            break;
        }
        sync_committed_theme(&inner, notice);
        inner.engine.trim_idle_heap();
        inner.theme_queue.finish();
    }
}

/// Dedicated workspace-switch worker: the compositor watcher thread only
/// enqueues events, so a multi-monitor `hyprctl` discovery cannot stall the
/// event socket reader.
pub(crate) fn switch_loop(inner: Arc<Inner>, rx: mpsc::Receiver<SwitchJob>) {
    while let Ok(job) = rx.recv() {
        match job {
            SwitchJob::Stop => break,
            SwitchJob::Switch(switch) => inner.process_switch(switch),
        }
    }
}

impl Inner {
    /// Regenerate and publish the palette for what is on screen, so a restarted
    /// daemon can answer `theme get` and flip variants before the next `set`.
    /// The palette cache makes this cheap (a file read plus a hash). Runs on the
    /// paint thread as part of the startup batch, so readiness can wait for it.
    pub(crate) fn prime_palette(&self) {
        // The whole decision is made under the publish lock: a client `set`
        // that wins the race must not be overwritten by the priming pass with
        // the pre-`set` wallpaper's palette.
        let _publish = lugwall_wallpaper::locks::lock(&self.publish_lock);
        if lugwall_wallpaper::locks::lock(&self.last_palette).is_some() {
            return;
        }
        // Prime from the *visible* workspace, not the first mapping found: the
        // bar would otherwise open on another workspace's colours.
        let active = lugwall_wallpaper::monitor::discover().unwrap_or_default();
        let visible = |name: &str, workspace: i32| self.engine.get(name, &workspace.to_string());
        // The global palette follows the focused monitor's visible wallpaper.
        let chosen = active
            .iter()
            .find(|m| m.focused)
            .and_then(|m| visible(&m.name, m.workspace).map(|p| (m.name.clone(), p)))
            .or_else(|| {
                active
                    .iter()
                    .find_map(|m| visible(&m.name, m.workspace).map(|p| (m.name.clone(), p)))
            })
            .or_else(|| {
                self.engine.monitors().into_iter().find_map(|m| {
                    self.engine
                        .workspaces_for(&m)
                        .into_values()
                        .next()
                        .map(|p| (m, p))
                })
            });
        let Some((monitor, path)) = chosen else {
            return;
        };
        let config = self.config_snapshot();
        let mode = self.requested_mode(&config);
        let input = self.engine.palette_input(&path);
        match app::generate(&config, Source::Image(input), mode, None) {
            Ok(palette) => {
                let published = app::publish(&config, &palette);
                eprintln!(
                    "lugwall: primed palette from {path} ({} templates, theme ok: {})",
                    published.outputs.len(),
                    published.all_ok()
                );
                *lugwall_wallpaper::locks::lock(&self.last_palette) = Some(palette);
                *lugwall_wallpaper::locks::lock(&self.last_theme_target) = Some((monitor, path));
            }
            Err(e) => eprintln!("lugwall: cannot prime the palette from {path}: {e}"),
        }
    }

    /// Offer a committed workspace palette sync. The global palette belongs
    /// to the focused monitor; commits from other outputs wait until focus
    /// moves there (which enqueues the then-current target).
    pub(crate) fn enqueue_theme_notice(&self, notice: ThemeNotice) {
        let focused = lugwall_wallpaper::locks::lock(&self.focused_monitor).clone();
        if let Some(monitor) = focused {
            if monitor != notice.output_id {
                return;
            }
        }
        self.theme_queue.offer(notice);
    }

    /// True while `notice` still describes the newest accepted palette target.
    pub(crate) fn theme_is_current(&self, notice: &ThemeNotice) -> bool {
        self.theme_queue.current().is_some_and(|latest| {
            latest.output_id == notice.output_id
                && latest.workspace == notice.workspace
                && latest.path == notice.path
                && latest.palette_path == notice.palette_path
        })
    }

    /// True when this exact monitor+wallpaper pair was already published.
    pub(crate) fn theme_target_matches(&self, notice: &ThemeNotice) -> bool {
        lugwall_wallpaper::locks::lock(&self.last_theme_target).as_ref()
            == Some(&(notice.output_id.clone(), notice.path.clone()))
    }

    pub(crate) fn mark_theme_target(&self, notice: &ThemeNotice) {
        *lugwall_wallpaper::locks::lock(&self.last_theme_target) =
            Some((notice.output_id.clone(), notice.path.clone()));
    }

    pub(crate) fn config_snapshot(&self) -> Config {
        lugwall_wallpaper::locks::lock(&self.config).clone()
    }

    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    pub(crate) fn note_backend_change(&self) {
        let degraded = self.engine.degraded();
        if self.backend_was_degraded.swap(degraded, Ordering::SeqCst) != degraded {
            self.hub.publish(
                crate::ipc::events::ENGINE_STATUS_CHANGED,
                serde_json::json!({
                    "engine": "wallpaper",
                    "status": if degraded { "degraded" } else { "ready" },
                }),
            );
        }
    }

    /// Mode a chain must generate: an explicit override beats the config.
    pub(crate) fn requested_mode(&self, config: &Config) -> RequestedMode {
        match lugwall_wallpaper::locks::lock(&self.variant_override).as_deref() {
            Some("light") => RequestedMode::Light,
            Some("dark") => RequestedMode::Dark,
            _ => app::variant_mode(config),
        }
    }

    /// Replace the cached monitor list after a successful discovery, so
    /// `known_monitors`/`first_monitor` do not keep naming an unplugged output.
    pub(crate) fn set_known_monitors(&self, monitors: &[String]) {
        let mut known = lugwall_wallpaper::locks::lock(&self.known_monitors);
        known.clear();
        known.extend(monitors.iter().cloned());
    }
}

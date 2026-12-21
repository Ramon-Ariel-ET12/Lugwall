use super::runtime::wait_paint_prepared;
use super::*;

pub(crate) fn run_batch(inner: &Inner, job: &Job, seq: u64) -> Result<BatchReport, String> {
    let Job::SetBatch {
        monitor,
        assignments,
        wallpaper_only,
        only_if_missing,
        ..
    } = job
    else {
        unreachable!("run_batch is only called for SetBatch jobs")
    };
    let t0 = Instant::now();
    // Validate the entire batch before filtering or touching assignments:
    // one bad workspace/path rejects the whole operation. Skipped entries
    // are validated here; the engine validates the applied entries before
    // its single write.
    let mut seen = std::collections::BTreeSet::new();
    for (workspace, _) in assignments {
        if workspace.is_empty() || workspace.chars().any(|c| c.is_control()) {
            return Err(format!("invalid workspace '{workspace}'"));
        }
        if !seen.insert(workspace.as_str()) {
            return Err(format!("duplicate workspace '{workspace}'"));
        }
    }
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    for (workspace, path) in assignments {
        if *only_if_missing && inner.engine.get(monitor, workspace).is_some() {
            inner
                .engine
                .validate_wallpaper(path)
                .map_err(|e| format!("{workspace}: {e}"))?;
            skipped.push((workspace.clone(), "already assigned".to_string()));
        } else {
            applied.push((workspace.clone(), path.clone()));
        }
    }
    // Discover the active workspace once so only the visible slot is painted.
    // In degraded mode (no compositor) there is nothing to paint; assignments
    // still persist normally.
    let active_workspace = if inner.engine.degraded() {
        None
    } else {
        let mons = lugwall_wallpaper::monitor::discover()
            .map_err(|e| format!("cannot discover monitors: {e}"))?;
        inner.set_known_monitors(&mons.iter().map(|m| m.name.clone()).collect::<Vec<_>>());
        let monitor_info = mons
            .iter()
            .find(|m| m.name == *monitor)
            .ok_or_else(|| format!("unknown monitor '{monitor}'"))?;
        Some(monitor_info.workspace.to_string())
    };
    let previous_map = inner.engine.workspaces_for(monitor);
    let painted = if applied.is_empty() {
        None
    } else {
        let request = inner
            .engine
            .set_wallpapers_batch_async(monitor, &applied, active_workspace.as_deref())
            .map_err(|e| e.to_string())?;
        match request {
            Some(seq) => match wait_paint_prepared(inner, seq, false) {
                Ok(result)
                    if !matches!(result.state, RequestState::Failed | RequestState::Discarded) =>
                {
                    result.outcome
                }
                Ok(result) => {
                    let _ = inner.engine.restore_assignments(monitor, previous_map);
                    return Err(result
                        .error
                        .unwrap_or_else(|| "batch wallpaper preparation failed".to_string()));
                }
                Err(error) => {
                    // A timeout/cancelled wait must not leave the new mapping
                    // persisted while reporting the batch as failed.
                    let _ = inner.engine.restore_assignments(monitor, previous_map);
                    return Err(error);
                }
            },
            None => None,
        }
    };
    let mut report = BatchReport {
        monitor: monitor.clone(),
        applied: applied.clone(),
        skipped,
        rendered_workspace: painted.as_ref().map(|outcome| outcome.workspace.clone()),
        wallpaper_only: *wallpaper_only,
        degraded: inner.engine.degraded(),
        palette_ran: false,
        palette_ok: false,
        palette_mode: String::new(),
        palette_cached: false,
        theme_ok: false,
        variant: String::new(),
        failed_stage: String::new(),
        failed_detail: String::new(),
    };
    if let Some(outcome) = painted {
        let wallpaper_stage = StageOutcome {
            ok: true,
            detail: outcome.path.display().to_string(),
            elapsed_ms: t0.elapsed().as_millis() as u64,
        };
        if *wallpaper_only {
            persist_pipeline(
                &inner.state_path,
                Some(seq),
                None,
                wallpaper_stage,
                failed("skipped"),
                failed("skipped"),
            );
            return Ok(report);
        }
        let base = ChainReport {
            monitor: monitor.clone(),
            workspace: outcome.workspace.clone(),
            path: outcome.path.display().to_string(),
            palette_ran: false,
            palette_ok: false,
            palette_mode: String::new(),
            palette_cached: false,
            theme_ok: false,
            variant: String::new(),
            degraded: inner.engine.degraded(),
            failed_stage: String::new(),
            failed_detail: String::new(),
        };
        let chain = colors_then_templates(
            inner,
            base,
            &outcome.palette_path,
            Some(seq),
            wallpaper_stage,
            None,
        );
        report.palette_ran = chain.palette_ran;
        report.palette_ok = chain.palette_ok;
        report.palette_mode = chain.palette_mode;
        report.palette_cached = chain.palette_cached;
        report.theme_ok = chain.theme_ok;
        report.variant = chain.variant;
        report.failed_stage = chain.failed_stage;
        report.failed_detail = chain.failed_detail;
        report.degraded = chain.degraded;
        Ok(report)
    } else {
        persist_pipeline(
            &inner.state_path,
            Some(seq),
            None,
            StageOutcome {
                ok: true,
                detail: format!("batch: {} assignment(s)", report.applied.len()),
                elapsed_ms: t0.elapsed().as_millis() as u64,
            },
            failed("skipped"),
            failed("skipped"),
        );
        Ok(report)
    }
}

pub(crate) fn run_chain(inner: &Inner, job: &Job, seq: u64) -> ChainReport {
    let Job::Set {
        monitor,
        workspace,
        path,
        wallpaper_only,
        ..
    } = job
    else {
        unreachable!("run_chain is only called for Set jobs")
    };
    let t0 = Instant::now();
    let base = ChainReport {
        monitor: monitor.clone(),
        workspace: workspace.clone(),
        path: path.clone(),
        palette_ran: false,
        palette_ok: false,
        palette_mode: String::new(),
        palette_cached: false,
        theme_ok: false,
        variant: String::new(),
        degraded: inner.engine.degraded(),
        failed_stage: String::new(),
        failed_detail: String::new(),
    };

    if inner.stopping.load(Ordering::SeqCst) {
        return ChainReport {
            failed_stage: "wallpaper".into(),
            failed_detail: "daemon is stopping".into(),
            ..base
        };
    }
    // Stage 1: wallpaper. Submit asynchronously to the paint thread and wait
    // only for preparation/admission, never blocking transition stepping.
    if let Err(e) = inner.engine.validate_wallpaper(path) {
        return ChainReport {
            failed_stage: "wallpaper".into(),
            failed_detail: e.to_string(),
            ..base
        };
    }
    let request = PaintRequest {
        sequence_id: 0,
        output_id: monitor.clone(),
        workspace: Some(workspace.clone()),
        workspace_id: workspace.parse::<i32>().ok(),
        path: path.clone(),
        effect: inner.engine.effect(),
        direction: Some(lugwall_wallpaper::transition::Direction::Flat),
        duration_ms: inner.engine.transition_ms(),
        easing: inner.engine.easing(),
        kind: RequestKind::Set,
        persist_assignment: true,
        received_at: Some(Instant::now()),
    };
    let outcome = match inner.engine.submit_request(request) {
        Ok(seq) => wait_paint_prepared(inner, seq, false).and_then(|result| {
            if matches!(result.state, RequestState::Failed | RequestState::Discarded) {
                Err(result
                    .error
                    .unwrap_or_else(|| "wallpaper paint failed".to_string()))
            } else {
                result
                    .outcome
                    .ok_or_else(|| "request prepared without an outcome".to_string())
            }
        }),
        Err(e) => Err(e.to_string()),
    };
    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            return ChainReport {
                failed_stage: "wallpaper".into(),
                failed_detail: e,
                ..base
            };
        }
    };
    let wallpaper_stage = StageOutcome {
        ok: true,
        detail: outcome.path.display().to_string(),
        elapsed_ms: t0.elapsed().as_millis() as u64,
    };

    persist_pipeline(
        &inner.state_path,
        Some(seq),
        None,
        wallpaper_stage.clone(),
        failed("skipped"),
        failed("skipped"),
    );

    if inner.stopping.load(Ordering::SeqCst) {
        return ChainReport {
            failed_stage: "color".into(),
            failed_detail: "daemon is stopping".into(),
            ..base
        };
    }
    if *wallpaper_only {
        // Neither color stage ran, so neither may be reported as applied:
        // clients use `palette` to decide whether to reload colors.
        return ChainReport {
            palette_mode: lugwall_wallpaper::locks::lock(&inner.last_palette)
                .as_ref()
                .map(|p| p.active_mode.as_str().to_string())
                .unwrap_or_default(),
            ..base
        };
    }

    colors_then_templates(
        inner,
        base,
        &outcome.palette_path,
        Some(seq),
        wallpaper_stage,
        None,
    )
}

/// Stages 2 and 3 for a wallpaper that is already on screen: palette, JSON
/// export, templates.
pub(crate) fn colors_then_templates(
    inner: &Inner,
    base: ChainReport,
    input: &Path,
    seq: Option<u64>,
    wallpaper_stage: StageOutcome,
    still_current: Option<&dyn Fn() -> bool>,
) -> ChainReport {
    if inner.stopping.load(Ordering::SeqCst) {
        return ChainReport {
            failed_stage: "color".into(),
            failed_detail: "daemon is stopping".into(),
            ..base
        };
    }
    if still_current.is_some_and(|current| !current()) {
        return base;
    }
    let config = inner.config_snapshot();
    // See `Inner::publish_lock`: one palette is published at a time.
    let _publish = lugwall_wallpaper::locks::lock(&inner.publish_lock);
    let t1 = Instant::now();
    let palette = match app::generate(
        &config,
        Source::Image(input.to_path_buf()),
        inner.requested_mode(&config),
        None,
    ) {
        Ok(p) => p,
        Err(e) => {
            persist_pipeline(
                &inner.state_path,
                seq,
                None,
                wallpaper_stage,
                failed(&e.to_string()),
                failed("skipped"),
            );
            return ChainReport {
                failed_stage: "color".into(),
                failed_detail: e.to_string(),
                ..base
            };
        }
    };
    // A newer workspace may have committed while this palette was generated:
    // drop the obsolete result before it can overwrite palette.json or the
    // live in-memory palette. The queued newer notice will publish instead.
    if still_current.is_some_and(|current| !current()) {
        return base;
    }
    let palette_stage = StageOutcome {
        ok: true,
        detail: format!("{} (cached: {})", palette.source.hex(), palette.from_cache),
        elapsed_ms: t1.elapsed().as_millis() as u64,
    };
    *lugwall_wallpaper::locks::lock(&inner.last_palette) = Some(palette.clone());

    // Stage 3: JSON export + templates.
    let t2 = Instant::now();
    let published = app::publish(&config, &palette);
    let theme_ok = published.all_ok();
    let theme_stage = StageOutcome {
        ok: theme_ok,
        detail: published
            .components
            .iter()
            .map(|c| format!("{}:{}", c.name, if c.ok { "ok" } else { "fail" }))
            .collect::<Vec<_>>()
            .join(","),
        elapsed_ms: t2.elapsed().as_millis() as u64,
    };
    persist_pipeline(
        &inner.state_path,
        seq,
        Some(palette.active_mode.as_str()),
        wallpaper_stage,
        palette_stage,
        theme_stage,
    );

    ChainReport {
        palette_ran: true,
        palette_ok: true,
        palette_mode: palette.active_mode.as_str().into(),
        palette_cached: palette.from_cache,
        theme_ok,
        variant: palette.active_mode.as_str().into(),
        failed_stage: if theme_ok {
            String::new()
        } else {
            "theme".into()
        },
        failed_detail: if theme_ok {
            String::new()
        } else {
            published.failure_summary()
        },
        ..base
    }
}

/// Synchronize palette/templates for a committed workspace transition on the
/// dedicated theme worker thread. Identity and media path come from the
/// transition's commit event, never from a later active-workspace lookup.
pub(crate) fn sync_committed_theme(inner: &Inner, notice: ThemeNotice) {
    if !inner.theme_is_current(&notice) || inner.theme_target_matches(&notice) {
        return;
    }
    let ws = notice.workspace.clone().unwrap_or_default();
    let base = ChainReport {
        monitor: notice.output_id.clone(),
        workspace: ws.clone(),
        path: notice.path.clone(),
        palette_ran: false,
        palette_ok: false,
        palette_mode: String::new(),
        palette_cached: false,
        theme_ok: false,
        variant: String::new(),
        degraded: inner.engine.degraded(),
        failed_stage: String::new(),
        failed_detail: String::new(),
    };
    let wallpaper_stage = StageOutcome {
        ok: true,
        detail: notice.path.clone(),
        elapsed_ms: 0,
    };
    let t0 = Instant::now();
    let mut op = inner.hub.begin_operation();
    let seq = op.seq();
    let current = || inner.theme_is_current(&notice);
    let report = colors_then_templates(
        inner,
        base,
        &notice.palette_path,
        Some(seq),
        wallpaper_stage,
        Some(&current),
    );
    if !report.palette_ran && report.failed_stage.is_empty() {
        // Superseded before publishing; the newer notice is already queued.
        op.finish();
        return;
    }
    if report.palette_ran && report.palette_ok && report.theme_ok {
        inner.mark_theme_target(&notice);
    }
    debug_log(&format!(
        "ws {ws} palette+templates in {} ms (palette ok: {}, theme ok: {})",
        t0.elapsed().as_millis(),
        report.palette_ok,
        report.theme_ok
    ));
    op.emit(
        crate::ipc::events::WALLPAPER_CHANGED,
        serde_json::json!({"monitor": report.monitor, "workspace": report.workspace,
                           "path": report.path}),
    );
    if report.failed_stage == "color" {
        op.emit(
            crate::ipc::events::PIPELINE_FAILED,
            serde_json::json!({"stage": "color", "detail": report.failed_detail}),
        );
    } else if report.palette_ran {
        if !report.palette_ok {
            op.emit(
                crate::ipc::events::PIPELINE_FAILED,
                serde_json::json!({"stage": report.failed_stage,
                                   "detail": report.failed_detail}),
            );
        } else {
            op.emit(
                crate::ipc::events::PALETTE_CHANGED,
                serde_json::json!({"mode": report.palette_mode,
                                   "from_cache": report.palette_cached}),
            );
            op.emit(
                crate::ipc::events::THEME_CHANGED,
                serde_json::json!({"variant": report.variant,
                                   "partial": !report.theme_ok}),
            );
            if !report.theme_ok {
                op.emit(
                    crate::ipc::events::PIPELINE_FAILED,
                    serde_json::json!({"stage": "theme", "detail": report.failed_detail}),
                );
            }
        }
    }
    op.finish();
}

pub(crate) fn failed(detail: &str) -> StageOutcome {
    StageOutcome {
        ok: false,
        detail: detail.into(),
        elapsed_ms: 0,
    }
}

pub(crate) fn persist_pipeline(
    state_path: &Path,
    seq: Option<u64>,
    variant: Option<&str>,
    wallpaper: StageOutcome,
    palette: StageOutcome,
    theme: StageOutcome,
) {
    if let Err(e) = AppliedState::update(state_path, |state| {
        // A switch-driven chain has no client sequence; leaving the recorded
        // one alone keeps `last_pipeline.seq` monotonic for clients that order
        // by it.
        if let Some(seq) = seq {
            // Client requests and switch chains can complete out of order. A
            // newer sequence already persisted must not be overwritten by an
            // older chain's stage outcomes just because its filesystem work
            // finished first.
            if seq >= state.last_pipeline.seq {
                state.last_pipeline = PipelineSummary {
                    wallpaper,
                    palette,
                    theme,
                    seq,
                    finished_ms: now_ms(),
                };
            }
        }
        if let Some(variant) = variant {
            state.variant = variant.to_string();
        }
    }) {
        eprintln!("lugwall: cannot persist the pipeline summary: {e}");
    }
}

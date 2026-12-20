//! Lugwall daemon (`lugwall __daemon`).
//!
//! Only the work that genuinely needs a persistent process lives here: owning a
//! layer-shell surface per output, driving animated wallpapers, and following
//! workspace switches so the visible workspace's wallpaper (and therefore its
//! palette) is the one applied. Everything else — palette generation, JSON
//! export, template rendering, configuration reads — is a plain function the
//! CLI runs without a daemon.
//!
//! A wallpaper change is one chain: wallpaper engine → color engine → palette
//! JSON → templates. The engines never call each other; this file's
//! [`Pipeline`] is what sequences them.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use lugwall_core::{paths, Config};

use crate::app;
use crate::ipc::{methods, EventHub, Handler, Response, RpcError};
use crate::pipeline::Pipeline;
use crate::state::AppliedState;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn graphics_json(info: &lugwall_wallpaper::render::GraphicsInfo) -> Value {
    json!({
        "requested": info.requested,
        "selected": info.selected,
        "api": info.api,
        "device": info.device_name,
        "device_type": info.device_type,
        "vendor_id": info.vendor_id,
        "device_id": info.device_id,
        "driver_version": info.driver_version,
        "presentation": info.presentation,
        "dmabuf": info.dmabuf,
        "explicit_sync": info.explicit_sync,
        "capabilities": {
            "scaling": info.capabilities.scaling,
            "transitions": info.capabilities.transitions,
            "blur": info.capabilities.blur,
            "dmabuf_export": info.capabilities.dmabuf_export,
            "explicit_sync": info.capabilities.explicit_sync,
        },
        "fallback_reason": info.fallback_reason,
    })
}

/// Shared daemon state behind the IPC handler.
pub struct Daemon {
    config_path: PathBuf,
    state_path: PathBuf,
    socket_path: Mutex<Option<PathBuf>>,
    pipeline: Pipeline,
    hub: Arc<EventHub>,
    start_ms: u64,
    /// A shutdown was requested (quit RPC or a termination signal). The accept
    /// loop and connection threads observe this and leave cleanly.
    stopping: AtomicBool,
    /// Guards the shutdown latch/condition variable below.
    shutdown_lock: Mutex<()>,
    shutdown_cv: Condvar,
    /// Ensures the shutdown side effects run exactly once.
    shutdown_started: AtomicBool,
    /// The shutdown side effects (players, final event, accept wake-up) ran.
    shutdown_done: AtomicBool,
}

impl Daemon {
    pub fn from_config(
        config: Config,
        config_path: PathBuf,
        state_path: PathBuf,
    ) -> Result<Arc<Self>, String> {
        // The sequence number is persisted with the last summary; restarting at
        // 1 would make events go backwards for a client that orders by `seq`.
        let state = AppliedState::load(&state_path).map_err(|e| e.to_string())?;
        let hub = EventHub::new_at(state.last_pipeline.seq.saturating_add(1).max(1));
        let pipeline = Pipeline::new(
            &config,
            state_path.clone(),
            Arc::clone(&hub),
            state.variant_override.clone(),
        )?;
        Ok(Arc::new(Self {
            config_path,
            state_path,
            socket_path: Mutex::new(None),
            pipeline,
            hub,
            start_ms: now_ms(),
            stopping: AtomicBool::new(false),
            shutdown_lock: Mutex::new(()),
            shutdown_cv: Condvar::new(),
            shutdown_started: AtomicBool::new(false),
            shutdown_done: AtomicBool::new(false),
        }))
    }

    /// Fresh state from disk. The pipeline persists every chain, so disk — not
    /// the startup snapshot — is the source of truth.
    fn load_state(&self) -> AppliedState {
        AppliedState::load(&self.state_path).unwrap_or_else(|e| {
            eprintln!("lugwall: cannot read state: {e}; reporting empty state");
            AppliedState::new()
        })
    }

    /// Reload configuration from disk and apply it to the live engine.
    fn reload(&self) -> Result<Value, RpcError> {
        let config = Config::load(&self.config_path).map_err(|e| RpcError {
            code: Response::ENGINE_FAILED,
            message: e.to_string(),
            data: None,
        })?;
        let old = self.pipeline.config();
        if old.wallpapers_dir() != config.wallpapers_dir() {
            return Err(RpcError {
                code: Response::ENGINE_FAILED,
                message: "changing [wallpaper] dir requires a daemon restart".into(),
                data: None,
            });
        }
        let _ = self.pipeline.reload_config(&config).map_err(|e| RpcError {
            code: Response::ENGINE_FAILED,
            message: format!("reload failed: {e}"),
            data: None,
        })?;
        self.pipeline.apply_current();
        self.pipeline.note_backend_change();
        self.hub.publish(
            crate::ipc::events::ENGINE_STATUS_CHANGED,
            json!({"engine": "daemon", "status": "reloaded"}),
        );
        Ok(json!({"ok": true}))
    }

    /// Announce that the daemon finished starting (called after the socket is
    /// bound). A subscriber that connects later misses it; `status` is the
    /// authoritative snapshot.
    fn publish_ready(&self) {
        self.hub.publish(
            crate::ipc::events::ENGINE_STATUS_CHANGED,
            json!({"engine": "daemon", "status": "ready"}),
        );
        self.pipeline.note_backend_change();
    }

    fn begin_stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    /// Stop external work, publish the final state and wake the accept loop.
    /// Idempotent; safe to call from a connection thread or the signal thread.
    fn perform_shutdown(&self) {
        if self.shutdown_started.swap(true, Ordering::SeqCst) {
            return;
        }
        // Stop owned rendering work and players first; only then publish the
        // final shutdown notice and seal the hub so detached request handlers
        // cannot emit events after `stopping`.
        self.pipeline.stop_players();
        self.hub.seal_with_event(
            crate::ipc::events::ENGINE_STATUS_CHANGED,
            json!({"engine": "daemon", "status": "stopping"}),
        );
        // Wake the accept loop: it checks `stopping()` after every accept.
        if let Some(path) = lugwall_wallpaper::locks::lock(&self.socket_path).clone() {
            let _ = std::os::unix::net::UnixStream::connect(path);
        }
        let guard = self.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.shutdown_done.store(true, Ordering::SeqCst);
        self.shutdown_cv.notify_all();
        drop(guard);
    }

    /// Keep the persisted sequence counter above every emitted operation, even
    /// for operations (theme/only_if_missing) that do not run a pipeline chain.
    fn persist_seq(&self, seq: u64) {
        if let Err(e) = AppliedState::update(&self.state_path, |state| {
            state.last_pipeline.seq = state.last_pipeline.seq.max(seq);
        }) {
            eprintln!("lugwall: cannot persist sequence {seq}: {e}");
        }
    }
}

impl Handler for Daemon {
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn on_shutdown(&self) {
        self.perform_shutdown();
    }

    fn wait_for_shutdown(&self) {
        if !self.stopping.load(Ordering::SeqCst) {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut guard = self.shutdown_lock.lock().unwrap_or_else(|e| e.into_inner());
        while !self.shutdown_done.load(Ordering::SeqCst) {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (next, _) = self
                .shutdown_cv
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        match method {
            methods::PING => Ok(json!({"pong": true})),
            methods::STATUS => Ok(self.status()),
            methods::WALLPAPER_SET => self.wallpaper_set(params),
            methods::WALLPAPER_SET_BATCH => self.wallpaper_set_batch(params),
            methods::WALLPAPER_GET => Ok(self.wallpaper_get(params)),
            methods::WALLPAPER_LIST => Ok(self.wallpaper_list()),
            methods::WALLPAPER_TRANSITION => self.transition(params),
            methods::WALLPAPER_PREVIEW => self.preview(params, false),
            methods::WALLPAPER_PREVIEW_CLEAR => self.preview(params, true),
            methods::THEME_GET => Ok(self.theme_get()),
            methods::THEME_SET => self.theme_set(params),
            methods::CACHE_INFO => Ok(self.cache_info()),
            methods::CACHE_CLEAR => self.cache_clear(params),
            methods::DAEMON_RELOAD => self.reload(),
            methods::DAEMON_QUIT => {
                // The reply is written by the connection thread first; the
                // shutdown side effects run afterwards (see `Handler::on_shutdown`).
                self.begin_stop();
                Ok(json!({"ok": true}))
            }
            _ => Err(RpcError {
                code: Response::METHOD_NOT_FOUND,
                message: format!("unknown method {method}"),
                data: None,
            }),
        }
    }
}

// ---------------------------------------------------------------------------
// Method implementations
// ---------------------------------------------------------------------------

impl Daemon {
    fn status(&self) -> Value {
        let state = self.load_state();
        // Native FFmpeg decoding is compiled into the wallpaper engine.
        let player = self.pipeline.player_name();
        let degraded = self.pipeline.wallpaper_degraded();
        let stage = |outcome: &crate::state::StageOutcome| -> &'static str {
            // An empty detail means "no chain ran yet": the engine itself is
            // available. `wallpaper_only` records the color stages as skipped,
            // and a finished-with-error stage is reported as failed.
            if outcome.detail.starts_with("skipped") {
                "skipped"
            } else if !outcome.ok && !outcome.detail.is_empty() {
                "failed"
            } else {
                "ready"
            }
        };
        let wallpaper = if degraded {
            "degraded (no compositor)"
        } else {
            stage(&state.last_pipeline.wallpaper)
        };
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "state": if self.stopping.load(Ordering::SeqCst) { "stopping" } else { "running" },
            "uptime_s": now_ms().saturating_sub(self.start_ms) / 1000,
            "degraded": degraded,
            // Native GIF/video decoding is built into the daemon; clients can
            // hide animated entries when a stripped test player reports none.
            "animated_supported": player.is_some(),
            "player": player,
            "engines": {
                "wallpaper": wallpaper,
                "wallpaper_backend": self.pipeline.wallpaper_backend_name(),
                "color": stage(&state.last_pipeline.palette),
                "theme": stage(&state.last_pipeline.theme),
            },
            "graphics": graphics_json(&self.pipeline.graphics_info()),
            "runtime": self.pipeline.runtime_diagnostics(),
            "last_pipeline": {
                "seq": state.last_pipeline.seq,
                "wallpaper": {"ok": state.last_pipeline.wallpaper.ok,
                              "detail": state.last_pipeline.wallpaper.detail},
                "palette": {"ok": state.last_pipeline.palette.ok,
                            "detail": state.last_pipeline.palette.detail,
                            "elapsed_ms": state.last_pipeline.palette.elapsed_ms},
                "theme": {"ok": state.last_pipeline.theme.ok,
                          "detail": state.last_pipeline.theme.detail,
                          "elapsed_ms": state.last_pipeline.theme.elapsed_ms},
            },
        })
    }

    fn wallpaper_set(&self, params: &Value) -> Result<Value, RpcError> {
        let path = crate::ipc::req_str(params, "path")?;
        let expanded = paths::expand_home(&path).to_string_lossy().into_owned();
        if !Path::new(&expanded).is_file() {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: format!("no such file: {expanded}"),
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        let monitor = crate::ipc::opt_str(params, "monitor")
            .or_else(|| self.pipeline.first_monitor())
            .ok_or_else(|| RpcError {
                code: Response::INVALID_PARAMS,
                message: "no monitor known; pass \"monitor\" explicitly".into(),
                data: Some(json!({"stage": "wallpaper"})),
            })?;
        let workspace = crate::ipc::opt_str(params, "workspace").unwrap_or_else(|| "1".into());
        // `wallpaper_only`: assign and paint, but leave the palette and templates
        // alone (seeding touches every workspace; ten chains on startup is both
        // slow and pointless).
        let wallpaper_only = params
            .get("wallpaper_only")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // Seeding calls pass this so a workspace that already has an assignment
        // (for example a video) is never overwritten with the default wallpaper.
        if params
            .get("only_if_missing")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            && self.pipeline.wallpaper_for(&monitor, &workspace).is_some()
        {
            let mut op = self.hub.begin_operation();
            let seq = op.seq();
            let existing = self.pipeline.wallpaper_for(&monitor, &workspace);
            op.emit(
                crate::ipc::events::WALLPAPER_CHANGED,
                json!({"monitor": monitor, "workspace": workspace,
                       "path": existing, "skipped": "assigned"}),
            );
            op.finish();
            self.persist_seq(seq);
            return Ok(json!({
                "applied": [],
                "skipped": [{"monitor": monitor, "workspace": workspace, "reason": "already assigned"}],
                "palette": false,
                "theme": false,
                "wallpaper_only": wallpaper_only,
                "degraded": self.pipeline.wallpaper_degraded(),
                "seq": seq,
            }));
        }
        match self
            .pipeline
            .set_wallpaper_with(&monitor, &workspace, &expanded, wallpaper_only)
        {
            Ok((report, mut op)) => {
                let seq = op.seq();
                // A failed wallpaper stage is not a success: nothing was
                // painted and nothing was assigned (the engine validates and
                // presents before persisting). Report it as an engine failure
                // instead of a reply that only lacks `palette`/`theme`.
                if report.failed_stage == "wallpaper" {
                    op.emit(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": "wallpaper", "detail": report.failed_detail}),
                    );
                    op.finish();
                    return Err(RpcError {
                        code: Response::ENGINE_FAILED,
                        message: report.failed_detail,
                        data: Some(json!({"stage": "wallpaper", "seq": seq})),
                    });
                }
                op.emit(
                    crate::ipc::events::WALLPAPER_CHANGED,
                    json!({"monitor": report.monitor, "workspace": report.workspace,
                           "path": report.path}),
                );
                if report.failed_stage == "color" {
                    // Wallpaper succeeded but palette extraction failed: report
                    // the failed stage instead of silently dropping it.
                    op.emit(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": "color", "detail": report.failed_detail}),
                    );
                } else if !report.palette_ran {
                    // Nothing was generated, so nothing may be announced (a bogus
                    // `palette.changed` made bars re-read a palette that had not
                    // been written).
                } else if !report.palette_ok {
                    op.emit(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": report.failed_stage, "detail": report.failed_detail}),
                    );
                } else {
                    op.emit(
                        crate::ipc::events::PALETTE_CHANGED,
                        json!({"mode": report.palette_mode, "from_cache": report.palette_cached}),
                    );
                    op.emit(
                        crate::ipc::events::THEME_CHANGED,
                        json!({"variant": report.variant, "partial": !report.theme_ok}),
                    );
                    if !report.theme_ok {
                        op.emit(
                            crate::ipc::events::PIPELINE_FAILED,
                            json!({"stage": "theme", "detail": report.failed_detail}),
                        );
                    }
                }
                op.finish();
                Ok(json!({
                    "applied": [{"monitor": report.monitor, "workspace": report.workspace}],
                    "palette": report.palette_ok,
                    "theme": report.theme_ok,
                    // What the caller asked for, not "the palette did not run"
                    // (a failed chain also has not run one).
                    "wallpaper_only": wallpaper_only,
                    "degraded": report.degraded,
                    "seq": seq,
                }))
            }
            Err(e) => {
                // No worker operation ran (queue failure or superseded); use a
                // fresh sequence for consistent error metadata without events.
                let op = self.hub.begin_operation();
                let seq = op.seq();
                op.finish();
                Err(RpcError {
                    code: Response::ENGINE_FAILED,
                    message: e,
                    data: Some(json!({"stage": "wallpaper", "seq": seq})),
                })
            }
        }
    }

    fn wallpaper_set_batch(&self, params: &Value) -> Result<Value, RpcError> {
        let monitor = crate::ipc::opt_str(params, "monitor").ok_or_else(|| RpcError {
            code: Response::INVALID_PARAMS,
            message: "missing required param 'monitor'".into(),
            data: Some(json!({"stage": "wallpaper"})),
        })?;
        if monitor.is_empty()
            || monitor == "."
            || monitor == ".."
            || monitor.contains(['/', '\\', '\0'])
        {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: format!("invalid monitor '{monitor}'"),
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        let raw = params
            .get("assignments")
            .and_then(Value::as_array)
            .ok_or_else(|| RpcError {
                code: Response::INVALID_PARAMS,
                message: "missing required param 'assignments' (array)".into(),
                data: Some(json!({"stage": "wallpaper"})),
            })?;
        if raw.is_empty() {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: "assignments must not be empty".into(),
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        if raw.len() > 64 {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: "too many assignments (limit 64)".into(),
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut assignments = Vec::with_capacity(raw.len());
        for entry in raw {
            let workspace = entry
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| RpcError {
                    code: Response::INVALID_PARAMS,
                    message: "each assignment needs a string 'workspace'".into(),
                    data: Some(json!({"stage": "wallpaper"})),
                })?;
            if workspace.trim().is_empty()
                || workspace.len() > 64
                || workspace.chars().any(|c| c.is_control())
            {
                return Err(RpcError {
                    code: Response::INVALID_PARAMS,
                    message: format!("invalid workspace '{workspace}'"),
                    data: Some(json!({"stage": "wallpaper"})),
                });
            }
            if !seen.insert(workspace.clone()) {
                return Err(RpcError {
                    code: Response::INVALID_PARAMS,
                    message: format!("duplicate workspace '{workspace}'"),
                    data: Some(json!({"stage": "wallpaper"})),
                });
            }
            let path = entry
                .get("path")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| RpcError {
                    code: Response::INVALID_PARAMS,
                    message: "each assignment needs a string 'path'".into(),
                    data: Some(json!({"stage": "wallpaper"})),
                })?;
            let expanded = paths::expand_home(&path).to_string_lossy().into_owned();
            if !Path::new(&expanded).is_file() {
                return Err(RpcError {
                    code: Response::INVALID_PARAMS,
                    message: format!("no such file for workspace {workspace}: {expanded}"),
                    data: Some(json!({"stage": "wallpaper", "workspace": workspace})),
                });
            }
            assignments.push((workspace, expanded));
        }
        let wallpaper_only = params
            .get("wallpaper_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let only_if_missing = params
            .get("only_if_missing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match self.pipeline.set_wallpapers_batch(
            &monitor,
            assignments,
            wallpaper_only,
            only_if_missing,
        ) {
            Ok((report, mut op)) => {
                let seq = op.seq();
                if report.failed_stage == "wallpaper" {
                    let detail = report.failed_detail.clone();
                    op.emit(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": "wallpaper", "detail": detail}),
                    );
                    op.finish();
                    self.persist_seq(seq);
                    return Err(RpcError {
                        code: Response::ENGINE_FAILED,
                        message: detail,
                        data: Some(json!({"stage": "wallpaper", "seq": seq})),
                    });
                }
                for (workspace, path) in &report.applied {
                    op.emit(
                        crate::ipc::events::WALLPAPER_CHANGED,
                        json!({"monitor": report.monitor, "workspace": workspace, "path": path}),
                    );
                }
                for (workspace, reason) in &report.skipped {
                    let existing = self.pipeline.wallpaper_for(&report.monitor, workspace);
                    op.emit(
                        crate::ipc::events::WALLPAPER_CHANGED,
                        json!({"monitor": report.monitor, "workspace": workspace,
                               "path": existing, "skipped": reason}),
                    );
                }
                if report.failed_stage == "color" {
                    op.emit(
                        crate::ipc::events::PIPELINE_FAILED,
                        json!({"stage": "color", "detail": report.failed_detail}),
                    );
                } else if report.palette_ran {
                    if !report.palette_ok {
                        op.emit(
                            crate::ipc::events::PIPELINE_FAILED,
                            json!({"stage": report.failed_stage, "detail": report.failed_detail}),
                        );
                    } else {
                        op.emit(
                            crate::ipc::events::PALETTE_CHANGED,
                            json!({"mode": report.palette_mode,
                                   "from_cache": report.palette_cached}),
                        );
                        op.emit(
                            crate::ipc::events::THEME_CHANGED,
                            json!({"variant": report.variant,
                                   "partial": !report.theme_ok}),
                        );
                        if !report.theme_ok {
                            op.emit(
                                crate::ipc::events::PIPELINE_FAILED,
                                json!({"stage": "theme", "detail": report.failed_detail}),
                            );
                        }
                    }
                }
                op.finish();
                Ok(json!({
                    "monitor": report.monitor,
                    "applied": report.applied.iter().map(|(workspace, path)|
                        json!({"monitor": report.monitor, "workspace": workspace, "path": path})).collect::<Vec<_>>(),
                    "skipped": report.skipped.iter().map(|(workspace, reason)|
                        json!({"monitor": report.monitor, "workspace": workspace, "reason": reason})).collect::<Vec<_>>(),
                    "rendered": report.rendered_workspace.iter().map(|workspace|
                        json!({"monitor": report.monitor, "workspace": workspace})).collect::<Vec<_>>(),
                    "palette": report.palette_ok,
                    "theme": report.theme_ok,
                    "wallpaper_only": report.wallpaper_only,
                    "degraded": report.degraded,
                    "seq": seq,
                }))
            }
            Err((e, maybe_op)) => {
                let mut op = maybe_op.unwrap_or_else(|| self.hub.begin_operation());
                let seq = op.seq();
                op.emit(
                    crate::ipc::events::PIPELINE_FAILED,
                    json!({"stage": "wallpaper", "detail": e}),
                );
                op.finish();
                self.persist_seq(seq);
                Err(RpcError {
                    code: Response::ENGINE_FAILED,
                    message: e,
                    data: Some(json!({"stage": "wallpaper", "seq": seq})),
                })
            }
        }
    }

    fn wallpaper_get(&self, params: &Value) -> Value {
        // The engine's assignments are the only source of truth (the state file
        // records outcomes, not mappings).
        match crate::ipc::opt_str(params, "monitor") {
            Some(mon) => {
                let ws = self.pipeline.workspaces_for(&mon);
                match crate::ipc::opt_str(params, "workspace") {
                    Some(w) => json!({"entries": [{"monitor": mon, "workspace": w,
                        "path": ws.get(&w)}]}),
                    None => json!({"entries": ws.iter().map(|(w, p)|
                        json!({"monitor": mon, "workspace": w, "path": p})).collect::<Vec<_>>()}),
                }
            }
            None => json!({"entries": self.pipeline
                .monitors()
                .into_iter()
                .flat_map(|m| self.pipeline.workspaces_for(&m).into_iter().map(move |(w, p)|
                    json!({"monitor": m, "workspace": w, "path": p})))
                .collect::<Vec<_>>()}),
        }
    }

    fn wallpaper_list(&self) -> Value {
        json!({"monitors": self.pipeline
            .monitors()
            .into_iter()
            .map(|m| json!({"name": m.clone(), "workspaces": self.pipeline.workspaces_for(&m)}))
            .collect::<Vec<_>>(),
            "known_monitors": self.pipeline.known_monitors()})
    }

    fn transition(&self, params: &Value) -> Result<Value, RpcError> {
        let name = crate::ipc::opt_str(params, "name");
        let easing = crate::ipc::opt_str(params, "easing");
        if let Err(message) = self
            .pipeline
            .set_animation(name.as_deref(), easing.as_deref())
        {
            // An unknown transition/easing is a bad request, not a successful
            // reply carrying an `error` field.
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message,
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        Ok(json!({
            "transition": self.pipeline.transition(),
            "easing": self.pipeline.easing(),
        }))
    }

    fn preview(&self, params: &Value, clear: bool) -> Result<Value, RpcError> {
        let monitor = crate::ipc::opt_str(params, "monitor")
            .or_else(|| self.pipeline.first_monitor())
            .ok_or_else(|| RpcError {
                code: Response::INVALID_PARAMS,
                message: "no monitor known; pass \"monitor\" explicitly".into(),
                data: None,
            })?;
        if clear {
            self.pipeline
                .preview_clear(&monitor)
                .map_err(|e| RpcError {
                    code: Response::ENGINE_FAILED,
                    message: e,
                    data: None,
                })?;
            return Ok(json!({"ok": true}));
        }
        let path = crate::ipc::req_str(params, "path")?;
        self.pipeline
            .preview(&monitor, &paths::expand_home(&path).to_string_lossy())
            .map_err(|e| RpcError {
                code: Response::ENGINE_FAILED,
                message: e,
                data: None,
            })?;
        Ok(json!({"ok": true}))
    }

    fn theme_get(&self) -> Value {
        let state = self.load_state();
        json!({
            "variant": state.variant,
            // The explicit choice, or null while the config owns it.
            "override": self.pipeline.variant_override(),
            "variant_mode": self.pipeline.variant_mode(),
        })
    }

    fn theme_set(&self, params: &Value) -> Result<Value, RpcError> {
        let variant = crate::ipc::req_str(params, "variant")?;
        if !matches!(variant.as_str(), "dark" | "light" | "auto") {
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: "variant must be \"dark\", \"light\" or \"auto\"".into(),
                data: None,
            });
        }
        // `set_variant` regenerates and publishes the palette first and persists
        // the override itself (`auto` clears it), so a failed apply cannot leave
        // the state claiming a variant that was never written.
        let mut op = self.hub.begin_operation();
        let applied = self.pipeline.set_variant(&variant).map_err(|e| RpcError {
            code: Response::ENGINE_FAILED,
            message: e,
            data: Some(json!({"stage": "theme"})),
        })?;
        let report = self.theme_get();
        let seq = op.seq();
        op.emit(
            crate::ipc::events::THEME_CHANGED,
            json!({"variant": report["variant"], "partial": !applied}),
        );
        op.finish();
        self.persist_seq(seq);
        Ok(json!({"variant": variant, "applied": applied,
                  "resolved": report["variant"], "override": report["override"]}))
    }

    fn cache_info(&self) -> Value {
        let (entries, bytes) = self.pipeline.palette_cache_stats();
        let (posters, poster_bytes) = self.pipeline.poster_stats();
        let json_path = paths::palette_json_path();
        let json_bytes = std::fs::metadata(&json_path).map(|m| m.len()).unwrap_or(0);
        let state_bytes = std::fs::metadata(&self.state_path)
            .map(|m| m.len())
            .unwrap_or(0);
        json!({"palette": {"entries": entries, "bytes": bytes},
               "posters": {"entries": posters, "bytes": poster_bytes},
               "palette_json": {"path": json_path, "bytes": json_bytes},
               "state_bytes": state_bytes})
    }

    fn cache_clear(&self, params: &Value) -> Result<Value, RpcError> {
        let scope = crate::ipc::opt_str(params, "scope").unwrap_or_else(|| "all".into());
        let removed = match scope.as_str() {
            "palette" => self.pipeline.clear_palette_cache(),
            "posters" => self.pipeline.clear_posters(),
            "all" => self.pipeline.clear_palette_cache() + self.pipeline.clear_posters(),
            _ => {
                return Err(RpcError {
                    code: Response::INVALID_PARAMS,
                    message: "scope must be palette|posters|all".into(),
                    data: None,
                })
            }
        };
        Ok(json!({"removed": removed}))
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// The daemon has no public command surface: it runs as the hidden
/// `lugwall __daemon` mode of the main executable and is started and managed
/// by `lugwall daemon run|restart|status|stop`. The user service invokes the
/// hidden mode directly, so the flags below are a transport detail of the
/// launcher and the unit, not a second user interface.
fn print_usage() {
    eprintln!(
        "lugwall __daemon [--foreground] [--socket PATH] [--config PATH] [--state PATH]\n\
         \n\
         This is the Lugwall daemon. Start it with `lugwall daemon run`\n\
         (or `lugwall daemon restart`), and inspect it with `lugwall status`.\n\
         \n\
         --foreground  stay attached (default when stdout is not a terminal)\n\
         --socket PATH override the IPC socket path\n\
         --config PATH override the config path\n\
         --state PATH  override the state file path"
    );
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DaemonArgs {
    foreground: bool,
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
    state: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedDaemonArgs {
    Run(DaemonArgs),
    Help,
}

/// Parse the transport options after `lugwall __daemon`.
///
/// Arguments stay as `OsString` until a value is assigned to a `PathBuf`, so
/// filesystem paths keep arbitrary non-UTF-8 bytes on Unix. Only the unknown
/// argument error renders a lossy string for the user.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<ParsedDaemonArgs, OsString> {
    let mut args = args.into_iter();
    let mut parsed = DaemonArgs::default();
    while let Some(arg) = args.next() {
        let flag = arg.as_os_str();
        if flag == OsStr::new("--foreground") {
            parsed.foreground = true;
        } else if flag == OsStr::new("--socket") {
            parsed.socket = args.next().map(PathBuf::from);
        } else if flag == OsStr::new("--config") {
            parsed.config = args.next().map(PathBuf::from);
        } else if flag == OsStr::new("--state") {
            parsed.state = args.next().map(PathBuf::from);
        } else if flag == OsStr::new("-h") || flag == OsStr::new("--help") {
            return Ok(ParsedDaemonArgs::Help);
        } else {
            return Err(arg);
        }
    }
    Ok(ParsedDaemonArgs::Run(parsed))
}

/// Entry point for the hidden `lugwall __daemon ...` mode.
///
/// `args` are the transport options after `__daemon`; the public CLI never
/// routes its daemon lifecycle commands through this function.
pub fn main(args: impl IntoIterator<Item = OsString>) {
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(other) => {
            eprintln!(
                "lugwall: unexpected argument '{}' \
                 (start it with `lugwall daemon run`)",
                other.to_string_lossy()
            );
            std::process::exit(2);
        }
    };
    let DaemonArgs {
        foreground,
        socket,
        config,
        state,
    } = match parsed {
        ParsedDaemonArgs::Run(args) => args,
        ParsedDaemonArgs::Help => {
            print_usage();
            return;
        }
    };

    // Background by default: re-spawn detached with --foreground and block
    // until the child reports that it actually started (socket bound, engines
    // open). Otherwise `lugwall daemon run && lugwall status` raced, and every
    // startup failure was written to /dev/null while the wrapper exited 0.
    if !foreground {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("lugwall: cannot locate own binary: {e}");
                std::process::exit(1);
            }
        };
        let (reader, writer) = match std::io::pipe() {
            Ok(pipe) => pipe,
            Err(e) => {
                eprintln!("lugwall: cannot create the readiness pipe: {e}");
                std::process::exit(1);
            }
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("__daemon").arg("--foreground");
        if let Some(s) = &socket {
            cmd.arg("--socket").arg(s);
        }
        if let Some(c) = &config {
            cmd.arg("--config").arg(c);
        }
        if let Some(s) = &state {
            cmd.arg("--state").arg(s);
        }
        cmd.stdin(std::process::Stdio::null())
            // stdout is the one-line readiness channel (see `Ready`).
            .stdout(std::process::Stdio::from(writer))
            .stderr(std::process::Stdio::null())
            .env("LUGWALL_READY", "1");
        match cmd.spawn() {
            Ok(child) => std::process::exit(wait_for_ready(child, reader)),
            Err(e) => {
                eprintln!("lugwall: cannot detach: {e}");
                std::process::exit(1);
            }
        }
    }

    let mut ready = Ready::detect();
    if let Err(e) = serve(socket, config, state, &mut ready) {
        eprintln!("lugwall: {e}");
        ready.fail(&e);
        std::process::exit(1);
    }
}

/// How long the background parent waits for the child's readiness line.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Upper bound on the first palette/paint pass before readiness is published.
/// A cold video poster decode or a slow hook must not turn `lugwall daemon run`
/// into an indefinite block; 10 s is above a normal still-image startup and
/// below the parent's 15 s readiness timeout.
const STARTUP_PAINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One-shot readiness channel for the background path.
///
/// The parent spawns the child with stdout on a pipe and `LUGWALL_READY=1`;
/// the child writes exactly one line (`ready` or `error <message>`) once it has
/// bound the socket. This makes startup failures visible to the caller's exit
/// code and stderr without `fork` or fd surgery.
struct Ready {
    out: Option<std::io::Stdout>,
    sent: bool,
}

impl Ready {
    fn detect() -> Self {
        Self {
            out: std::env::var_os("LUGWALL_READY").map(|_| std::io::stdout()),
            sent: false,
        }
    }

    fn ready(&mut self) {
        if let Some(out) = self.out.as_mut().filter(|_| !self.sent) {
            let _ = writeln!(out, "ready");
            let _ = out.flush();
            self.sent = true;
        }
    }

    fn fail(&mut self, message: &str) {
        if let Some(out) = self.out.as_mut().filter(|_| !self.sent) {
            let _ = writeln!(out, "error {message}");
            let _ = out.flush();
            self.sent = true;
        }
    }
}

/// Wait for the child's readiness line and translate it into an exit code.
/// A dead child (EOF before a line) contributes its own exit code.
fn wait_for_ready(mut child: std::process::Child, reader: std::io::PipeReader) -> i32 {
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::spawn({
        use std::io::BufRead;
        let mut lines = std::io::BufReader::new(reader).lines();
        move || loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if tx.send(Some(line)).is_err() {
                        break;
                    }
                }
                Some(Err(_)) | None => {
                    let _ = tx.send(None);
                    break;
                }
            }
        }
    });
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            eprintln!(
                "lugwall: no readiness signal within {}s; stopping the daemon",
                READY_TIMEOUT.as_secs()
            );
            let _ = child.kill();
            let _ = child.wait();
            return 1;
        }
        match rx.recv_timeout(left) {
            Ok(Some(line)) => {
                let line = line.trim();
                if line == "ready" {
                    return 0;
                }
                if let Some(message) = line.strip_prefix("error ") {
                    eprintln!("lugwall: {message}");
                    let _ = child.wait();
                    return 1;
                }
                // A descendant helper can write to the inherited stdout; the
                // protocol is prefix-matched and noise is ignored.
            }
            Ok(None) => {
                let status = child.wait();
                eprintln!("lugwall: daemon exited before reporting readiness");
                return status.ok().and_then(|s| s.code()).unwrap_or(1).max(1);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.wait();
                return status.ok().and_then(|s| s.code()).unwrap_or(1).max(1);
            }
        }
    }
}

fn serve(
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
    state: Option<PathBuf>,
    ready: &mut Ready,
) -> Result<(), String> {
    let socket_path = socket.unwrap_or_else(crate::ipc::socket_path);
    // Acquire the exclusive startup lock before opening engines/caches or
    // starting threads: a losing second instance must fail before touching the
    // running daemon's state, and a restart cannot race the old process's
    // shutdown cleanup.
    let startup_lock = crate::ipc::acquire_startup_lock(&socket_path)
        .map_err(|e| format!("{e} (is another daemon running?)"))?;
    // Fail fast if an older daemon (or a live listener) already owns the
    // socket. The lock above is authoritative for new daemons.
    if crate::ipc::is_live(&socket_path) {
        return Err(format!(
            "another daemon owns {} (is another daemon running?)",
            socket_path.display()
        ));
    }
    let config_path = config.unwrap_or_else(Config::default_path);
    let state_path = state.unwrap_or_else(paths::state_path);
    let config = Config::load(&config_path).map_err(|e| e.to_string())?;
    // First run: populating the user template directory is safe (copies only
    // missing files) and keeps the system examples discoverable. This runs
    // before the first render, so a fresh install does not spend its first
    // startup reporting unresolved templates.
    if let Some(seeded) = app::seed_user_templates(&config) {
        eprintln!(
            "lugwall: seeded {} default templates into {} ({} already present)",
            seeded.copied.len(),
            config.templates_dir().display(),
            seeded.skipped.len()
        );
        for error in &seeded.errors {
            eprintln!("lugwall: cannot seed a template: {error}");
        }
    }
    let daemon = Daemon::from_config(config, config_path, state_path)?;
    *lugwall_wallpaper::locks::lock(&daemon.socket_path) = Some(socket_path.clone());

    // Signals: reload on HUP, orderly shutdown on TERM/INT. Calling
    // `process::exit` from this thread would skip player teardown and the
    // `daemon.quit` reply.
    {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        use signal_hook::iterator::Signals;
        let d = Arc::clone(&daemon);
        let mut signals =
            Signals::new([SIGTERM, SIGINT, SIGHUP]).map_err(|e| format!("signals: {e}"))?;
        std::thread::spawn(move || {
            for sig in signals.forever() {
                if sig == SIGHUP {
                    // A broken config edit must be visible, not silently ignored.
                    if let Err(e) = d.reload() {
                        eprintln!("lugwall: reload failed: {}", e.message);
                    }
                } else {
                    d.begin_stop();
                    d.perform_shutdown();
                }
            }
        });
    }

    // Follow workspace switches (best effort; the daemon works without it).
    {
        let daemon = Arc::clone(&daemon);
        lugwall_wallpaper::watch::watch(move |switch| daemon.pipeline.request_switch(switch));
    }

    let server =
        crate::ipc::Server::bind_with_lock(&socket_path, startup_lock).map_err(|e| match e {
            crate::ipc::IpcError::Protocol(msg) => format!("{msg} (is another daemon running?)"),
            other => other.to_string(),
        })?;
    // Restrict socket permissions to the owner.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    // Paint the active mapping before reporting ready: the shell starts when
    // `lugwall daemon run` returns, and a client-triggered fallback paint
    // before ours would animate twice. The wait is bounded so a cold decode or
    // a slow hook cannot block startup forever.
    match daemon
        .pipeline
        .startup_chain()
        .recv_timeout(STARTUP_PAINT_TIMEOUT)
    {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => eprintln!(
            "lugwall: startup paint did not finish within {}s; reporting ready",
            STARTUP_PAINT_TIMEOUT.as_secs()
        ),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            eprintln!("lugwall: the startup paint worker stopped before reporting ready")
        }
    }

    // Startup succeeded: tell the parent (background path) and subscribers.
    daemon.publish_ready();
    ready.ready();

    let hub = Arc::clone(&daemon.hub);
    let result = server.run(daemon, hub).map_err(|e| format!("ipc: {e}"));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_foreground_and_path_flags() {
        let parsed = parse_args(os_args(&[
            "--foreground",
            "--socket",
            "/tmp/lugwall.sock",
            "--config",
            "/tmp/config.toml",
            "--state",
            "/tmp/state.json",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            ParsedDaemonArgs::Run(DaemonArgs {
                foreground: true,
                socket: Some(PathBuf::from("/tmp/lugwall.sock")),
                config: Some(PathBuf::from("/tmp/config.toml")),
                state: Some(PathBuf::from("/tmp/state.json")),
            })
        );
    }

    #[test]
    fn defaults_and_help_are_preserved() {
        assert_eq!(
            parse_args(Vec::new()).unwrap(),
            ParsedDaemonArgs::Run(DaemonArgs::default())
        );
        assert_eq!(
            parse_args(os_args(&["--foreground"])).unwrap(),
            ParsedDaemonArgs::Run(DaemonArgs {
                foreground: true,
                socket: None,
                config: None,
                state: None,
            })
        );
        assert_eq!(
            parse_args(os_args(&["--help"])).unwrap(),
            ParsedDaemonArgs::Help
        );
        assert_eq!(
            parse_args(os_args(&["-h"])).unwrap(),
            ParsedDaemonArgs::Help
        );
        // Help stops parsing when it appears after other options.
        assert_eq!(
            parse_args(os_args(&["--socket", "/tmp/s", "--help"])).unwrap(),
            ParsedDaemonArgs::Help
        );
    }

    #[test]
    fn rejects_unknown_arguments() {
        assert_eq!(parse_args(os_args(&["run"])), Err(OsString::from("run")));
        assert_eq!(
            parse_args(os_args(&["--foreground", "--bogus"])),
            Err(OsString::from("--bogus"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_paths_unchanged() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let non_utf8 = |prefix: &str| {
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.extend_from_slice(&[0x80, 0xff, 0xfe, b'x']);
            OsString::from_vec(bytes)
        };
        let socket = non_utf8("/tmp/wf-socket-");
        let config = non_utf8("/tmp/wf-config-");
        let state = non_utf8("/tmp/wf-state-");

        // Flags after values must still parse; the non-UTF-8 value is consumed
        // verbatim as the option's value.
        let parsed = parse_args(vec![
            OsString::from("--socket"),
            socket.clone(),
            OsString::from("--foreground"),
            OsString::from("--config"),
            config.clone(),
            OsString::from("--state"),
            state.clone(),
        ])
        .unwrap();
        let ParsedDaemonArgs::Run(DaemonArgs {
            foreground,
            socket: parsed_socket,
            config: parsed_config,
            state: parsed_state,
        }) = parsed
        else {
            panic!("expected a run invocation");
        };
        assert!(foreground);
        let parsed_socket = parsed_socket.expect("socket path");
        let parsed_config = parsed_config.expect("config path");
        let parsed_state = parsed_state.expect("state path");
        assert_eq!(parsed_socket.as_os_str().as_bytes(), socket.as_bytes());
        assert_eq!(parsed_config.as_os_str().as_bytes(), config.as_bytes());
        assert_eq!(parsed_state.as_os_str().as_bytes(), state.as_bytes());

        // Unknown non-UTF-8 arguments are rejected without lossy rewriting.
        let bad_flag = OsString::from_vec(vec![b'-', b'-', 0xff]);
        assert_eq!(parse_args(vec![bad_flag.clone()]), Err(bad_flag));
    }
}

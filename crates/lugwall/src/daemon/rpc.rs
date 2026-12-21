use super::*;

use lugwall_core::{EasingKind, TransitionKind};

impl Daemon {
    fn animation_json(&self) -> Value {
        let (transition, easing, duration_ms) = self.pipeline.animation();
        json!({
            "transition": transition,
            "easing": easing,
            "duration_ms": duration_ms,
            "supported_transitions": lugwall_wallpaper::transition::Effect::NAMES.split('|').collect::<Vec<_>>(),
            "supported_easings": lugwall_wallpaper::transition::Easing::NAMES.split('|').collect::<Vec<_>>(),
            "defaults": {
                "transition": "slide",
                "easing": "ease-in-out",
                "duration_ms": 600,
            },
        })
    }

    pub(super) fn status(&self) -> Value {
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
            "animation": self.animation_json(),
            "engines": {
                "wallpaper": wallpaper,
                "wallpaper_backend": self.pipeline.wallpaper_backend_name(),
                "color": stage(&state.last_pipeline.palette),
                "theme": stage(&state.last_pipeline.theme),
            },
            "graphics": graphics_json(&self.pipeline.graphics_info()),
            "theme_syncing": self.pipeline.theme_syncing(),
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

    pub(super) fn wallpaper_set(&self, params: &Value) -> Result<Value, RpcError> {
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

    pub(super) fn wallpaper_set_batch(&self, params: &Value) -> Result<Value, RpcError> {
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

    pub(super) fn wallpaper_get(&self, params: &Value) -> Value {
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

    pub(super) fn wallpaper_list(&self) -> Value {
        json!({"monitors": self.pipeline
            .monitors()
            .into_iter()
            .map(|m| json!({"name": m.clone(), "workspaces": self.pipeline.workspaces_for(&m)}))
            .collect::<Vec<_>>(),
            "known_monitors": self.pipeline.known_monitors()})
    }

    fn optional_string_param(params: &Value, key: &str) -> Result<Option<String>, RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(RpcError {
                code: Response::INVALID_PARAMS,
                message: format!("{key} must be a string"),
                data: Some(json!({"stage": "wallpaper"})),
            }),
        }
    }

    pub(super) fn transition(&self, params: &Value) -> Result<Value, RpcError> {
        let name = Self::optional_string_param(params, "name")?;
        let easing = Self::optional_string_param(params, "easing")?;
        let duration_ms = match params.get("duration_ms").or_else(|| params.get("duration")) {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(ms) if (50..=2000).contains(&ms) => Some(ms),
                _ => {
                    return Err(RpcError {
                        code: Response::INVALID_PARAMS,
                        message: "duration_ms must be an integer between 50 and 2000".into(),
                        data: Some(json!({"stage": "wallpaper"})),
                    })
                }
            },
        };
        let _guard = self
            .animation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if name.is_none() && easing.is_none() && duration_ms.is_none() {
            return Ok(self.animation_json());
        }
        let previous = self.pipeline.animation();
        if let Err(message) =
            self.pipeline
                .set_animation(name.as_deref(), easing.as_deref(), duration_ms)
        {
            // An unknown transition/easing or invalid duration is a bad
            // request, not a successful reply carrying an `error` field.
            return Err(RpcError {
                code: Response::INVALID_PARAMS,
                message,
                data: Some(json!({"stage": "wallpaper"})),
            });
        }
        let effective = self.pipeline.animation();
        if effective != previous {
            let transition = TransitionKind::parse(&effective.0).ok_or_else(|| RpcError {
                code: Response::ENGINE_FAILED,
                message: format!("internal transition state '{}' is invalid", effective.0),
                data: None,
            })?;
            let easing = EasingKind::parse(&effective.1).ok_or_else(|| RpcError {
                code: Response::ENGINE_FAILED,
                message: format!("internal easing state '{}' is invalid", effective.1),
                data: None,
            })?;
            if let Err(error) = Config::persist_wallpaper_animation(
                &self.config_path,
                transition,
                effective.2,
                easing,
            ) {
                // Keep runtime and config consistent: a failed write must not
                // leave a daemon-only setting behind.
                let _ = self.pipeline.set_animation(
                    Some(&previous.0),
                    Some(&previous.1),
                    Some(previous.2),
                );
                return Err(RpcError {
                    code: Response::ENGINE_FAILED,
                    message: format!("cannot persist animation settings: {error}"),
                    data: Some(json!({"stage": "config"})),
                });
            }
        }
        Ok(self.animation_json())
    }

    pub(super) fn preview(&self, params: &Value, clear: bool) -> Result<Value, RpcError> {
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

    pub(super) fn theme_get(&self) -> Value {
        let state = self.load_state();
        json!({
            "variant": state.variant,
            // The explicit choice, or null while the config owns it.
            "override": self.pipeline.variant_override(),
            "variant_mode": self.pipeline.variant_mode(),
        })
    }

    pub(super) fn theme_set(&self, params: &Value) -> Result<Value, RpcError> {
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

    pub(super) fn cache_info(&self) -> Value {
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

    pub(super) fn cache_clear(&self, params: &Value) -> Result<Value, RpcError> {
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

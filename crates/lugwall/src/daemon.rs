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
mod process;
mod rpc;
#[cfg(test)]
mod tests;

pub use process::main;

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
    /// Serializes runtime animation changes with their config persistence.
    animation_lock: Mutex<()>,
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
            animation_lock: Mutex::new(()),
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

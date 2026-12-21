//! The application workflow: wallpaper → palette → JSON → templates.
//!
//! One worker thread owns the chain. Painting must happen on the thread that
//! created the Wayland surfaces (a paint from another thread never reaches the
//! screen), so every wallpaper job is queued to it. Concurrent `wallpaper.set`
//! calls coalesce: the worker drains the queue, applies the newest request and
//! answers every waiter. A slow palette render therefore never wedges the IPC
//! accept loop.
//!
//! The worker also schedules the two post-switch re-asserts: painting during
//! the compositor's own workspace animation can lose the frame, so the mapping
//! is re-applied with a cut once the animation settled.
mod chains;
mod config;
mod runtime;

use config::{discover_monitors, easing_for, easing_kind_for, effect_for, transition_kind_for};
use runtime::{paint_loop, switch_loop, theme_loop, worker_loop};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lugwall_colors::{Palette, RequestedMode, Source};
use lugwall_core::{Config, EasingKind, TransitionKind};
use lugwall_wallpaper::player::NativePlayer;
use lugwall_wallpaper::transition::{Easing, Effect};
use lugwall_wallpaper::{
    watch::Switch, Engine, EngineDiagnostics, EngineEvent, PaintRequest, RequestKind, RequestState,
    WorkspaceEvent,
};

use crate::app;
use crate::ipc::{EventHub, EventOperation};
use crate::state::{AppliedState, PipelineSummary, StageOutcome};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Outcome of one chain, shared with the IPC layer.
#[derive(Debug, Clone)]
pub struct ChainReport {
    pub monitor: String,
    pub workspace: String,
    pub path: String,
    /// False when the palette/templates were deliberately skipped
    /// (`wallpaper_only`): the caller must not announce a palette change.
    pub palette_ran: bool,
    pub palette_ok: bool,
    pub palette_mode: String,
    pub palette_cached: bool,
    pub theme_ok: bool,
    pub variant: String,
    pub degraded: bool,
    pub failed_stage: String,
    pub failed_detail: String,
}

/// Result of one validated batch assignment for a single monitor.
#[derive(Debug, Clone)]
pub struct BatchReport {
    pub monitor: String,
    pub applied: Vec<(String, String)>,
    pub skipped: Vec<(String, String)>,
    pub rendered_workspace: Option<String>,
    pub wallpaper_only: bool,
    pub degraded: bool,
    pub palette_ran: bool,
    pub palette_ok: bool,
    pub palette_mode: String,
    pub palette_cached: bool,
    pub theme_ok: bool,
    pub variant: String,
    pub failed_stage: String,
    pub failed_detail: String,
}

type BatchResult = Result<(BatchReport, EventOperation), (String, Option<EventOperation>)>;
type BatchReply = mpsc::Sender<BatchResult>;

/// Work for the paint thread.
#[derive(Clone)]
enum Job {
    /// Apply a wallpaper and run the palette/template chain. With
    /// `wallpaper_only`, the color stages are skipped: seeding assigns many
    /// workspaces and must not rewrite themes ten times.
    Set {
        monitor: String,
        workspace: String,
        path: String,
        wallpaper_only: bool,
        reply: mpsc::Sender<Result<(ChainReport, EventOperation), String>>,
    },
    /// Validate and persist several workspaces of one monitor atomically,
    /// painting only the active workspace when it is part of the batch.
    SetBatch {
        monitor: String,
        assignments: Vec<(String, String)>,
        wallpaper_only: bool,
        only_if_missing: bool,
        reply: BatchReply,
    },
    /// Repaint the currently active workspace mapping. `switch` carries what the
    /// compositor event already said; when it names a monitor and workspace the
    /// worker needs no `hyprctl` call at all.
    /// Legacy queued switch path retained for pure drain tests and callers
    /// that submit pre-parsed switches.
    #[allow(dead_code)]
    ApplyCurrent { switch: Switch },
    /// Paint the active mapping unconditionally (daemon startup): a fresh
    /// process owns no layer surface, so the previous instance's wallpaper is
    /// gone even though the assignments already name the target. `done` is
    /// signalled once the startup batch (palette priming and paint) completed.
    StartupPaint { done: mpsc::Sender<()> },
    /// Paint a preview on the paint thread. `path: None` re-presents the saved
    /// assignment (preview clear).
    Preview {
        monitor: String,
        path: Option<String>,
        reply: mpsc::Sender<Result<(), String>>,
    },
    /// Reconcile monitors/active workspaces after hotplug or reload.
    Reconcile,
    /// Shutdown: stop after the job that is running, so no paint can start
    /// after native playback sessions were stopped.
    Stop,
}

const JOB_QUEUE_CAP: usize = 64;
const DRAIN_BATCH_MAX: usize = 64;

pub struct Pipeline {
    inner: Arc<Inner>,
    queue: mpsc::SyncSender<Job>,
}

struct Inner {
    engine: Arc<Engine>,
    hub: Arc<EventHub>,
    /// The live configuration; `daemon.reload` replaces it.
    config: Mutex<Config>,
    state_path: PathBuf,
    poster_dir: PathBuf,
    /// The palette currently published (set by any chain).
    last_palette: Mutex<Option<Palette>>,
    /// Serialises "decide the palette and publish it": the worker, the startup
    /// pass and `theme set` (an RPC thread) all generate, export and render.
    /// Without it two publishes interleave, leaving `palette.json` and
    /// `last_palette` describing different wallpapers and running hooks twice.
    publish_lock: Mutex<()>,
    /// Explicit `theme set light|dark`; `None` follows `[theme] variant_mode`.
    variant_override: Mutex<Option<String>>,
    known_monitors: Mutex<Vec<String>>,
    /// Animation settings last applied to the engine, so a reload only
    /// re-applies them when the file actually changed (a runtime
    /// `wallpaper transition` choice must survive an unrelated reload).
    applied_anim: Mutex<(TransitionKind, u64, EasingKind)>,
    /// Last reported compositor availability, to publish transitions only.
    backend_was_degraded: AtomicBool,
    /// The worker thread, observed on shutdown so it does not paint after the
    /// native playback decoders were stopped.
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Dedicated presentation owner: the only thread that steps the engine,
    /// advances transitions and calls the Wayland/GPU backend.
    paint_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Palette/template synchronization for workspace switches; never blocks
    /// the paint thread.
    theme_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Latest-wins palette/template notifications: no bounded FIFO, no dropped
    /// newest notice, and stale work is skipped before publishing.
    theme_queue: ThemeQueue,
    /// Last resolved palette target (monitor, wallpaper path) successfully
    /// published; duplicate focus/workspace events for it are no-ops.
    last_theme_target: Mutex<Option<(String, String)>>,
    /// Workspace switches are handled off the compositor watcher thread so a
    /// `hyprctl` discovery call on multi-monitor setups cannot block reading
    /// further events.
    switch_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    switch_tx: mpsc::SyncSender<SwitchJob>,
    /// Clone of the worker job queue used by the switch thread to request a
    /// reconciliation when its bounded mailbox overflows.
    job_tx: mpsc::SyncSender<Job>,
    /// Shutdown was requested: the worker must not start another paint.
    stopping: AtomicBool,
    /// Monitor that last received focus (used to attribute bare workspace
    /// events at ingestion without a delayed global query).
    focused_monitor: Mutex<Option<String>>,
    /// Last known active workspace per output, used for diagnostics and
    /// immediate discovery attribution of bare workspace events.
    known_active: Mutex<Vec<(String, i32)>>,
    /// Last submitted workspace event per output, for consecutive duplicate
    /// suppression (e.g. Hyprland emits workspace + workspacev2 for one switch).
    last_event_target: Mutex<HashMap<String, (i32, String)>>,
}

#[derive(Debug, Clone)]
struct ThemeNotice {
    output_id: String,
    workspace: Option<String>,
    path: String,
    palette_path: PathBuf,
}

enum SwitchJob {
    Switch(Switch),
    Stop,
}

#[derive(Default)]
struct ThemeState {
    pending: Option<ThemeNotice>,
    latest: Option<ThemeNotice>,
    stopping: bool,
    processing: bool,
}

/// Coalescing mailbox for palette/template sync. Offering a newer notice
/// replaces any older pending one; the latest target is kept so a worker that
/// already started generating an obsolete wallpaper can detect it before
/// publishing.
struct ThemeQueue {
    state: Mutex<ThemeState>,
    cv: Condvar,
}

impl ThemeQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(ThemeState::default()),
            cv: Condvar::new(),
        }
    }

    fn offer(&self, notice: ThemeNotice) {
        let mut state = lugwall_wallpaper::locks::lock(&self.state);
        if state.stopping {
            return;
        }
        state.latest = Some(notice.clone());
        state.pending = Some(notice);
        self.cv.notify_all();
    }

    fn current(&self) -> Option<ThemeNotice> {
        lugwall_wallpaper::locks::lock(&self.state).latest.clone()
    }

    fn take(&self) -> Option<ThemeNotice> {
        let mut state = lugwall_wallpaper::locks::lock(&self.state);
        loop {
            if state.stopping {
                return None;
            }
            if let Some(notice) = state.pending.take() {
                state.processing = true;
                return Some(notice);
            }
            state = self
                .cv
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn finish(&self) {
        lugwall_wallpaper::locks::lock(&self.state).processing = false;
    }

    fn busy(&self) -> bool {
        let state = lugwall_wallpaper::locks::lock(&self.state);
        state.pending.is_some() || state.processing
    }

    fn stop(&self) {
        let mut state = lugwall_wallpaper::locks::lock(&self.state);
        state.stopping = true;
        state.pending = None;
        self.cv.notify_all();
    }
}

struct ReassertState {
    remaining: u8,
    due: Instant,
}

/// One queued preview: the newest per monitor wins.
struct PreviewJob {
    monitor: String,
    path: Option<String>,
    reply: mpsc::Sender<Result<(), String>>,
}

impl Pipeline {
    pub fn new(
        config: &Config,
        state_path: PathBuf,
        hub: Arc<EventHub>,
        variant_override: Option<String>,
    ) -> Result<Self, String> {
        app::wallpapers_dir(config).map_err(|e| e.to_string())?;
        let poster_dir = lugwall_core::paths::cache_dir().join("posters");
        std::fs::create_dir_all(&poster_dir).map_err(|e| e.to_string())?;

        let runtime = lugwall_wallpaper::backend::select_graphics(config.graphics.backend)?;
        let engine = Arc::new(
            Engine::open_with_graphics(
                &config.wallpapers_dir(),
                poster_dir.clone(),
                Arc::new(NativePlayer::new()),
                runtime.backend,
                runtime.renderer,
                runtime.info,
            )
            .map_err(|e| e.to_string())?,
        );
        engine.refresh_sizes();
        engine.set_effect(effect_for(config.wallpaper.transition));
        engine.set_transition_ms(config.wallpaper.duration_ms);
        engine.set_easing(easing_for(config.wallpaper.easing));
        engine.preload_all(config.wallpaper.preload_threads);

        let known_monitors = discover_monitors(&engine);
        let discovered = lugwall_wallpaper::monitor::discover().unwrap_or_default();
        let focused_monitor = discovered
            .iter()
            .find(|m| m.focused)
            .map(|m| m.name.clone())
            .or_else(|| known_monitors.first().cloned());
        let known_active: Vec<(String, i32)> = if discovered.is_empty() {
            Vec::new()
        } else {
            discovered
                .into_iter()
                .map(|m| (m.name, m.workspace))
                .collect()
        };
        let (switch_tx, switch_rx) = mpsc::sync_channel::<SwitchJob>(64);
        let (tx, rx) = mpsc::sync_channel::<Job>(JOB_QUEUE_CAP);
        let inner = Arc::new(Inner {
            backend_was_degraded: AtomicBool::new(engine.degraded()),
            hub,
            config: Mutex::new(config.clone()),
            engine: Arc::clone(&engine),
            state_path,
            poster_dir,
            last_palette: Mutex::new(None),
            publish_lock: Mutex::new(()),
            variant_override: Mutex::new(variant_override),
            known_monitors: Mutex::new(known_monitors),
            applied_anim: Mutex::new((
                config.wallpaper.transition,
                config.wallpaper.duration_ms,
                config.wallpaper.easing,
            )),
            worker: Mutex::new(None),
            paint_thread: Mutex::new(None),
            theme_thread: Mutex::new(None),
            theme_queue: ThemeQueue::new(),
            last_theme_target: Mutex::new(None),
            switch_thread: Mutex::new(None),
            switch_tx,
            job_tx: tx.clone(),
            stopping: AtomicBool::new(false),
            focused_monitor: Mutex::new(focused_monitor),
            known_active: Mutex::new(known_active),
            last_event_target: Mutex::new(HashMap::new()),
        });

        let worker = Arc::clone(&inner);
        let handle = std::thread::spawn(move || worker_loop(worker, rx));
        *lugwall_wallpaper::locks::lock(&inner.worker) = Some(handle);
        let paint_inner = Arc::clone(&inner);
        let paint_engine = Arc::clone(&engine);
        let paint_handle = std::thread::spawn(move || {
            paint_loop(paint_inner, paint_engine);
        });
        *lugwall_wallpaper::locks::lock(&inner.paint_thread) = Some(paint_handle);
        let theme_inner = Arc::clone(&inner);
        let theme_handle = std::thread::spawn(move || theme_loop(theme_inner));
        *lugwall_wallpaper::locks::lock(&inner.theme_thread) = Some(theme_handle);
        let switch_inner = Arc::clone(&inner);
        let switch_handle = std::thread::spawn(move || switch_loop(switch_inner, switch_rx));
        *lugwall_wallpaper::locks::lock(&inner.switch_thread) = Some(switch_handle);
        Ok(Self { inner, queue: tx })
    }

    /// Enqueue a wallpaper change; newer requests supersede queued ones.
    pub fn set_wallpaper_with(
        &self,
        monitor: &str,
        workspace: &str,
        path: &str,
        wallpaper_only: bool,
    ) -> Result<(ChainReport, EventOperation), String> {
        let (tx, rx) = mpsc::channel();
        self.queue
            .send(Job::Set {
                monitor: monitor.into(),
                workspace: workspace.into(),
                path: path.into(),
                wallpaper_only,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// Validate, persist and apply a batch of workspace assignments for one
    /// monitor. See [`crate::ipc::methods::WALLPAPER_SET_BATCH`].
    pub fn set_wallpapers_batch(
        &self,
        monitor: &str,
        assignments: Vec<(String, String)>,
        wallpaper_only: bool,
        only_if_missing: bool,
    ) -> BatchResult {
        let (tx, rx) = mpsc::channel();
        self.queue
            .send(Job::SetBatch {
                monitor: monitor.into(),
                assignments,
                wallpaper_only,
                only_if_missing,
                reply: tx,
            })
            .map_err(|e| (e.to_string(), None))?;
        rx.recv().map_err(|e| (e.to_string(), None))?
    }

    pub fn wallpaper_degraded(&self) -> bool {
        // The current backend state, not the startup snapshot: after the
        // compositor goes away every paint is a no-op and `status` must say so.
        self.inner.engine.degraded()
    }

    /// Stop the presentation/application threads, then every native playback
    /// decoder (shutdown path). Every transition/request still pending is
    /// failed as an explicit shutdown exception so no lifecycle remains open.
    pub fn stop_players(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        lugwall_core::cancel::request_stop();
        self.inner.engine.request_stop();
        // Kill any configured hook still running so the worker can leave
        // promptly instead of holding shutdown behind a 10 s timeout.
        lugwall_colors::template::hooks::kill_active();
        let worker = lugwall_wallpaper::locks::lock(&self.inner.worker).take();
        let _ = self.queue.try_send(Job::Stop);
        if let Some(handle) = worker {
            let deadline = Instant::now() + Duration::from_millis(6000);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            lugwall_colors::template::hooks::kill_active();
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let paint = lugwall_wallpaper::locks::lock(&self.inner.paint_thread).take();
        if let Some(handle) = paint {
            let deadline = Instant::now() + Duration::from_millis(6000);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        self.inner.theme_queue.stop();
        let theme = lugwall_wallpaper::locks::lock(&self.inner.theme_thread).take();
        if let Some(handle) = theme {
            let deadline = Instant::now() + Duration::from_millis(2000);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        let _ = self.inner.switch_tx.try_send(SwitchJob::Stop);
        let switch = lugwall_wallpaper::locks::lock(&self.inner.switch_thread).take();
        if let Some(handle) = switch {
            let deadline = Instant::now() + Duration::from_millis(2000);
            while !handle.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
        self.inner.engine.abort_for_shutdown("daemon stopping");
        self.inner.engine.stop_all_players();
    }

    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    pub fn note_backend_change(&self) {
        self.inner.note_backend_change();
    }

    /// Assignments recorded by the wallpaper engine.
    pub fn monitors(&self) -> Vec<String> {
        self.inner.engine.monitors()
    }

    pub fn workspaces_for(&self, monitor: &str) -> std::collections::BTreeMap<String, String> {
        self.inner.engine.workspaces_for(monitor)
    }

    /// Assignment currently recorded for `(monitor, workspace)`.
    pub fn wallpaper_for(&self, monitor: &str, workspace: &str) -> Option<String> {
        self.inner.engine.get(monitor, workspace)
    }

    /// Name of the native media backend, when available.
    pub fn player_name(&self) -> Option<&'static str> {
        self.inner.engine.player_name()
    }

    pub fn wallpaper_backend_name(&self) -> &'static str {
        self.inner.engine.backend_name()
    }

    /// Structured per-output/transition diagnostics for `status.runtime`.
    pub fn runtime_diagnostics(&self) -> EngineDiagnostics {
        self.inner.engine.diagnostics()
    }

    /// True while a workspace palette/template synchronization notice is
    /// pending or being published.
    pub fn theme_syncing(&self) -> bool {
        self.inner.theme_queue.busy()
    }

    /// Selected graphics backend diagnostics. `requested` follows the live
    /// configuration (so a reload that changes `graphics.backend` is visible)
    /// while `selected`/`presentation` describe the running renderer until the
    /// daemon restarts.
    pub fn graphics_info(&self) -> lugwall_wallpaper::render::GraphicsInfo {
        let mut info = self.inner.engine.graphics_info();
        info.requested = lugwall_wallpaper::locks::lock(&self.inner.config)
            .graphics
            .backend
            .as_str();
        info
    }

    pub fn known_monitors(&self) -> Vec<String> {
        lugwall_wallpaper::locks::lock(&self.inner.known_monitors).clone()
    }

    pub fn first_monitor(&self) -> Option<String> {
        let mons = self.inner.engine.monitors();
        mons.into_iter().next().or_else(|| {
            lugwall_wallpaper::locks::lock(&self.inner.known_monitors)
                .first()
                .cloned()
        })
    }

    pub fn transition(&self) -> String {
        self.inner.engine.effect().name().into()
    }

    pub fn easing(&self) -> String {
        self.inner.engine.easing().name().into()
    }

    pub fn transition_ms(&self) -> u64 {
        self.inner.engine.transition_ms()
    }

    /// Effective animation settings as one atomic snapshot: transition name,
    /// easing name and duration in milliseconds. This is the single source of
    /// truth for `status`, `wallpaper.transition` replies and Quickshell.
    pub fn animation(&self) -> (String, String, u64) {
        (self.transition(), self.easing(), self.transition_ms())
    }

    fn apply_animation(&self, effect: Effect, easing: Easing, duration_ms: u64) {
        let duration_ms = duration_ms.clamp(50, 2000);
        self.inner.engine.set_effect(effect);
        self.inner.engine.set_transition_ms(duration_ms);
        self.inner.engine.set_easing(easing);
        let kind = transition_kind_for(effect);
        let easing_kind = easing_kind_for(easing);
        {
            let mut config = lugwall_wallpaper::locks::lock(&self.inner.config);
            config.wallpaper.transition = kind;
            config.wallpaper.duration_ms = duration_ms;
            config.wallpaper.easing = easing_kind;
        }
        *lugwall_wallpaper::locks::lock(&self.inner.applied_anim) =
            (kind, duration_ms, easing_kind);
    }

    pub fn set_transition(&self, name: &str) -> Result<(), String> {
        self.set_animation(Some(name), None, None)
    }

    pub fn set_easing(&self, name: &str) -> Result<(), String> {
        self.set_animation(None, Some(name), None)
    }

    pub fn set_transition_ms(&self, duration_ms: u64) -> Result<(), String> {
        self.set_animation(None, None, Some(duration_ms))
    }

    /// Validate and apply the animation choices together, so an invalid value
    /// cannot leave the others half-applied. Active transitions keep the
    /// duration/easing sealed in their own request; only future transitions
    /// use the new effective values.
    pub fn set_animation(
        &self,
        transition: Option<&str>,
        easing: Option<&str>,
        duration_ms: Option<u64>,
    ) -> Result<(), String> {
        let effect = transition
            .map(|name| {
                Effect::from_name(name)
                    .ok_or_else(|| format!("unknown transition '{name}' ({})", Effect::NAMES))
            })
            .transpose()?;
        let easing = easing
            .map(|name| {
                Easing::from_name(name)
                    .ok_or_else(|| format!("unknown easing '{name}' ({})", Easing::NAMES))
            })
            .transpose()?;
        let duration = match duration_ms {
            Some(ms) if (50..=2000).contains(&ms) => Some(ms),
            Some(ms) => {
                return Err(format!(
                    "transition duration must be between 50 and 2000 ms (got {ms})"
                ))
            }
            None => None,
        };
        let effective_effect = effect.unwrap_or_else(|| self.inner.engine.effect());
        let effective_easing = easing.unwrap_or_else(|| self.inner.engine.easing());
        let effective_duration = duration.unwrap_or_else(|| self.inner.engine.transition_ms());
        self.apply_animation(effective_effect, effective_easing, effective_duration);
        Ok(())
    }

    pub fn preview(&self, monitor: &str, path: &str) -> Result<(), String> {
        self.enqueue_preview(monitor, Some(path.to_string()))
    }

    pub fn preview_clear(&self, monitor: &str) -> Result<(), String> {
        self.enqueue_preview(monitor, None)
    }

    fn enqueue_preview(&self, monitor: &str, path: Option<String>) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.queue
            .send(Job::Preview {
                monitor: monitor.to_string(),
                path,
                reply: tx,
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())?
    }

    /// First pass of a new process: regenerate the palette for what is on
    /// screen and paint the active mapping (the previous instance's layer
    /// surfaces died with it). The returned receiver is signalled by the paint
    /// thread after both steps completed; the caller bounds the wait so a cold
    /// decode or a slow hook cannot block readiness forever.
    pub fn startup_chain(&self) -> mpsc::Receiver<()> {
        let (done, finished) = mpsc::channel();
        let _ = self.queue.send(Job::StartupPaint { done });
        finished
    }

    pub fn last_palette(&self) -> Option<Palette> {
        lugwall_wallpaper::locks::lock(&self.inner.last_palette).clone()
    }

    /// The explicit variant override (light/dark), if the user set one.
    pub fn variant_override(&self) -> Option<String> {
        lugwall_wallpaper::locks::lock(&self.inner.variant_override).clone()
    }

    /// The configured variant mode (`auto`/`dark`/`light`).
    pub fn variant_mode(&self) -> String {
        self.inner
            .config_snapshot()
            .theme
            .variant_mode
            .as_str()
            .into()
    }

    /// Reconcile monitor list / active workspaces (hotplug, reload).
    pub fn apply_current(&self) {
        let _ = self.queue.try_send(Job::Reconcile);
    }

    /// Apply a workspace switch reported by the compositor watcher. The event
    /// is captured immediately with a monotonic sequence id, its resolved
    /// output and workspace identity; the engine prepares it asynchronously
    /// and the paint thread never stops advancing active transitions.
    /// Enqueue a workspace switch from the compositor watcher. The watcher
    /// thread only pushes to a bounded mailbox; attribution and submission run
    /// on the dedicated switch thread.
    pub fn request_switch(&self, switch: Switch) {
        if self
            .inner
            .switch_tx
            .try_send(SwitchJob::Switch(switch))
            .is_err()
        {
            debug_log("switch queue full; requesting reconciliation");
            let _ = self.queue.try_send(Job::Reconcile);
        }
    }

    /// Apply a reloaded configuration to the live engines.
    pub fn reconfigure(&self, config: &Config) {
        // A reload changes what a chain produces, so the next switch must use
        // the new template set and variant mode.
        *lugwall_wallpaper::locks::lock(&self.inner.config) = config.clone();
        // Only when the file actually changed: a reload for an unrelated key
        // must not undo a transition picked at runtime through the CLI.
        let wanted = (
            config.wallpaper.transition,
            config.wallpaper.duration_ms,
            config.wallpaper.easing,
        );
        let mut applied = lugwall_wallpaper::locks::lock(&self.inner.applied_anim);
        if *applied != wanted {
            self.inner.engine.set_effect(effect_for(wanted.0));
            self.inner.engine.set_transition_ms(wanted.1);
            self.inner.engine.set_easing(easing_for(wanted.2));
            *applied = wanted;
        }
    }
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

fn debug_log(msg: &str) {
    if std::env::var_os("LUGWALL_DEBUG").is_some() {
        eprintln!("lugwall: {msg}");
    }
}

impl Inner {
    fn process_switch(&self, switch: Switch) {
        let known_count = lugwall_wallpaper::locks::lock(&self.known_monitors).len();
        let wants_reconcile = switch.monitors_changed
            || (switch.workspace_list_changed && known_count > 1)
            || (switch.monitor.is_none()
                && switch.workspace.is_none()
                && !switch.monitors_changed
                && !switch.workspace_list_changed);
        if wants_reconcile {
            let _ = self.job_tx.try_send(Job::Reconcile);
        }
        if switch.workspace_list_changed && switch.workspace.is_none() && !switch.monitors_changed {
            return;
        }
        // Only an explicit focus event changes the palette owner monitor;
        // `moveworkspace` names a monitor without focusing it.
        if switch.focus_change {
            if let Some(monitor) = &switch.monitor {
                let changed = {
                    let mut focused = lugwall_wallpaper::locks::lock(&self.focused_monitor);
                    let changed = focused.as_deref() != Some(monitor.as_str());
                    if changed {
                        *focused = Some(monitor.clone());
                    }
                    changed
                };
                if changed {
                    // Focus moved to an output that may already show its
                    // wallpaper without a new transition: publish its palette.
                    if let Some((workspace, _, path)) = self.engine.latest_committed_target(monitor)
                    {
                        let palette_path = self.engine.palette_input(&path);
                        self.enqueue_theme_notice(ThemeNotice {
                            output_id: monitor.clone(),
                            workspace,
                            path,
                            palette_path,
                        });
                    }
                }
            }
        }
        let Some(workspace_id) = switch.workspace else {
            return;
        };
        // Resolve output association at ingestion. For a bare workspace event,
        // ask the compositor immediately which output currently holds this
        // exact captured workspace id; the event's own workspace id remains
        // authoritative for assignment lookup and transition identity. Never
        // use the discovery's active workspace as a substitute for it.
        let monitor = if let Some(monitor) = switch.monitor.clone() {
            let mut active = lugwall_wallpaper::locks::lock(&self.known_active);
            if let Some(entry) = active.iter_mut().find(|(m, _)| *m == monitor) {
                entry.1 = workspace_id;
            } else {
                active.push((monitor.clone(), workspace_id));
            }
            debug_log(&format!("switch -> {active:?}"));
            Some(monitor)
        } else {
            let known_count = lugwall_wallpaper::locks::lock(&self.known_monitors).len();
            let resolved = if known_count <= 1 {
                // Single output: the only monitor owns every workspace; no
                // discovery fork is needed per event.
                let monitor = lugwall_wallpaper::locks::lock(&self.known_monitors)
                    .first()
                    .cloned()
                    .or_else(|| lugwall_wallpaper::locks::lock(&self.focused_monitor).clone());
                let mut active = lugwall_wallpaper::locks::lock(&self.known_active);
                if let Some(name) = &monitor {
                    if let Some(entry) = active.iter_mut().find(|(m, _)| m == name) {
                        entry.1 = workspace_id;
                    } else {
                        active.push((name.clone(), workspace_id));
                    }
                }
                debug_log(&format!("switch -> {active:?}"));
                monitor
            } else {
                match lugwall_wallpaper::monitor::discover() {
                    Ok(mons) => {
                        let pairs: Vec<(String, i32)> =
                            mons.iter().map(|m| (m.name.clone(), m.workspace)).collect();
                        if let Some(focused) = mons.iter().find(|m| m.focused) {
                            *lugwall_wallpaper::locks::lock(&self.focused_monitor) =
                                Some(focused.name.clone());
                        }
                        self.set_known_monitors(
                            &mons.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
                        );
                        *lugwall_wallpaper::locks::lock(&self.known_active) = pairs.clone();
                        debug_log(&format!("switch -> {pairs:?}"));
                        mons.iter()
                            .find(|m| m.workspace == workspace_id)
                            .map(|m| m.name.clone())
                    }
                    Err(e) => {
                        debug_log(&format!("discovery during switch failed: {e}"));
                        None
                    }
                }
                .or_else(|| lugwall_wallpaper::locks::lock(&self.focused_monitor).clone())
                .or_else(|| {
                    lugwall_wallpaper::locks::lock(&self.known_monitors)
                        .first()
                        .cloned()
                })
            };
            resolved
        };
        let Some(monitor) = monitor else {
            debug_log(&format!(
                "switch ws {workspace_id} dropped: no monitor association"
            ));
            return;
        };
        let workspace = workspace_id.to_string();
        let received_at = Instant::now();
        // Suppress only a consecutive duplicate for the same output/target
        // (Hyprland emits workspace + workspacev2 for one change). Distinct
        // alternating events 4 -> 3 -> 4 are never coalesced.
        let Some(path) = self.engine.get(&monitor, &workspace) else {
            let event = WorkspaceEvent {
                sequence_id: 0,
                output_id: monitor,
                workspace_id,
                workspace,
                received_at,
            };
            let _ = self.engine.submit_workspace_event(
                event,
                self.engine.effect(),
                self.engine.transition_ms(),
                self.engine.easing(),
            );
            return;
        };
        {
            let last = lugwall_wallpaper::locks::lock(&self.last_event_target);
            if last.get(&monitor) == Some(&(workspace_id, path.clone())) {
                return;
            }
        }
        let event = WorkspaceEvent {
            sequence_id: 0,
            output_id: monitor.clone(),
            workspace_id,
            workspace,
            received_at,
        };
        match self.engine.submit_workspace_event(
            event,
            self.engine.effect(),
            self.engine.transition_ms(),
            self.engine.easing(),
        ) {
            Ok(Some(_)) => {
                let mut last = lugwall_wallpaper::locks::lock(&self.last_event_target);
                last.insert(monitor.clone(), (workspace_id, path));
            }
            Ok(None) => {}
            Err(e) => debug_log(&format!("switch ws {workspace_id} rejected: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::runtime::*;
    use super::*;

    fn switch(monitor: Option<&str>, workspace: Option<i32>) -> Switch {
        Switch {
            monitor: monitor.map(str::to_string),
            workspace,
            monitors_changed: false,
            workspace_list_changed: false,
            focus_change: false,
        }
    }

    fn set_job(path: &str) -> Job {
        set_job_target("DP-1", "2", path)
    }

    fn set_job_target(monitor: &str, workspace: &str, path: &str) -> Job {
        let (tx, _rx) = mpsc::channel();
        Job::Set {
            monitor: monitor.into(),
            workspace: workspace.into(),
            path: path.into(),
            wallpaper_only: false,
            reply: tx,
        }
    }

    #[test]
    fn sets_for_different_targets_are_not_coalesced() {
        let plan = drain(vec![
            set_job_target("DP-1", "1", "/a.png"),
            set_job_target("DP-2", "2", "/b.png"),
        ]);
        let sets: Vec<_> = plan
            .ops
            .iter()
            .filter_map(|op| match op {
                PlanOp::Set(plan) => match &plan.job {
                    Job::Set {
                        monitor, workspace, ..
                    } => Some((monitor.clone(), workspace.clone())),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(sets.len(), 2, "different targets must all run");
        assert_eq!(sets[0], ("DP-1".into(), "1".into()));
        assert_eq!(sets[1], ("DP-2".into(), "2".into()));
        assert!(plan.superseded.is_empty());
    }

    #[test]
    fn preview_and_set_keep_arrival_order() {
        let (p_tx, p_rx) = mpsc::channel();
        let plan = drain(vec![
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/preview.png".into()),
                reply: p_tx,
            },
            set_job("/assigned.png"),
        ]);
        assert!(matches!(plan.ops.first(), Some(PlanOp::Preview(_))));
        assert!(matches!(plan.ops.get(1), Some(PlanOp::Set(_))));
        assert!(p_rx.try_recv().is_err(), "winner is answered by the worker");

        let (p_tx, p_rx) = mpsc::channel();
        let plan = drain(vec![
            set_job("/assigned.png"),
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/preview.png".into()),
                reply: p_tx,
            },
        ]);
        assert!(matches!(plan.ops.first(), Some(PlanOp::Set(_))));
        assert!(matches!(plan.ops.get(1), Some(PlanOp::Preview(_))));
        assert!(p_rx.try_recv().is_err());
    }

    #[test]
    fn superseded_preview_is_answered_with_an_error() {
        let (old_tx, old_rx) = mpsc::channel();
        let (new_tx, _new_rx) = mpsc::channel();
        let plan = drain(vec![
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/old.png".into()),
                reply: old_tx,
            },
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/new.png".into()),
                reply: new_tx,
            },
        ]);
        assert_eq!(plan.previews.len(), 1);
        assert!(old_rx.recv().unwrap().is_err());
    }

    #[test]
    fn a_set_disables_a_startup_repaint_in_the_same_batch() {
        let (done, _finished) = mpsc::channel();
        let plan = drain(vec![Job::StartupPaint { done }, set_job("/new.png")]);
        assert!(!plan.force_current);
        assert!(plan.startup_done.len() == 1);
        assert!(plan.ops.iter().any(|op| matches!(op, PlanOp::Set(_))));
    }

    /// A `Set` queued with a workspace repaint must still run and still answer:
    /// the repaint used to win and drop the reply sender.
    #[test]
    fn a_set_survives_a_queued_repaint() {
        let plan = drain(vec![
            set_job("/a.png"),
            Job::ApplyCurrent {
                switch: Switch::default(),
            },
        ]);
        assert!(plan.set_job.is_some(), "the Set must not be dropped");
        assert!(plan.want_current, "the repaint must still happen");
        assert!(plan.superseded.is_empty());
    }

    /// Several queued sets collapse to the newest, and every waiter is answered.
    #[test]
    fn queued_sets_collapse_and_all_waiters_are_answered() {
        let plan = drain(vec![set_job("/a.png"), set_job("/b.png")]);
        assert_eq!(plan.superseded.len(), 1, "the older set is superseded");
        match plan.set_job.unwrap() {
            Job::Set { path, .. } => assert_eq!(path, "/b.png"),
            _ => panic!("expected the newest set"),
        }
    }

    /// A bare `workspace>>N` must not be folded into an older named switch: it
    /// can describe another output, and the worker has to re-discover instead.
    #[test]
    fn a_bare_workspace_event_forces_discovery() {
        let plan = drain(vec![
            Job::ApplyCurrent {
                switch: switch(Some("DP-1"), Some(1)),
            },
            Job::ApplyCurrent {
                switch: switch(None, Some(5)),
            },
        ]);
        assert!(
            plan.needs_discovery(),
            "bare workspace event was coalesced away"
        );
        assert!(!plan.monitors_changed);
    }

    /// A workspace create/destroy is a soft hint: it only forces discovery when
    /// more than one output exists (the worker checks `active.len()`).
    #[test]
    fn a_workspace_list_change_is_a_soft_discovery_hint() {
        let plan = drain(vec![Job::ApplyCurrent {
            switch: Switch {
                monitor: None,
                workspace: None,
                monitors_changed: false,
                workspace_list_changed: true,
                focus_change: false,
            },
        }]);
        assert!(plan.has_workspace_list_change());
        assert!(!plan.needs_discovery());
    }

    /// A monitor hotplug always re-discovers, even without a workspace.
    #[test]
    fn a_monitor_event_forces_discovery() {
        let plan = drain(vec![Job::ApplyCurrent {
            switch: Switch {
                monitor: None,
                workspace: None,
                monitors_changed: true,
                workspace_list_changed: false,
                focus_change: false,
            },
        }]);
        assert!(plan.monitors_changed);
        assert!(plan.needs_discovery());
    }

    /// The single-monitor fast path stays available: a switch that names its
    /// monitor needs no `hyprctl` call.
    #[test]
    fn a_named_switch_does_not_force_discovery() {
        let plan = drain(vec![Job::ApplyCurrent {
            switch: switch(Some("DP-1"), Some(3)),
        }]);
        assert!(!plan.needs_discovery());
        assert_eq!(plan.switches.first().and_then(|s| s.workspace), Some(3));
    }

    /// The startup paint is a repaint that ignores the engine's "already
    /// shown" knowledge, and it carries a default switch so it forces
    /// discovery.
    #[test]
    fn startup_paint_is_forced_and_discovers() {
        let (done, finished) = mpsc::channel();
        let plan = drain(vec![Job::StartupPaint { done }]);
        assert!(plan.want_current);
        assert!(plan.force_current, "the startup pass must not be skipped");
        assert!(plan.needs_discovery(), "it must re-read the active mapping");
        assert_eq!(plan.startup_done.len(), 1);
        assert!(
            finished.try_recv().is_err(),
            "the worker, not the drain, signals completion"
        );
    }

    /// The newest preview per monitor wins and the superseded one is answered.
    #[test]
    fn previews_collapse_per_monitor() {
        let (a, _ra) = mpsc::channel();
        let (b, rb) = mpsc::channel();
        let plan = drain(vec![
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/a.png".into()),
                reply: a,
            },
            Job::Preview {
                monitor: "DP-1".into(),
                path: Some("/b.png".into()),
                reply: b,
            },
        ]);
        assert_eq!(plan.previews.len(), 1);
        assert_eq!(plan.previews[0].path.as_deref(), Some("/b.png"));
        assert!(
            rb.try_recv().is_err(),
            "the winner is answered by the worker"
        );
    }
}

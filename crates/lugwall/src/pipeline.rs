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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lugwall_colors::{Palette, RequestedMode, Source};
use lugwall_core::{Config, EasingKind, TransitionKind};
use lugwall_wallpaper::player::MpvpaperPlayer;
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
    /// after the players were stopped (which would orphan a player).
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
    /// players were stopped (which would orphan one).
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Dedicated presentation owner: the only thread that steps the engine,
    /// advances transitions and calls the Wayland/GPU backend.
    paint_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Palette/template synchronization for workspace switches; never blocks
    /// the paint thread.
    theme_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    theme_tx: mpsc::SyncSender<ThemeCommand>,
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

enum ThemeCommand {
    Sync(ThemeNotice),
    Stop,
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
                Arc::new(MpvpaperPlayer::default()),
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
        let (theme_tx, theme_rx) = mpsc::sync_channel::<ThemeCommand>(64);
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
            theme_tx: theme_tx.clone(),
            stopping: AtomicBool::new(false),
            focused_monitor: Mutex::new(focused_monitor),
            known_active: Mutex::new(known_active),
            last_event_target: Mutex::new(HashMap::new()),
        });

        let (tx, rx) = mpsc::sync_channel::<Job>(JOB_QUEUE_CAP);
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
        let theme_handle = std::thread::spawn(move || theme_loop(theme_inner, theme_rx));
        *lugwall_wallpaper::locks::lock(&inner.theme_thread) = Some(theme_handle);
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

    /// Stop the presentation/application threads, then every external player
    /// (shutdown path). Every transition/request still pending is failed as an
    /// explicit shutdown exception so no lifecycle entry remains non-terminal.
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
        let _ = self.inner.theme_tx.try_send(ThemeCommand::Stop);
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

    /// Name of the player that animated wallpapers use, when available.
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

    pub fn set_transition(&self, name: &str) -> Result<(), String> {
        Effect::from_name(name)
            .map(|e| self.inner.engine.set_effect(e))
            .ok_or_else(|| format!("unknown transition '{name}' ({})", Effect::NAMES))
    }

    pub fn set_easing(&self, name: &str) -> Result<(), String> {
        Easing::from_name(name)
            .map(|e| self.inner.engine.set_easing(e))
            .ok_or_else(|| format!("unknown easing '{name}' ({})", Easing::NAMES))
    }

    /// Validate and apply the two animation choices together, so an invalid
    /// second value cannot leave the first one half-applied.
    pub fn set_animation(
        &self,
        transition: Option<&str>,
        easing: Option<&str>,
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
        if let Some(effect) = effect {
            self.inner.engine.set_effect(effect);
        }
        if let Some(easing) = easing {
            self.inner.engine.set_easing(easing);
        }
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

    /// Force the light or dark variant, or return to automatic (`auto`).
    ///
    /// An explicit choice is persisted in the state file and takes precedence
    /// over `[theme] variant_mode` until `theme set auto`, a restart included.
    /// The palette is regenerated and published before anything is persisted, so
    /// a failed publish cannot leave the state claiming a variant that was never
    /// written.
    pub fn set_variant(&self, variant: &str) -> Result<bool, String> {
        let forced = match variant {
            "light" => Some(RequestedMode::Light),
            "dark" => Some(RequestedMode::Dark),
            "auto" => None,
            other => {
                return Err(format!(
                    "variant must be light, dark or auto (got '{other}')"
                ))
            }
        };
        let _publish = lugwall_wallpaper::locks::lock(&self.inner.publish_lock);
        let config = self.inner.config_snapshot();
        let last = self
            .last_palette()
            .ok_or_else(|| "no palette yet; set a wallpaper first".to_string())?;
        let palette = if let Some(mode) = forced {
            // Switching between the already-computed dark/light schemes does
            // not need to re-read the source image.
            let mut p = last.clone();
            p.active_mode = match mode {
                RequestedMode::Light => lugwall_colors::Mode::Light,
                _ => lugwall_colors::Mode::Dark,
            };
            p.from_cache = true;
            p
        } else {
            app::generate(
                &config,
                last.origin.source(),
                app::variant_mode(&config),
                Some(true),
            )
            .map_err(|e| e.to_string())?
        };
        let published = app::publish(&config, &palette);
        if !published.all_ok() {
            return Err(format!(
                "cannot publish the new variant: {}",
                published.failure_summary()
            ));
        }
        let resolved = palette.active_mode.as_str().to_string();
        AppliedState::update(&self.inner.state_path, |state| {
            state.variant_override = forced.map(|_| variant.to_string());
            state.variant = resolved.clone();
        })
        .map_err(|e| format!("cannot persist the variant choice: {e}"))?;
        *lugwall_wallpaper::locks::lock(&self.inner.variant_override) =
            forced.map(|_| variant.to_string());
        *lugwall_wallpaper::locks::lock(&self.inner.last_palette) = Some(palette);
        Ok(true)
    }

    /// The live configuration (a snapshot for the caller).
    pub fn config(&self) -> Config {
        self.inner.config_snapshot()
    }

    /// Re-render the templates from the last palette (used by `daemon.reload`:
    /// a template edit must take effect without waiting for the next wallpaper
    /// change). Returns `None` when no palette has been published yet.
    pub fn republish(&self) -> Option<lugwall_colors::Applied> {
        let _publish = lugwall_wallpaper::locks::lock(&self.inner.publish_lock);
        let palette = self.last_palette()?;
        let config = self.inner.config_snapshot();
        Some(app::render(&config, &palette))
    }

    /// Apply a reloaded configuration, regenerating the palette when palette
    /// or variant settings changed, then republish JSON and templates.
    pub fn reload_config(&self, config: &Config) -> Result<Option<app::Published>, String> {
        let _publish = lugwall_wallpaper::locks::lock(&self.inner.publish_lock);
        let old = self.inner.config_snapshot();
        self.reconfigure(config);
        let Some(last) = self.last_palette() else {
            return Ok(None);
        };
        let palette_changed = old.palette.scheme != config.palette.scheme
            || old.palette.contrast != config.palette.contrast
            || old.theme.variant_mode != config.theme.variant_mode;
        let palette = if palette_changed {
            match app::generate(
                config,
                last.origin.source(),
                self.inner.requested_mode(config),
                Some(true),
            ) {
                Ok(palette) => palette,
                Err(e) => {
                    self.reconfigure(&old);
                    return Err(e.to_string());
                }
            }
        } else {
            last
        };
        let published = app::publish(config, &palette);
        if !published.all_ok() {
            // The transactional publish rolled back every output file; restore
            // the previous live configuration and do not advance the palette.
            self.reconfigure(&old);
            return Err(format!(
                "reload rendered with failures: {}",
                published.failure_summary()
            ));
        }
        *lugwall_wallpaper::locks::lock(&self.inner.last_palette) = Some(palette);
        Ok(Some(published))
    }

    pub fn palette_cache_stats(&self) -> (usize, u64) {
        lugwall_colors::PaletteCache::new(lugwall_core::paths::palette_cache_dir()).stats()
    }

    pub fn clear_palette_cache(&self) -> usize {
        lugwall_colors::PaletteCache::new(lugwall_core::paths::palette_cache_dir()).clear()
    }

    pub fn poster_stats(&self) -> (usize, u64) {
        dir_stats(&self.inner.poster_dir)
    }

    pub fn clear_posters(&self) -> usize {
        clear_dir(&self.inner.poster_dir)
    }

    /// Reconcile monitor list / active workspaces (hotplug, reload).
    pub fn apply_current(&self) {
        let _ = self.queue.try_send(Job::Reconcile);
    }

    /// Apply a workspace switch reported by the compositor watcher. The event
    /// is captured immediately with a monotonic sequence id, its resolved
    /// output and workspace identity; the engine prepares it asynchronously
    /// and the paint thread never stops advancing active transitions.
    pub fn request_switch(&self, switch: Switch) {
        let known_count = lugwall_wallpaper::locks::lock(&self.inner.known_monitors).len();
        let wants_reconcile = switch.monitors_changed
            || (switch.workspace_list_changed && known_count > 1)
            || (switch.monitor.is_none()
                && switch.workspace.is_none()
                && !switch.monitors_changed
                && !switch.workspace_list_changed);
        if wants_reconcile {
            let _ = self.queue.try_send(Job::Reconcile);
        }
        if switch.workspace_list_changed && switch.workspace.is_none() && !switch.monitors_changed {
            return;
        }
        if let Some(monitor) = &switch.monitor {
            *lugwall_wallpaper::locks::lock(&self.inner.focused_monitor) = Some(monitor.clone());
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
            let mut active = lugwall_wallpaper::locks::lock(&self.inner.known_active);
            if let Some(entry) = active.iter_mut().find(|(m, _)| *m == monitor) {
                entry.1 = workspace_id;
            } else {
                active.push((monitor.clone(), workspace_id));
            }
            debug_log(&format!("switch -> {active:?}"));
            Some(monitor)
        } else {
            let known_count = lugwall_wallpaper::locks::lock(&self.inner.known_monitors).len();
            let resolved = if known_count <= 1 {
                // Single output: the only monitor owns every workspace; no
                // discovery fork is needed per event.
                let monitor = lugwall_wallpaper::locks::lock(&self.inner.known_monitors)
                    .first()
                    .cloned()
                    .or_else(|| {
                        lugwall_wallpaper::locks::lock(&self.inner.focused_monitor).clone()
                    });
                let mut active = lugwall_wallpaper::locks::lock(&self.inner.known_active);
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
                            *lugwall_wallpaper::locks::lock(&self.inner.focused_monitor) =
                                Some(focused.name.clone());
                        }
                        self.inner.set_known_monitors(
                            &mons.iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
                        );
                        *lugwall_wallpaper::locks::lock(&self.inner.known_active) = pairs.clone();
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
                .or_else(|| lugwall_wallpaper::locks::lock(&self.inner.focused_monitor).clone())
                .or_else(|| {
                    lugwall_wallpaper::locks::lock(&self.inner.known_monitors)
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
        let sequence_id = self.inner.engine.next_sequence_id();
        let received_at = Instant::now();
        // Suppress only a consecutive duplicate for the same output/target
        // (Hyprland emits workspace + workspacev2 for one change). Distinct
        // alternating events 4 -> 3 -> 4 are never coalesced.
        let Some(path) = self.inner.engine.get(&monitor, &workspace) else {
            let event = WorkspaceEvent {
                sequence_id,
                output_id: monitor,
                workspace_id,
                workspace,
                received_at,
            };
            let config = self.inner.config_snapshot();
            let _ = self.inner.engine.submit_workspace_event(
                event,
                effect_for(config.wallpaper.transition),
                config.wallpaper.duration_ms,
                easing_for(config.wallpaper.easing),
            );
            return;
        };
        {
            let mut last = lugwall_wallpaper::locks::lock(&self.inner.last_event_target);
            if last.get(&monitor) == Some(&(workspace_id, path.clone())) {
                return;
            }
            last.insert(monitor.clone(), (workspace_id, path));
        }
        let config = self.inner.config_snapshot();
        let event = WorkspaceEvent {
            sequence_id,
            output_id: monitor,
            workspace_id,
            workspace,
            received_at,
        };
        if let Err(e) = self.inner.engine.submit_workspace_event(
            event,
            effect_for(config.wallpaper.transition),
            config.wallpaper.duration_ms,
            easing_for(config.wallpaper.easing),
        ) {
            debug_log(&format!(
                "switch ws {workspace_id} sequence {sequence_id} rejected: {e}"
            ));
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

fn effect_for(kind: TransitionKind) -> Effect {
    match kind {
        TransitionKind::Slide => Effect::Slide,
        TransitionKind::Fade => Effect::Fade,
        TransitionKind::None => Effect::Cut,
        TransitionKind::Zoom => Effect::Zoom,
        TransitionKind::Blur => Effect::Blur,
        TransitionKind::Wipe => Effect::Wipe,
        TransitionKind::Circle => Effect::Circle,
        TransitionKind::Split => Effect::Split,
    }
}

fn easing_for(kind: EasingKind) -> Easing {
    match kind {
        EasingKind::Linear => Easing::Linear,
        EasingKind::EaseIn => Easing::EaseIn,
        EasingKind::EaseOut => Easing::EaseOut,
        EasingKind::EaseInOut => Easing::EaseInOut,
    }
}

fn discover_monitors(engine: &Engine) -> Vec<String> {
    let mut out = engine.monitors();
    if let Ok(live) = lugwall_wallpaper::monitor::discover() {
        for m in live {
            if !out.contains(&m.name) {
                out.push(m.name);
            }
        }
    }
    out.sort();
    out
}

fn dir_stats(dir: &Path) -> (usize, u64) {
    let mut n = 0;
    let mut bytes = 0u64;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_file() {
                n += 1;
                bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (n, bytes)
}

fn clear_dir(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_file() && std::fs::remove_file(e.path()).is_ok() {
                n += 1;
            }
        }
    }
    n
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

/// What a batch of queued jobs asks for.
struct SetPlan {
    job: Job,
    /// Older requests for the same target, answered with an explicit
    /// superseded error (never the newer request's report or path).
    superseded: Vec<mpsc::Sender<Result<(ChainReport, EventOperation), String>>>,
}

enum PlanOp {
    Set(SetPlan),
    SetBatch(Job),
    Preview(PreviewJob),
    Repaint { switches: Vec<Switch>, force: bool },
    Reconcile,
}

#[allow(dead_code)]
struct Drain {
    /// Newest `Set` for compatibility with the coalescing tests.
    set_job: Option<Job>,
    superseded: Vec<()>,
    /// Ordered operations; preserves arrival order between Sets, previews
    /// and repaints while still coalescing repeated targets.
    ops: Vec<PlanOp>,
    /// At least one repaint was queued.
    want_current: bool,
    /// Paint even when the engine believes the monitor already shows the
    /// target (used by the startup pass).
    force_current: bool,
    /// Every switch queued in this batch, in arrival order. One slot could
    /// only describe one monitor, so a simultaneous two-output change lost one
    /// side.
    switches: Vec<Switch>,
    /// A monitor was added or removed: re-discover instead of trusting caches.
    monitors_changed: bool,
    /// Newest preview per monitor (summary; execution uses `ops`).
    previews: Vec<PreviewJob>,
    /// Startup waiters signalled after the batch's palette priming and paint.
    startup_done: Vec<mpsc::Sender<()>>,
}

#[allow(dead_code)]
impl Drain {
    /// True when the batch cannot be attributed from the events alone: a
    /// hotplug, or any switch that does not name both monitor and workspace.
    fn needs_discovery(&self) -> bool {
        self.monitors_changed
            || self.switches.iter().any(|s| {
                s.monitor.is_none() && (s.workspace.is_some() || !s.workspace_list_changed)
            })
    }

    /// A workspace was created/destroyed. On a single output the workspace
    /// events already describe everything; with several outputs another
    /// monitor's active workspace can change without its own event.
    fn has_workspace_list_change(&self) -> bool {
        self.switches.iter().any(|s| s.workspace_list_changed)
    }
}

/// Collapse queued jobs into the work that must run.
///
/// Split out of the worker loop so the rule that matters is testable: a `Set`
/// is a promise to paint and answer, so it is never dropped in favour of a
/// repaint.
fn target(job: &Job) -> Option<(String, String)> {
    match job {
        Job::Set {
            monitor, workspace, ..
        } => Some((monitor.clone(), workspace.clone())),
        _ => None,
    }
}

fn drain(queued: Vec<Job>) -> Drain {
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

fn switches_need_discovery(switches: &[Switch], monitors_changed: bool) -> bool {
    monitors_changed
        || switches
            .iter()
            .any(|s| s.monitor.is_none() && (s.workspace.is_some() || !s.workspace_list_changed))
}

fn wait_paint_prepared(
    inner: &Inner,
    sequence: u64,
    terminal: bool,
) -> Result<lugwall_wallpaper::RequestResult, String> {
    inner
        .engine
        .wait_for_request(sequence, terminal, Duration::from_secs(30))
        .ok_or_else(|| "timed out waiting for wallpaper preparation".to_string())
}

fn run_preview(inner: &Inner, monitor: &str, path: Option<String>) -> Result<(), String> {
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
    let config = inner.config_snapshot();
    let seq = inner
        .engine
        .submit_set(
            monitor,
            None,
            &path,
            effect_for(config.wallpaper.transition),
            config.wallpaper.duration_ms,
            easing_for(config.wallpaper.easing),
            RequestKind::Preview,
            false,
        )
        .map_err(|e| e.to_string())?;
    let result = wait_paint_prepared(inner, seq, true)?;
    if result.state == RequestState::Failed {
        return Err(result.error.unwrap_or_else(|| "preview failed".to_string()));
    }
    Ok(())
}

fn submit_workspace_transition(
    inner: &Inner,
    monitor: &str,
    workspace: i32,
    path: &str,
    force_cut: bool,
) -> Result<u64, String> {
    let config = inner.config_snapshot();
    let seq = inner.engine.next_sequence_id();
    let request = PaintRequest {
        sequence_id: seq,
        output_id: monitor.to_string(),
        workspace: Some(workspace.to_string()),
        workspace_id: Some(workspace),
        path: path.to_string(),
        effect: if force_cut {
            Effect::Cut
        } else {
            effect_for(config.wallpaper.transition)
        },
        direction: if force_cut {
            Some(lugwall_wallpaper::transition::Direction::Flat)
        } else {
            None
        },
        duration_ms: config.wallpaper.duration_ms,
        easing: easing_for(config.wallpaper.easing),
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

fn reconcile_monitors(inner: &Inner) {
    if inner.stopping.load(Ordering::SeqCst) {
        return;
    }
    let mons = match lugwall_wallpaper::monitor::discover() {
        Ok(mons) => mons,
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

fn apply_repaint_plan(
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

fn worker_loop(inner: Arc<Inner>, rx: mpsc::Receiver<Job>) {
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
        if !plan.startup_done.is_empty() && !has_set {
            inner.prime_palette();
        }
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
        for done in plan.startup_done {
            let _ = done.send(());
        }
    }
    inner.engine.stop_all_players();
}

/// The single presentation owner. It advances all active transitions,
/// evaluates the per-output compositor and presents at most one coherent frame
/// per output per available frame callback. Palette/template work never runs
/// on this thread.
fn paint_loop(inner: Arc<Inner>, engine: Arc<Engine>) {
    let settle = lugwall_wallpaper::watch::settle();
    let mut reasserts: HashMap<String, ReassertState> = HashMap::new();
    loop {
        let observed = engine.wake_generation();
        if inner.stopping.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        let report = engine.step_presentations(now);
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
                    workspace,
                    path,
                    palette_path,
                    kind: RequestKind::Workspace,
                    ..
                } => {
                    let notice = ThemeNotice {
                        output_id,
                        workspace,
                        path,
                        palette_path,
                    };
                    if inner.theme_tx.try_send(ThemeCommand::Sync(notice)).is_err() {
                        debug_log("theme sync queue full; dropping stale notice");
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
            let config = inner.config_snapshot();
            let request = PaintRequest {
                sequence_id: engine.next_sequence_id(),
                output_id: monitor.clone(),
                workspace,
                workspace_id,
                path,
                effect: Effect::Cut,
                direction: Some(lugwall_wallpaper::transition::Direction::Flat),
                duration_ms: config.wallpaper.duration_ms,
                easing: easing_for(config.wallpaper.easing),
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

fn theme_loop(inner: Arc<Inner>, rx: mpsc::Receiver<ThemeCommand>) {
    while let Ok(command) = rx.recv() {
        match command {
            ThemeCommand::Stop => break,
            ThemeCommand::Sync(notice) => {
                if inner.stopping.load(Ordering::SeqCst) {
                    break;
                }
                sync_committed_theme(&inner, notice);
            }
        }
    }
}

impl Inner {
    /// Regenerate and publish the palette for what is on screen, so a restarted
    /// daemon can answer `theme get` and flip variants before the next `set`.
    /// The palette cache makes this cheap (a file read plus a hash). Runs on the
    /// paint thread as part of the startup batch, so readiness can wait for it.
    fn prime_palette(&self) {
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
        let path = active
            .iter()
            .find_map(|m| visible(&m.name, m.workspace))
            .or_else(|| {
                self.engine
                    .monitors()
                    .into_iter()
                    .find_map(|m| self.engine.workspaces_for(&m).into_values().next())
            });
        let Some(path) = path else {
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
            }
            Err(e) => eprintln!("lugwall: cannot prime the palette from {path}: {e}"),
        }
    }

    fn config_snapshot(&self) -> Config {
        lugwall_wallpaper::locks::lock(&self.config).clone()
    }

    /// Publish a wallpaper-engine transition when compositor availability
    /// changed since the last report.
    fn note_backend_change(&self) {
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
    fn requested_mode(&self, config: &Config) -> RequestedMode {
        match lugwall_wallpaper::locks::lock(&self.variant_override).as_deref() {
            Some("light") => RequestedMode::Light,
            Some("dark") => RequestedMode::Dark,
            _ => app::variant_mode(config),
        }
    }

    /// Replace the cached monitor list after a successful discovery, so
    /// `known_monitors`/`first_monitor` do not keep naming an unplugged output.
    fn set_known_monitors(&self, monitors: &[String]) {
        let mut known = lugwall_wallpaper::locks::lock(&self.known_monitors);
        known.clear();
        known.extend(monitors.iter().cloned());
    }
}

fn run_batch(inner: &Inner, job: &Job, seq: u64) -> Result<BatchReport, String> {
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
            Some(seq) => {
                let result = wait_paint_prepared(inner, seq, false)?;
                if result.state == RequestState::Failed {
                    let _ = inner.engine.restore_assignments(monitor, previous_map);
                    return Err(result
                        .error
                        .unwrap_or_else(|| "batch wallpaper preparation failed".to_string()));
                }
                result.outcome
            }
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

fn run_chain(inner: &Inner, job: &Job, seq: u64) -> ChainReport {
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
    let request_seq = inner.engine.next_sequence_id();
    let request = PaintRequest {
        sequence_id: request_seq,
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
            if result.state == RequestState::Failed {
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
    )
}

/// Stages 2 and 3 for a wallpaper that is already on screen: palette, JSON
/// export, templates.
fn colors_then_templates(
    inner: &Inner,
    base: ChainReport,
    input: &Path,
    seq: Option<u64>,
    wallpaper_stage: StageOutcome,
) -> ChainReport {
    if inner.stopping.load(Ordering::SeqCst) {
        return ChainReport {
            failed_stage: "color".into(),
            failed_detail: "daemon is stopping".into(),
            ..base
        };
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
fn sync_committed_theme(inner: &Inner, notice: ThemeNotice) {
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
    let report = colors_then_templates(
        inner,
        base,
        &notice.palette_path,
        Some(seq),
        wallpaper_stage,
    );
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

fn debug_log(msg: &str) {
    if std::env::var_os("LUGWALL_DEBUG").is_some() {
        eprintln!("lugwall: {msg}");
    }
}

fn failed(detail: &str) -> StageOutcome {
    StageOutcome {
        ok: false,
        detail: detail.into(),
        elapsed_ms: 0,
    }
}

fn persist_pipeline(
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

#[cfg(test)]
mod tests {
    use super::*;

    fn switch(monitor: Option<&str>, workspace: Option<i32>) -> Switch {
        Switch {
            monitor: monitor.map(str::to_string),
            workspace,
            monitors_changed: false,
            workspace_list_changed: false,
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

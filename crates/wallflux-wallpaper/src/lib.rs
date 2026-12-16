//! Wallflux wallpaper engine.
//!
//! This crate owns everything about putting pixels on a screen: per-monitor and
//! per-workspace assignments, still-image decoding and preloading, transition
//! blending, animated playback through an external player, the Hyprland
//! workspace watcher, and presentation behind [`SurfaceBackend`]
//! ([`backend::default_backend`] picks the live layer-shell backend when the
//! `live` feature is on and a compositor answers, else [`NullBackend`]:
//! degraded mode, where assignments still work).
//!
//! It does not know what a palette is: the color engine samples the path
//! returned by [`Engine::palette_input`] on its own.

pub mod assign;
pub mod backend;
pub mod decode;
#[cfg(feature = "gpu")]
pub mod gpu_render;
#[cfg(feature = "live")]
pub mod live;
pub mod locks;
pub mod monitor;
mod pacing;
pub mod player;
pub mod render;
pub mod transition;
pub mod watch;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::assign::Assignments;
use crate::decode::{is_animated, load, Decoded};
use crate::player::{palette_source_for, PaletteSource, Player};
use crate::render::{CpuRenderer, Frame, FrameRenderer, GraphicsInfo, RenderError, RendererKind};

/// Decoded source images kept warm (four 1080p wallpapers ≈ 25 MB).
const PRELOADED_CAP: usize = 4;
/// Cover-fitted frames kept warm (one per monitor plus one in flight).
const FRAME_CACHE_CAP: usize = 3;
/// Video poster frames kept warm (the current video and the previous one).
const POSTER_CAP: usize = 2;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("assignments: {0}")]
    Assign(#[from] assign::AssignError),
    #[error("decode: {0}")]
    Decode(#[from] decode::DecodeError),
    #[error("player: {0}")]
    Player(#[from] player::PlayerError),
    #[error("no compositor: {0}")]
    NoCompositor(String),
    #[error("unknown monitor '{0}'")]
    UnknownMonitor(String),
}

/// Presentation sink for decoded frames.
pub trait SurfaceBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// True when frames actually reach a screen.
    fn available(&self) -> bool;
    /// Present `frame`, already cover-fit to `width`×`height` and in the
    /// engine's frame order: ARGB8888 little-endian (B,G,R,A in memory), which
    /// is what `wl_shm` expects. The live backend writes it directly; other
    /// backends may interpret the bytes freely.
    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32);

    /// Present a backend-native frame. The default implementation converts to
    /// CPU bytes (a readback for GPU frames) and calls [`Self::show`]; a live
    /// backend that shares the GPU context overrides this to attach a DMA-BUF
    /// buffer directly without a round trip through CPU memory.
    fn present_frame(
        &self,
        monitor: &str,
        frame: &Frame,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        match frame {
            Frame::Cpu(bytes) => {
                self.show(monitor, bytes, width, height);
                Ok(())
            }
            #[cfg(feature = "gpu")]
            Frame::Gpu(texture) => match texture.readback() {
                Ok(bytes) => {
                    self.show(monitor, &bytes, width, height);
                    Ok(())
                }
                Err(e) => Err(RenderError::Present(format!(
                    "GPU frame readback for presentation failed: {e}"
                ))),
            },
        }
    }

    /// Release any GPU presentation resources after the engine falls back to
    /// the CPU renderer. Backends without GPU state do nothing.
    fn detach_gpu(&self) {}
}

/// Trace helper: `WALLFLUX_DEBUG=1` makes engine decisions visible on stderr.
pub(crate) fn debug_log(msg: &str) {
    if std::env::var("WALLFLUX_DEBUG")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        eprintln!("wallflux[{:?}]: {msg}", std::thread::current().id());
    }
}

/// Headless backend: records the last frame per monitor. Used in tests and in
/// degraded mode (where [`Engine::degraded`] reports presentation unavailable).
/// A recorded frame: (width, height, B,G,R,A bytes).
type RecordedFrame = (u32, u32, Vec<u8>);

#[derive(Debug, Default)]
pub struct NullBackend {
    frames: std::sync::Mutex<HashMap<String, RecordedFrame>>,
}

impl NullBackend {
    pub fn last(&self, monitor: &str) -> Option<(u32, u32, Vec<u8>)> {
        locks::lock(&self.frames).get(monitor).cloned()
    }
}

impl SurfaceBackend for NullBackend {
    fn name(&self) -> &'static str {
        "null"
    }

    fn available(&self) -> bool {
        false
    }

    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        locks::lock(&self.frames).insert(monitor.to_string(), (width, height, frame.to_vec()));
    }
}

/// What `set_wallpaper` did, for the daemon pipeline.
#[derive(Debug, Clone)]
pub struct SetOutcome {
    pub monitor: String,
    pub workspace: String,
    pub path: PathBuf,
    pub animated: bool,
    /// Image the color engine should use (still path or poster path).
    pub palette_path: PathBuf,
}

/// Insertion-ordered cache with a hard entry cap.
///
/// A decoded 1080p wallpaper is ~6 MB and a cover-fitted frame ~8 MB, so an
/// unbounded map is a memory leak with a friendly name: the daemon used to grow
/// by ~12 MB for every workspace it had ever displayed (measured 54 MB → 164 MB
/// after visiting nine). The caps keep the hot pair — what is on screen and what
/// is coming next — and let everything else be decoded again.
#[derive(Debug)]
struct Bounded<V> {
    cap: usize,
    map: std::collections::HashMap<FrameKey, V>,
    order: std::collections::VecDeque<FrameKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FrameKey {
    monitor: String,
    path: String,
    w: u32,
    h: u32,
    /// Identity of the file's *content* (length + mtime). Without it, replacing
    /// an image in place (`cp new.jpg hero.jpg`) kept serving the old pixels
    /// from every cache until the daemon restarted.
    stamp: u64,
}

/// Cheap content identity for a file: length plus modification time.
fn file_stamp(path: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => {
            m.len() ^ (m.mtime() as u64).rotate_left(24) ^ (m.mtime_nsec() as u64).rotate_left(48)
        }
        Err(_) => 0,
    }
}

impl FrameKey {
    fn new(monitor: &str, path: &str, w: u32, h: u32) -> Self {
        Self {
            monitor: monitor.to_string(),
            path: path.to_string(),
            w,
            h,
            stamp: file_stamp(path),
        }
    }

    /// Key for a cache that is not per-monitor or per-size.
    fn cache(path: &str) -> Self {
        Self {
            monitor: String::new(),
            path: path.to_string(),
            w: 0,
            h: 0,
            stamp: file_stamp(path),
        }
    }
}

impl<V: Clone> Bounded<V> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            map: std::collections::HashMap::with_capacity(cap),
            order: std::collections::VecDeque::with_capacity(cap),
        }
    }

    fn get(&self, key: &FrameKey) -> Option<V> {
        self.map.get(key).cloned()
    }

    fn insert(&mut self, key: FrameKey, value: V) {
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.map.len() >= self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    fn map_clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    /// Drop every entry whose key fails `keep` (used when an output disappears).
    fn retain(&mut self, keep: impl Fn(&FrameKey) -> bool) {
        self.map.retain(|key, _| keep(key));
        self.order.retain(|key| keep(key));
    }
}

/// The wallpaper engine.
pub struct Engine {
    assignments: std::sync::Mutex<Assignments>,
    preloaded: RwLock<Bounded<Arc<Decoded>>>,
    posters: RwLock<Bounded<Arc<Decoded>>>,
    poster_dir: PathBuf,
    player: Arc<dyn Player>,
    backend: Arc<dyn SurfaceBackend>,
    renderer: RwLock<Arc<dyn FrameRenderer>>,
    graphics: RwLock<GraphicsInfo>,
    transition: std::sync::Mutex<TransitionSettings>,
    /// Known output sizes (pixels). Refreshed from the compositor;
    /// presentation falls back to image size when unknown.
    sizes: std::sync::Mutex<HashMap<String, (u32, u32)>>,
    /// Last cover-fit frame per (monitor, path, content stamp, w, h):
    /// repeated paints (the workspace watcher repaints several times per
    /// switch) then cost only the presentation copy. Keyed by path and file
    /// stamp rather than by the decoded `Arc` address, because a freed image's
    /// address can be reused by a later decode (see `frame_for`).
    frame_cache: std::sync::Mutex<Bounded<Arc<Frame>>>,
    /// Last frame presented per monitor. Transitions animate from what is on
    /// screen rather than from black.
    last_frame: std::sync::Mutex<HashMap<String, Arc<Frame>>>,
    /// Animated wallpaper currently handed to the external player, per monitor.
    /// Kept so a repaint for the same video does not paint a poster frame over
    /// it and a switch to a still wallpaper stops the player.
    playing: std::sync::Mutex<HashMap<String, String>>,
    /// Workspace each monitor last showed, for slide direction.
    shown_ws: std::sync::Mutex<HashMap<String, i32>>,
    /// Monitors whose last transition was cut short by a newer paint request.
    /// The frame on screen is a partial blend, so the next repaint for the same
    /// target must not be skipped as "already shown".
    incomplete: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Paint generations: a newer request for a monitor supersedes that
    /// monitor's running animation, while an unrelated monitor's paint must not
    /// cancel it. `global` is bumped by a paint request that names no output
    /// (daemon reload, an unattributed compositor event) and supersedes all.
    paint_gen: std::sync::Mutex<PaintGenerations>,
    /// What each monitor is currently showing, so a repaint that catches a
    /// transient/unmapped workspace keeps the current image instead of guessing.
    shown: std::sync::Mutex<HashMap<String, String>>,
    /// Daemon shutdown requested: never start a new external player/paint.
    stop_requested: std::sync::atomic::AtomicBool,
    /// The last paint ended because presentation backpressure dropped a frame.
    last_backpressure: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    prepare_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    last_metrics: std::sync::Mutex<Option<AnimationMetrics>>,
}

#[derive(Debug, Clone, Copy)]
struct TransitionSettings {
    effect: transition::Effect,
    duration_ms: u64,
    easing: transition::Easing,
}

impl Default for TransitionSettings {
    fn default() -> Self {
        Self {
            effect: transition::Effect::Slide,
            duration_ms: transition::DEFAULT_DURATION_MS,
            easing: transition::Easing::default(),
        }
    }
}

#[derive(Debug, Default)]
struct PaintGenerations {
    global: u64,
    monitors: HashMap<String, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaintToken {
    global: u64,
    monitor: u64,
}

/// Threshold above which a rendered frame counts as a late start.
const LATE_START_TOLERANCE: Duration = Duration::from_millis(1);

/// Metrics observed by the engine for one paint.
///
/// Scheduler decisions are not counted here: `rendered_frames` is incremented
/// only after `Transition::render` returns and `backend_calls` only after
/// `SurfaceBackend::show` returns. A successful `show` is a completed backend
/// call, not proof that the compositor or display presented the frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AnimationMetrics {
    rendered_frames: u32,
    backend_calls: u32,
    skipped_slots: u32,
    late_frame_starts: u32,
    max_start_lateness: Duration,
    render_time: Duration,
    backend_call_time: Duration,
    preparation_time: Duration,
    animation_elapsed: Duration,
    cancelled: bool,
}

impl AnimationMetrics {
    /// Record the lateness observed when actual rendering starts.
    fn note_render_start(&mut self, elapsed: Duration, deadline: Duration) -> Duration {
        let lateness = elapsed.saturating_sub(deadline);
        if lateness > LATE_START_TOLERANCE {
            self.late_frame_starts += 1;
        }
        self.max_start_lateness = self.max_start_lateness.max(lateness);
        lateness
    }

    fn add_render(&mut self, duration: Duration) {
        self.rendered_frames += 1;
        self.render_time += duration;
    }

    fn add_backend_call(&mut self, duration: Duration) {
        self.backend_calls += 1;
        self.backend_call_time += duration;
    }

    fn total_preparation_and_animation(&self) -> Duration {
        self.preparation_time + self.animation_elapsed
    }

    fn log(&self, target_ms: u64) {
        debug_log(&format!(
            "animation: rendered_frames={} backend_calls={} skipped_slots={} late_frame_starts={} max_start_lateness={:.1}ms render_time={:.1}ms backend_call_time={:.1}ms preparation_time={:.1}ms animation_elapsed={:.1}ms total_prep_animation={:.1}ms target={}ms cancelled={}",
            self.rendered_frames,
            self.backend_calls,
            self.skipped_slots,
            self.late_frame_starts,
            self.max_start_lateness.as_secs_f64() * 1000.0,
            self.render_time.as_secs_f64() * 1000.0,
            self.backend_call_time.as_secs_f64() * 1000.0,
            self.preparation_time.as_secs_f64() * 1000.0,
            self.animation_elapsed.as_secs_f64() * 1000.0,
            self.total_preparation_and_animation().as_secs_f64() * 1000.0,
            target_ms,
            self.cancelled
        ));
    }
}

impl Engine {
    /// Tell the engine the daemon is shutting down so no paint or player can
    /// start after the shutdown sweep.
    pub fn request_stop(&self) {
        self.stop_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.request_repaint();
    }

    pub fn is_stopping(&self) -> bool {
        self.stop_requested
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn open(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
    ) -> Result<Self, EngineError> {
        let presentation = if backend.available() {
            if backend.name() == "wayland" {
                "wl_shm"
            } else {
                "headless"
            }
        } else {
            "headless"
        };
        let info = GraphicsInfo::cpu("cpu", backend.name(), presentation);
        Self::open_with_graphics(
            dir,
            poster_dir,
            player,
            backend,
            Arc::new(CpuRenderer),
            info,
        )
    }

    /// Open the engine with an explicit renderer and diagnostics chosen by
    /// [`backend::select_graphics`].
    pub fn open_with_graphics(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
        renderer: Arc<dyn FrameRenderer>,
        graphics: GraphicsInfo,
    ) -> Result<Self, EngineError> {
        Ok(Self {
            assignments: std::sync::Mutex::new(Assignments::load(dir)?),
            preloaded: RwLock::new(Bounded::new(PRELOADED_CAP)),
            posters: RwLock::new(Bounded::new(POSTER_CAP)),
            poster_dir,
            player,
            backend,
            renderer: RwLock::new(renderer),
            graphics: RwLock::new(graphics),
            transition: std::sync::Mutex::new(TransitionSettings::default()),
            sizes: std::sync::Mutex::new(HashMap::new()),
            frame_cache: std::sync::Mutex::new(Bounded::new(FRAME_CACHE_CAP)),
            last_frame: std::sync::Mutex::new(HashMap::new()),
            shown_ws: std::sync::Mutex::new(HashMap::new()),
            incomplete: std::sync::Mutex::new(std::collections::HashSet::new()),
            playing: std::sync::Mutex::new(HashMap::new()),
            paint_gen: std::sync::Mutex::new(PaintGenerations::default()),
            shown: std::sync::Mutex::new(HashMap::new()),
            stop_requested: std::sync::atomic::AtomicBool::new(false),
            last_backpressure: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            prepare_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            last_metrics: std::sync::Mutex::new(None),
        })
    }

    fn renderer(&self) -> Arc<dyn FrameRenderer> {
        locks::read(&self.renderer).clone()
    }

    /// Snapshot of the selected graphics backend for status diagnostics.
    pub fn graphics_info(&self) -> GraphicsInfo {
        locks::read(&self.graphics).clone()
    }

    /// Replace the active renderer with the CPU fallback after a GPU failure.
    fn disable_gpu(&self, reason: &str) {
        if self.renderer().kind() != RendererKind::Gpu {
            return;
        }
        *locks::write(&self.renderer) = Arc::new(CpuRenderer);
        self.backend.detach_gpu();
        {
            let mut info = locks::write(&self.graphics);
            info.selected = "cpu";
            info.presentation = if self.backend.available() && self.backend.name() == "wayland" {
                "wl_shm".into()
            } else {
                "headless".into()
            };
            info.api = None;
            info.dmabuf = false;
            info.explicit_sync = false;
            info.capabilities = crate::render::GraphicsCapabilities::default();
            info.fallback_reason = Some(reason.to_string());
        }
        locks::lock(&self.frame_cache).map_clear();
        locks::lock(&self.last_frame).clear();
    }

    /// Re-read output sizes from the compositor (best effort; failures keep
    /// the previous map). Presentation uses these for cover-fit scaling.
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

    /// Stop only the external player owned for `monitor` (preview clear when
    /// the monitor has no assignment to restore).
    pub fn stop_monitor_player(&self, monitor: &str) {
        locks::lock(&self.playing).remove(monitor);
        self.player.stop(monitor);
    }

    /// Stop every external player (daemon shutdown). Child processes are reaped
    /// so no `mpvpaper` is left painting after the daemon is gone.
    pub fn stop_all_players(&self) {
        let mut playing = locks::lock(&self.playing);
        for monitor in playing.keys() {
            self.player.stop(monitor);
        }
        playing.clear();
    }

    /// Forget every per-monitor cache entry for outputs that are no longer
    /// present, and release any player that was running on one.
    ///
    /// Called after a compositor hotplug event. Without it, re-adding an output
    /// with the same connector name reused the old `shown`/frame/size entries:
    /// the engine believed the recreated monitor already showed the wallpaper
    /// and skipped the paint, leaving it blank.
    pub fn retain_monitors(&self, present: &[String]) {
        let keep = |monitor: &str| present.iter().any(|p| p == monitor);
        {
            let mut playing = locks::lock(&self.playing);
            let gone: Vec<String> = playing
                .keys()
                .filter(|monitor| !keep(monitor))
                .cloned()
                .collect();
            for monitor in gone {
                playing.remove(&monitor);
                self.player.stop(&monitor);
            }
        }
        locks::lock(&self.shown).retain(|monitor, _| keep(monitor));
        locks::lock(&self.shown_ws).retain(|monitor, _| keep(monitor));
        locks::lock(&self.incomplete).retain(|monitor| keep(monitor));
        locks::lock(&self.last_frame).retain(|monitor, _| keep(monitor));
        locks::lock(&self.sizes).retain(|monitor, _| keep(monitor));
        locks::lock(&self.frame_cache).retain(|key| keep(&key.monitor));
    }

    pub(crate) fn output_size(&self, monitor: &str) -> Option<(u32, u32)> {
        locks::lock(&self.sizes).get(monitor).copied()
    }

    #[cfg(test)]
    pub(crate) fn assignments_dir(&self) -> PathBuf {
        locks::lock(&self.assignments).dir().to_path_buf()
    }

    /// Re-apply the mapped wallpaper for every currently active workspace.
    /// Used by the workspace watcher and by `daemon.reload`.
    pub fn apply_current(&self) {
        let mons = crate::monitor::discover().unwrap_or_default();
        debug_log(&format!("apply_current: discover -> {mons:?}"));
        let active: Vec<(String, i32)> = mons.into_iter().map(|m| (m.name, m.workspace)).collect();
        self.apply_current_known(&active);
    }

    /// Repaint the mapping for each `(monitor, active_workspace)` pair.
    /// Split out from [`Engine::apply_current`] so the logic is testable
    /// without a compositor.
    ///
    /// Returns the monitors that actually repainted, so the caller can follow
    /// each of them with the matching palette and theme (and skip the ones that
    /// already showed the right wallpaper).
    pub fn apply_current_known(&self, active: &[(String, i32)]) -> Vec<(String, i32)> {
        self.repaint_active(active, None)
    }

    /// [`Engine::apply_current_known`] with an explicit effect.
    ///
    /// The daemon's post-switch re-asserts pass [`transition::Effect::Cut`]:
    /// they exist to correct a frame the compositor replaced with its own
    /// pre-switch snapshot, and replaying the full animation for a correction
    /// would visibly animate the same switch twice.
    ///
    /// A target whose previous transition was interrupted is repainted even
    /// though `shown` already names it: the screen only holds a partial blend.
    ///
    /// An event-driven pass (`effect: None`) cuts, it does not replay the
    /// configured transition: on a workspace switch the compositor is already
    /// animating that change, so our own slide would show the same switch a
    /// second time once the workspace had been replaced. The configured
    /// transition belongs to an explicit `set`, where nothing else animates.
    pub fn repaint_active(
        &self,
        active: &[(String, i32)],
        effect: Option<transition::Effect>,
    ) -> Vec<(String, i32)> {
        let mut painted = Vec::new();
        for (name, workspace) in active {
            let ws = workspace.to_string();
            match self.get(name, &ws) {
                Some(path) => {
                    let previous = locks::lock(&self.shown).get(name).cloned();
                    let previous_ws = locks::lock(&self.shown_ws).get(name).copied();
                    let unfinished = locks::lock(&self.incomplete).contains(name);
                    // An explicit effect means "paint this pass regardless":
                    // it is a correction, not an event-driven repaint.
                    if effect.is_none()
                        && previous.as_deref() == Some(path.as_str())
                        && previous_ws == Some(*workspace)
                        && !unfinished
                    {
                        // Same wallpaper already on this monitor: a compositor
                        // event storm (workspace + layer churn) must not restart
                        // the animation.
                        debug_log(&format!("apply_current: {name} ws {ws} unchanged"));
                        continue;
                    }
                    let dir = transition::direction_for(previous_ws, *workspace);
                    debug_log(&format!(
                        "apply_current: {name} ws {ws} -> {path} (dir {:?}, forced: {})",
                        dir,
                        effect.is_some()
                    ));
                    // One transition for both paths: an explicit set and a
                    // workspace switch use the same configured effect. A switch
                    // must still be a single paint — a second paint (a client
                    // re-applying the palette through `set`) is what used to
                    // replay the transition after the workspace had changed.
                    let eff = effect.unwrap_or_else(|| self.effect());
                    if let Err(e) = self.present_directed(name, Some(&ws), &path, eff, dir) {
                        debug_log(&format!("apply_current: present failed: {e}"));
                    } else {
                        painted.push((name.clone(), *workspace));
                    }
                }
                None => {
                    // Unmapped workspace (or a transient workspace id seen while
                    // the compositor animates): keep whatever is already on
                    // screen. Guessing another workspace's image would flash the
                    // wrong wallpaper.
                    let shown = locks::lock(&self.shown).get(name).cloned();
                    debug_log(&format!(
                        "apply_current: {name} ws {ws} -> no mapping (showing {shown:?})"
                    ));
                }
            }
        }
        painted
    }

    /// Name of that player ("mpvpaper" when present).
    pub fn player_name(&self) -> Option<&'static str> {
        self.player.available().then(|| self.player.name())
    }

    /// True when frames reach a real screen.
    pub fn degraded(&self) -> bool {
        !self.backend.available()
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    pub fn set_transition_ms(&self, ms: u64) {
        locks::lock(&self.transition).duration_ms = ms.clamp(50, 2000);
    }

    pub fn set_easing(&self, easing: transition::Easing) {
        locks::lock(&self.transition).easing = easing;
    }

    pub fn easing(&self) -> transition::Easing {
        locks::lock(&self.transition).easing
    }

    /// True when `monitor` is already painting (or has painted) the assignment
    /// for `workspace`.
    ///
    /// The watcher uses this to ignore the redundant lines of one compositor
    /// event burst: cancelling a running animation that is already heading for
    /// the same target only made the switch stutter.
    pub fn shows(&self, monitor: &str, workspace: i32) -> bool {
        let ws = workspace.to_string();
        let Some(path) = self.get(monitor, &ws) else {
            return false;
        };
        let shown = locks::lock(&self.shown).get(monitor).cloned();
        let shown_ws = locks::lock(&self.shown_ws).get(monitor).copied();
        shown.as_deref() == Some(path.as_str()) && shown_ws == Some(workspace)
    }

    /// Supersede every running animation (a paint request that names no
    /// output, or a reload).
    pub fn request_repaint(&self) {
        locks::lock(&self.paint_gen).global += 1;
    }

    /// Supersede only `monitor`'s running animation: a switch on one output
    /// must not abort a transition on another.
    pub fn request_repaint_for(&self, monitor: &str) {
        let mut generations = locks::lock(&self.paint_gen);
        *generations.monitors.entry(monitor.to_string()).or_default() += 1;
    }

    fn begin_paint(&self, monitor: &str) -> PaintToken {
        let mut generations = locks::lock(&self.paint_gen);
        let global = generations.global;
        let monitor_gen = generations.monitors.entry(monitor.to_string()).or_default();
        *monitor_gen += 1;
        PaintToken {
            global,
            monitor: *monitor_gen,
        }
    }

    fn paint_is_current(&self, monitor: &str, token: PaintToken) -> bool {
        let generations = locks::lock(&self.paint_gen);
        generations.global == token.global
            && generations.monitors.get(monitor).copied().unwrap_or(0) == token.monitor
    }

    fn finish_metrics(&self, mut metrics: AnimationMetrics, target_ms: u64, cancelled: bool) {
        metrics.cancelled = cancelled;
        metrics.log(target_ms);
        #[cfg(test)]
        {
            *locks::lock(&self.last_metrics) = Some(metrics);
        }
    }

    #[cfg(test)]
    fn set_prepare_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *locks::lock(&self.prepare_hook) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn last_animation_metrics(&self) -> Option<AnimationMetrics> {
        *locks::lock(&self.last_metrics)
    }

    pub fn set_effect(&self, effect: transition::Effect) {
        locks::lock(&self.transition).effect = effect;
    }

    pub fn effect(&self) -> transition::Effect {
        locks::lock(&self.transition).effect
    }

    /// Decode every assigned still wallpaper into memory. Returns decoded count.
    pub fn preload_all(&self, threads: usize) -> usize {
        let mut paths: Vec<String> = {
            let a = locks::lock(&self.assignments);
            let mut out = Vec::new();
            for mon in a.monitors() {
                for (_, path) in a.workspaces_for(&mon) {
                    if !is_animated(&path) {
                        out.push(path);
                    }
                }
            }
            out
        };
        let workers = if threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        } else {
            threads
        }
        .max(1);
        // Warming more images than the cache holds would decode them only to
        // evict them again, so the preload is capped at the cache size.
        // One image is routinely assigned to many workspaces; decoding it once
        // per assignment would evict the very entry it just warmed.
        let mut seen = std::collections::HashSet::new();
        paths.retain(|p| seen.insert(p.clone()));
        paths.truncate(PRELOADED_CAP);
        let workers = workers.min(paths.len().max(1));
        let queue = std::sync::Mutex::new(paths.into_iter());
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let next = locks::lock(&queue).next();
                    let Some(path) = next else { break };
                    if let Ok(img) = load(&path) {
                        self.preloaded
                            .write()
                            .unwrap()
                            .insert(FrameKey::cache(&path), img);
                        done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
        });
        done.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn preloaded_count(&self) -> usize {
        locks::read(&self.preloaded).len()
    }

    fn still(&self, path: &str) -> Option<Arc<Decoded>> {
        let key = FrameKey::cache(path);
        if let Some(img) = locks::read(&self.preloaded).get(&key) {
            return Some(img);
        }
        let img = load(path).ok()?;
        locks::write(&self.preloaded).insert(key, Arc::clone(&img));
        Some(img)
    }

    fn poster(&self, video: &Path) -> Option<Arc<Decoded>> {
        let key = FrameKey::cache(&video.to_string_lossy());
        if let Some(img) = locks::read(&self.posters).get(&key) {
            return Some(img);
        }
        let path = player::ensure_poster(&self.poster_dir, video).ok()?;
        let img = load(&path.to_string_lossy()).ok()?;
        locks::write(&self.posters).insert(key, Arc::clone(&img));
        Some(img)
    }

    /// Present `path` first, then persist the assignment.
    ///
    /// The order matters: persisting before the image is validated used to leave
    /// a typo'd path permanently mapped to the workspace, so every later switch
    /// painted nothing (and the error appeared only once).
    pub fn set_wallpaper(
        &self,
        monitor: &str,
        workspace: &str,
        path: &str,
    ) -> Result<SetOutcome, EngineError> {
        if !crate::assign::valid_monitor(monitor) {
            return Err(EngineError::Assign(
                crate::assign::AssignError::InvalidMonitor(monitor.to_string()),
            ));
        }
        let outcome = self.present(monitor, Some(workspace), path)?;
        locks::lock(&self.assignments).set(monitor, workspace, path)?;
        Ok(outcome)
    }

    /// Validate one wallpaper path without presenting it. Animated files need
    /// the external player; still files only have their header/dimensions read
    /// so a large batch does not decode every image up front.
    pub fn validate_wallpaper(&self, path: &str) -> Result<(), EngineError> {
        let file = std::fs::File::open(path).map_err(|source| {
            EngineError::Decode(decode::DecodeError::Read {
                path: path.to_string(),
                source,
            })
        })?;
        let meta = file.metadata().map_err(|source| {
            EngineError::Decode(decode::DecodeError::Read {
                path: path.to_string(),
                source,
            })
        })?;
        if !meta.is_file() {
            return Err(EngineError::Decode(decode::DecodeError::Decode {
                path: path.to_string(),
                detail: "not a regular file".into(),
            }));
        }
        if is_animated(path) {
            if !self.player.available() {
                return Err(EngineError::Player(player::PlayerError::Missing));
            }
            return Ok(());
        }
        decode::validate(path)?;
        Ok(())
    }

    /// Validate a whole batch first, persist it with one atomic write, and
    /// paint at most the currently active workspace when it is part of the
    /// batch. Inactive slots are stored without rendering or changing the
    /// visible monitor. A failed validation or write leaves assignments
    /// untouched; if presenting the active slot fails after the write, the
    /// previous map is restored and the previous active image repainted.
    pub fn set_wallpapers_batch(
        &self,
        monitor: &str,
        entries: &[(String, String)],
        active_workspace: Option<&str>,
    ) -> Result<Option<SetOutcome>, EngineError> {
        if !crate::assign::valid_monitor(monitor) {
            return Err(EngineError::Assign(
                crate::assign::AssignError::InvalidMonitor(monitor.to_string()),
            ));
        }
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
        let active =
            active_workspace.and_then(|ws| entries.iter().find(|(workspace, _)| workspace == ws));
        let previous_active = active_workspace.and_then(|ws| self.get(monitor, ws));
        let previous_map = locks::lock(&self.assignments).workspaces_for(monitor);
        // Decode the active still before mutating anything persisted, so a
        // corrupt image rejects the batch without a write or a paint.
        if let Some((_, path)) = active {
            if !is_animated(path) && self.still(path).is_none() {
                return Err(EngineError::Decode(decode::DecodeError::Decode {
                    path: path.clone(),
                    detail: "unsupported or corrupt image".into(),
                }));
            }
        }
        // Persist once, then present the single active slot. If presenting
        // fails, restore the previous map and repaint the previous active
        // image (when one existed).
        locks::lock(&self.assignments).set_many(monitor, entries.iter().cloned())?;
        let painted = match active {
            Some((workspace, path)) => match self.present(monitor, Some(workspace), path) {
                Ok(outcome) => Some(outcome),
                Err(e) => {
                    let rollback =
                        locks::lock(&self.assignments).replace_monitor(monitor, previous_map);
                    if let Some(workspace) = active_workspace {
                        if let Some(previous) = previous_active {
                            let _ = self.present(monitor, Some(workspace), &previous);
                        }
                    }
                    if let Err(rollback_err) = rollback {
                        return Err(rollback_err.into());
                    }
                    return Err(e);
                }
            },
            None => None,
        };
        Ok(painted)
    }

    /// Present `path` on `monitor` without persisting (preview path included).
    pub fn present(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
    ) -> Result<SetOutcome, EngineError> {
        self.present_directed(
            monitor,
            workspace,
            path,
            self.effect(),
            transition::Direction::Flat,
        )
    }

    /// Present `path`, with an explicit effect and slide direction (workspace
    /// switches slide forward/backward by workspace order).
    ///
    /// The image is remembered as "shown" even when the transition was cut
    /// short, but the monitor is also marked incomplete: the next repaint for
    /// that target must draw a full frame instead of trusting `shown`.
    pub(crate) fn present_directed(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
        effect: transition::Effect,
        dir: transition::Direction,
    ) -> Result<SetOutcome, EngineError> {
        // Supersede any animation still running for this monitor.
        let token = self.begin_paint(monitor);
        if self.is_stopping() {
            return Err(EngineError::Player(player::PlayerError::Poster(
                "daemon is stopping".into(),
            )));
        }
        let animated = is_animated(path);
        if animated {
            if !self.player.available() {
                return Err(EngineError::Player(player::PlayerError::Missing));
            }
            let already_live = self.player.is_running(monitor)
                && locks::lock(&self.playing)
                    .get(monitor)
                    .map(|p| p == path)
                    .unwrap_or(false);
            // Bridge via the poster frame so the switch animates, then hand off.
            // Skipped when this video is already playing: painting a still over
            // it is what hid the video on a workspace switch back.
            if !already_live {
                if let Some(poster) = self.poster(Path::new(path)) {
                    if self.is_stopping() {
                        return Err(EngineError::Player(player::PlayerError::Poster(
                            "daemon is stopping".into(),
                        )));
                    }
                    self.show_still(monitor, path, &poster, effect, dir, token);
                }
                // `play` stops any running player itself; stopping twice used to
                // scan all of /proc and fork `kill` a second time per video switch.
                if self.is_stopping() {
                    return Err(EngineError::Player(player::PlayerError::Poster(
                        "daemon is stopping".into(),
                    )));
                }
                if let Err(e) = self.player.play(monitor, path) {
                    locks::lock(&self.playing).remove(monitor);
                    return Err(e.into());
                }
                locks::lock(&self.playing).insert(monitor.to_string(), path.to_string());
            }
            locks::lock(&self.shown).insert(monitor.to_string(), path.to_string());
            if let Some(workspace) = workspace.and_then(|ws| ws.parse::<i32>().ok()) {
                locks::lock(&self.shown_ws).insert(monitor.to_string(), workspace);
            }
            // The external player owns the screen for this monitor.
            locks::lock(&self.incomplete).remove(monitor);
            let palette_path = player::ensure_poster(&self.poster_dir, Path::new(path))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| path.to_string());
            Ok(SetOutcome {
                monitor: monitor.to_string(),
                workspace: workspace.unwrap_or("").to_string(),
                path: PathBuf::from(path),
                animated: true,
                palette_path: PathBuf::from(palette_path),
            })
        } else {
            // Leaving a video workspace: stop the player, otherwise it keeps
            // decoding and painting behind (and over) the still frame.
            let was_playing = locks::lock(&self.playing).remove(monitor).is_some();
            if was_playing {
                self.player.stop(monitor);
            }
            let img = self
                .still(path)
                .ok_or_else(|| decode::DecodeError::Decode {
                    path: path.to_string(),
                    detail: "unsupported or corrupt image".into(),
                })?;
            // Record the intent *before* animating: a workspace change emits a
            // burst of events, and the watcher uses `shows()` to avoid aborting
            // an animation that is already heading for this target. The
            // `incomplete` flag below turns that record back into "needs a
            // repaint" if the animation was cut short.
            locks::lock(&self.shown).insert(monitor.to_string(), path.to_string());
            if let Some(workspace) = workspace.and_then(|ws| ws.parse::<i32>().ok()) {
                locks::lock(&self.shown_ws).insert(monitor.to_string(), workspace);
            }
            let complete = self.show_still(monitor, path, &img, effect, dir, token);
            let backpressure = self
                .last_backpressure
                .swap(false, std::sync::atomic::Ordering::SeqCst);
            let mut incomplete = locks::lock(&self.incomplete);
            if complete {
                incomplete.remove(monitor);
            } else {
                incomplete.insert(monitor.to_string());
            }
            if !complete && !self.is_stopping() && self.paint_is_current(monitor, token) {
                let detail = if backpressure {
                    "presentation backpressure: frame was not presented".to_string()
                } else {
                    "presentation failed: frame was not presented".to_string()
                };
                return Err(EngineError::Player(player::PlayerError::Poster(detail)));
            }
            Ok(SetOutcome {
                monitor: monitor.to_string(),
                workspace: workspace.unwrap_or("").to_string(),
                path: PathBuf::from(path),
                animated: false,
                palette_path: PathBuf::from(path),
            })
        }
    }

    /// Draw `img` on `monitor`. Returns whether the final frame reached the
    /// screen (false when a newer paint request cut the animation short).
    fn show_still(
        &self,
        monitor: &str,
        key_path: &str,
        img: &Arc<Decoded>,
        effect: transition::Effect,
        dir: transition::Direction,
        token: PaintToken,
    ) -> bool {
        let renderer = self.renderer();
        match self.show_still_inner(&renderer, monitor, key_path, img, effect, dir, token) {
            Ok(complete) => complete,
            Err(e) => {
                let render_failure = matches!(e, RenderError::Gpu(_) | RenderError::Backend(_));
                if renderer.kind() == RendererKind::Gpu && render_failure {
                    eprintln!(
                        "wallflux: GPU rendering failed ({e}); falling back to CPU rendering"
                    );
                    self.disable_gpu(&e.to_string());
                    let cpu = self.renderer();
                    match self.show_still_inner(&cpu, monitor, key_path, img, effect, dir, token) {
                        Ok(complete) => complete,
                        Err(e) => {
                            eprintln!("wallflux: wallpaper paint failed after CPU fallback: {e}");
                            false
                        }
                    }
                } else {
                    eprintln!("wallflux: wallpaper paint failed: {e}");
                    false
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_still_inner(
        &self,
        renderer: &Arc<dyn FrameRenderer>,
        monitor: &str,
        key_path: &str,
        img: &Arc<Decoded>,
        effect: transition::Effect,
        dir: transition::Direction,
        token: PaintToken,
    ) -> Result<bool, RenderError> {
        // Cover-fit to the known output size; fall back to image size when the
        // compositor is unreachable (degraded/headless).
        let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
        let settings = *locks::lock(&self.transition);
        debug_log(&format!(
            "show_still: {monitor} {w}x{h} effect={:?} dir={:?} easing={:?} duration={}ms renderer={:?}",
            effect, dir, settings.easing, settings.duration_ms, renderer.kind()
        ));
        let mut metrics = AnimationMetrics::default();
        if !self.paint_is_current(monitor, token) {
            debug_log(&format!(
                "show_still: {monitor} superseded before preparation"
            ));
            self.finish_metrics(metrics, settings.duration_ms, true);
            return Ok(false);
        }
        let new_frame = self.frame_for(renderer, monitor, key_path, img, w, h)?;
        // Cut (or first paint) needs a single frame.
        if effect.is_instant() || !self.backend.available() {
            if !self.paint_is_current(monitor, token) {
                debug_log(&format!(
                    "show_still: {monitor} superseded before instant submission"
                ));
                self.finish_metrics(metrics, settings.duration_ms, true);
                return Ok(false);
            }
            // Degraded (no compositor): a multi-frame blend would be pure CPU
            // and allocation churn for a screen that will never see it.
            let clock_start = Instant::now();
            let call_start = Instant::now();
            match self.backend.present_frame(monitor, &new_frame, w, h) {
                Ok(()) => {
                    metrics.add_backend_call(call_start.elapsed());
                    metrics.animation_elapsed = clock_start.elapsed();
                    self.finish_metrics(metrics, settings.duration_ms, false);
                    self.remember_frame(monitor, new_frame);
                    return Ok(true);
                }
                Err(RenderError::Backpressure(msg)) => {
                    metrics.add_backend_call(call_start.elapsed());
                    metrics.animation_elapsed = clock_start.elapsed();
                    debug_log(&format!(
                        "show_still: {monitor} presentation backpressure: {msg}"
                    ));
                    self.last_backpressure
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    self.finish_metrics(metrics, settings.duration_ms, true);
                    return Ok(false);
                }
                Err(e) => return Err(e),
            }
        }
        // Animate from what the monitor already shows, so a slide reveals the
        // new wallpaper over the old one instead of over black.
        let previous = locks::lock(&self.last_frame).get(monitor).cloned();
        let old_frame = match previous {
            Some(frame) if frame.matches_size(w, h) => frame,
            _ => Arc::new(renderer.blank(w, h)?),
        };
        let mut out = renderer.create_target(w, h)?;
        let mut animation =
            renderer.transition(&old_frame, &new_frame, w, h, effect, dir, settings.easing)?;
        // Re-check before the expensive preparation: frame setup above can
        // take time, and a newer request must not pay for stale work either.
        if !self.paint_is_current(monitor, token) {
            debug_log(&format!(
                "show_still: {monitor} superseded before preparation"
            ));
            self.finish_metrics(metrics, settings.duration_ms, true);
            return Ok(false);
        }
        #[cfg(test)]
        {
            let hook = locks::lock(&self.prepare_hook).take();
            if let Some(hook) = hook {
                hook();
            }
        }
        // Build effect-specific buffers before the clock starts, so the first
        // animation frame is not delayed by blur/zoom/circle setup.
        let prep_start = Instant::now();
        animation.prepare()?;
        metrics.preparation_time = prep_start.elapsed();
        if !self.paint_is_current(monitor, token) {
            // Superseded while preparing: abandon before the clock starts, do
            // not render or submit a stale frame, and leave `last_frame` on
            // the frame that is actually on screen.
            debug_log(&format!(
                "show_still: {monitor} superseded during preparation"
            ));
            self.finish_metrics(metrics, settings.duration_ms, true);
            return Ok(false);
        }
        let mut scheduler = pacing::FrameScheduler::new(settings.duration_ms);
        let start = Instant::now();
        let mut final_presented = false;
        loop {
            let elapsed = start.elapsed();
            match scheduler.next(elapsed) {
                pacing::SchedulerStep::Wait(wait) => {
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                }
                pacing::SchedulerStep::Render(frame) => {
                    metrics.skipped_slots += frame.skipped;
                    if !self.paint_is_current(monitor, token) {
                        // A newer paint request is waiting: stop before rendering
                        // another frame and leave the frame that is on screen as
                        // the next transition's source. If this request never
                        // submitted anything, keep the previous frame untouched.
                        metrics.animation_elapsed = start.elapsed();
                        debug_log(&format!(
                            "animation: superseded before rendering frame at progress={:.3}",
                            frame.progress
                        ));
                        if metrics.backend_calls > 0 {
                            self.remember_frame(monitor, Arc::new(out.clone()));
                        }
                        self.finish_metrics(metrics, settings.duration_ms, true);
                        return Ok(false);
                    }
                    let render_start = Instant::now();
                    let elapsed_at_render_start = render_start.saturating_duration_since(start);
                    metrics.note_render_start(elapsed_at_render_start, frame.deadline);
                    animation.render(&mut out, frame.progress)?;
                    metrics.add_render(render_start.elapsed());
                    let call_start = Instant::now();
                    match self.backend.present_frame(monitor, &out, w, h) {
                        Ok(()) => {
                            if frame.final_frame {
                                final_presented = true;
                            }
                        }
                        Err(RenderError::Backpressure(msg)) => {
                            debug_log(&format!(
                                "animation: {monitor} dropped frame at progress={:.3}: {msg}",
                                frame.progress
                            ));
                            if frame.final_frame {
                                self.last_backpressure
                                    .store(true, std::sync::atomic::Ordering::SeqCst);
                                metrics.add_backend_call(call_start.elapsed());
                                break;
                            }
                        }
                        Err(e) => {
                            metrics.add_backend_call(call_start.elapsed());
                            return Err(e);
                        }
                    }
                    metrics.add_backend_call(call_start.elapsed());
                    if frame.final_frame {
                        break;
                    }
                }
                pacing::SchedulerStep::Done => break,
            }
        }
        metrics.animation_elapsed = start.elapsed();
        if !final_presented {
            self.finish_metrics(metrics, settings.duration_ms, true);
            return Ok(false);
        }
        self.finish_metrics(metrics, settings.duration_ms, false);
        self.remember_frame(monitor, new_frame);
        Ok(true)
    }

    /// Cover-fitted frame for `(monitor, path, size)`, from the cache when the
    /// file's content has not changed.
    fn frame_for(
        &self,
        renderer: &Arc<dyn FrameRenderer>,
        monitor: &str,
        path: &str,
        img: &Arc<Decoded>,
        w: u32,
        h: u32,
    ) -> Result<Arc<Frame>, RenderError> {
        // Keyed by the wallpaper path, not by the `Arc` address of the decoded
        // image: a freed image's address can be reused by the next allocation,
        // and the cache would then serve the previous wallpaper's frame.
        let key = FrameKey::new(monitor, path, w, h);
        if let Some(frame) = locks::lock(&self.frame_cache).get(&key) {
            return Ok(frame);
        }
        let frame = Arc::new(renderer.cover_fit(img, w, h)?);
        locks::lock(&self.frame_cache).insert(key, Arc::clone(&frame));
        Ok(frame)
    }

    /// Record the frame a monitor is showing (transition source next time).
    /// Record what is already on screen without painting it.
    ///
    /// Used at startup: the compositor keeps the previous session's wallpaper, so
    /// the first workspace switch must animate *from* it (and in the right
    /// direction) instead of starting from `Flat`.
    pub fn seed_shown(&self, monitor: &str, workspace: i32, path: &str) {
        locks::lock(&self.shown).insert(monitor.to_string(), path.to_string());
        locks::lock(&self.shown_ws).insert(monitor.to_string(), workspace);
        locks::lock(&self.incomplete).remove(monitor);
        // Also seed the frame: without it the first switch after a restart
        // animates from black, even though the compositor is still showing the
        // previous session's wallpaper. One decode at startup buys a correct
        // first transition.
        if !is_animated(path) {
            if let Some(img) = self.still(path) {
                let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
                let renderer = self.renderer();
                if let Ok(frame) = self.frame_for(&renderer, monitor, path, &img, w, h) {
                    self.remember_frame(monitor, frame);
                }
            }
        }
    }

    /// Number of cover-fitted frames currently cached (test/diagnostic).
    #[cfg(test)]
    pub(crate) fn frame_cache_len(&self) -> usize {
        locks::lock(&self.frame_cache).len()
    }

    /// Cut-paint a still in one frame, for tests that only care about the frame
    /// cache (no animation pacing).
    #[cfg(test)]
    fn show_still_cut_for_test(&self, monitor: &str, path: &str) {
        if let Some(img) = self.still(path) {
            let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
            let renderer = self.renderer();
            let _ = self.frame_for(&renderer, monitor, path, &img, w, h);
        }
    }

    fn remember_frame(&self, monitor: &str, frame: Arc<Frame>) {
        let mut map = locks::lock(&self.last_frame);
        if map.len() > 16 {
            map.clear();
        }
        map.insert(monitor.to_string(), frame);
    }

    pub fn get(&self, monitor: &str, workspace: &str) -> Option<String> {
        locks::lock(&self.assignments)
            .get(monitor, workspace)
            .map(str::to_string)
    }

    pub fn workspaces_for(&self, monitor: &str) -> std::collections::BTreeMap<String, String> {
        locks::lock(&self.assignments).workspaces_for(monitor)
    }

    pub fn monitors(&self) -> Vec<String> {
        locks::lock(&self.assignments).monitors()
    }
    /// Image the color engine should read for `path`: the file itself, or the
    /// cached poster frame of an animated wallpaper.
    pub fn palette_input(&self, path: &str) -> PathBuf {
        match palette_source_for(path) {
            PaletteSource::Still(p) => p,
            PaletteSource::PosterNeeded(p) => crate::player::poster_path(&self.poster_dir, &p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::NullPlayer;

    fn engine() -> (Engine, Arc<NullBackend>) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("wf-eng-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(NullBackend::default());
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer {
                present: true,
                ..Default::default()
            }),
            backend.clone(),
        )
        .unwrap();
        eng.set_effect(transition::Effect::Cut); // keep tests fast
        (eng, backend)
    }

    fn png(path: &Path, rgb: [u8; 3]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
        img.save(path).unwrap();
    }

    /// Startup seeding must complete and record a frame: an earlier version
    /// locked the frame cache twice in one call and deadlocked the daemon
    /// before it could open its socket.
    #[test]
    fn seed_shown_records_the_frame() {
        let (eng, _) = engine();
        let dir = std::env::temp_dir().join(format!("wf-seed-{}", std::process::id()));
        let p = dir.join("seed.png");
        png(&p, [10, 20, 30]);
        eng.seed_shown("DP-1", 3, &p.to_string_lossy());
        assert_eq!(eng.get("DP-1", "3"), None, "seeding must not assign");
        assert!(
            eng.frame_cache_len() >= 1,
            "the shown frame was not recorded"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Visiting many workspaces must not grow the daemon without bound: every
    /// distinct wallpaper used to add a decoded source (~6 MB) and a fitted
    /// frame (~8 MB) to maps that were never trimmed.
    #[test]
    fn caches_stay_bounded_after_many_workspaces() {
        let (eng, _) = engine();
        let dir = std::env::temp_dir().join(format!("wf-bound-{}", std::process::id()));
        for i in 0..20u8 {
            let p = dir.join(format!("w{i}.png"));
            png(&p, [i * 10, 40, 200 - i]);
            eng.set_wallpaper("DP-1", &(i.to_string()), &p.to_string_lossy())
                .unwrap();
            eng.show_still_cut_for_test("DP-1", &p.to_string_lossy());
        }
        assert!(
            eng.preloaded_count() <= PRELOADED_CAP,
            "preloaded grew to {}",
            eng.preloaded_count()
        );
        assert!(
            eng.frame_cache_len() <= FRAME_CACHE_CAP,
            "frame cache grew to {}",
            eng.frame_cache_len()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A freed decoded image's address must never make the frame cache serve the
    /// previous wallpaper (the key used to be the `Arc` pointer).
    #[test]
    fn frame_cache_does_not_alias_two_wallpapers() {
        let (eng, backend) = engine();
        let dir = std::env::temp_dir().join(format!("wf-alias-{}", std::process::id()));
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [255, 0, 0]);
        png(&b, [0, 0, 255]);
        eng.present("DP-1", None, &a.to_string_lossy()).unwrap();
        eng.present("DP-1", None, &b.to_string_lossy()).unwrap();
        let (_, _, frame) = backend.last("DP-1").unwrap();
        // Blue wallpaper, blue pixels.
        // Blue pixels are B,G,R,A = (255,0,0,255) in the engine's frame order.
        assert!(frame[0] > 200 && frame[2] < 32, "wrong frame: {frame:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A scheduler decision is not a rendered or submitted frame; only actual
    /// renderer and backend invocations update the engine metrics.
    #[test]
    fn animation_metrics_measure_lateness_at_render_start_and_separate_timings() {
        let mut metrics = AnimationMetrics::default();
        assert_eq!(
            metrics.note_render_start(Duration::from_millis(20), Duration::from_millis(16)),
            Duration::from_millis(4)
        );
        assert_eq!(metrics.late_frame_starts, 1);
        assert_eq!(metrics.max_start_lateness, Duration::from_millis(4));
        // Exactly at the deadline and within the 1 ms tolerance are not late.
        assert_eq!(
            metrics.note_render_start(Duration::from_millis(100), Duration::from_millis(100)),
            Duration::ZERO
        );
        assert_eq!(
            metrics.note_render_start(Duration::from_millis(10), Duration::from_millis(9)),
            Duration::from_millis(1)
        );
        assert_eq!(metrics.late_frame_starts, 1);
        assert_eq!(metrics.max_start_lateness, Duration::from_millis(4));

        metrics.add_render(Duration::from_millis(2));
        assert_eq!(metrics.rendered_frames, 1);
        assert_eq!(metrics.render_time, Duration::from_millis(2));
        assert_eq!(metrics.backend_calls, 0, "render is not a backend call");
        metrics.add_backend_call(Duration::from_millis(5));
        assert_eq!(metrics.rendered_frames, 1);
        assert_eq!(metrics.backend_calls, 1);
        assert_eq!(metrics.backend_call_time, Duration::from_millis(5));
        assert_eq!(metrics.render_time, Duration::from_millis(2));

        metrics.preparation_time = Duration::from_millis(3);
        metrics.animation_elapsed = Duration::from_millis(10);
        assert_eq!(
            metrics.total_preparation_and_animation(),
            Duration::from_millis(13)
        );
    }

    /// A request superseded before preparation starts does no effect work and
    /// submits no frame, preserving the previous on-screen source.
    #[test]
    fn a_token_invalidated_before_preparation_submits_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Counting(AtomicUsize);
        impl SurfaceBackend for Counting {
            fn name(&self) -> &'static str {
                "counting"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, _frame: &[u8], _w: u32, _h: u32) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-stale-pre-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(Counting::default());
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer::default()),
            backend.clone(),
        )
        .unwrap();
        let old = dir.join("old.png");
        let new = dir.join("new.png");
        png(&old, [10, 20, 30]);
        png(&new, [200, 40, 40]);
        eng.set_effect(transition::Effect::Cut);
        eng.present("DP-1", None, &old.to_string_lossy()).unwrap();
        let before = backend.0.load(Ordering::SeqCst);
        let old_frame = locks::lock(&eng.last_frame).get("DP-1").cloned().unwrap();

        eng.set_effect(transition::Effect::Slide);
        let img = eng.still(&new.to_string_lossy()).expect("decoded");
        let token = eng.begin_paint("DP-1");
        eng.request_repaint_for("DP-1");
        let complete = eng.show_still(
            "DP-1",
            &new.to_string_lossy(),
            &img,
            transition::Effect::Slide,
            transition::Direction::Flat,
            token,
        );
        assert!(!complete, "stale paint must report cancellation");
        assert_eq!(
            backend.0.load(Ordering::SeqCst),
            before,
            "stale paint reached the backend"
        );
        let after = locks::lock(&eng.last_frame).get("DP-1").cloned().unwrap();
        assert_eq!(*after, *old_frame, "last_frame changed on stale paint");
        let metrics = eng.last_animation_metrics().unwrap();
        assert!(metrics.cancelled);
        assert_eq!(metrics.rendered_frames, 0);
        assert_eq!(metrics.backend_calls, 0);
        assert_eq!(metrics.skipped_slots, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request superseded while preparation runs must abort before the clock
    /// starts: no stale frame reaches the backend, `last_frame` stays on the
    /// previously displayed frame, and incomplete/repaint state retries the
    /// target.
    #[test]
    fn a_request_during_preparation_aborts_before_any_frame_is_submitted() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        #[derive(Default)]
        struct CaptureBackend {
            calls: AtomicUsize,
            frames: Mutex<Vec<Vec<u8>>>,
        }
        impl SurfaceBackend for CaptureBackend {
            fn name(&self) -> &'static str {
                "capture"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, frame: &[u8], _w: u32, _h: u32) {
                self.calls.fetch_add(1, Ordering::SeqCst);
                locks::lock(&self.frames).push(frame.to_vec());
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-stale-prep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(CaptureBackend::default());
        let eng = Arc::new(
            Engine::open(
                &dir,
                dir.join("posters"),
                Arc::new(NullPlayer::default()),
                backend.clone(),
            )
            .unwrap(),
        );
        let old = dir.join("old.png");
        let new = dir.join("new.png");
        png(&old, [10, 20, 30]);
        png(&new, [40, 40, 200]);

        eng.set_effect(transition::Effect::Cut);
        eng.set_wallpaper("DP-1", "1", &old.to_string_lossy())
            .unwrap();
        let old_frame = locks::lock(&eng.last_frame).get("DP-1").cloned().unwrap();
        backend.calls.store(0, Ordering::SeqCst);
        locks::lock(&backend.frames).clear();

        eng.set_effect(transition::Effect::Blur);
        eng.set_transition_ms(50);
        let eng_for_hook = Arc::clone(&eng);
        eng.set_prepare_hook(move || {
            eng_for_hook.request_repaint_for("DP-1");
        });
        eng.set_wallpaper("DP-1", "2", &new.to_string_lossy())
            .unwrap();

        assert_eq!(
            backend.calls.load(Ordering::SeqCst),
            0,
            "a stale first frame reached the backend"
        );
        let metrics = eng.last_animation_metrics().unwrap();
        assert!(metrics.cancelled);
        assert_eq!(metrics.rendered_frames, 0);
        assert_eq!(metrics.backend_calls, 0);
        assert_eq!(metrics.skipped_slots, 0);
        let after = locks::lock(&eng.last_frame).get("DP-1").cloned().unwrap();
        assert_eq!(
            *after, *old_frame,
            "last_frame was replaced by an uninitialized or obsolete frame"
        );
        assert!(
            locks::lock(&eng.incomplete).contains("DP-1"),
            "cancelled paint must be marked incomplete"
        );
        assert!(
            locks::lock(&backend.frames).is_empty(),
            "a stale frame was submitted after cancellation during preparation"
        );

        // Incomplete forces the next event-driven pass to repaint even though
        // `shown` already names the target.
        let painted = eng.repaint_active(&[("DP-1".into(), 2)], None);
        assert_eq!(painted, vec![("DP-1".to_string(), 2)]);
        assert!(!locks::lock(&eng.incomplete).contains("DP-1"));
        assert!(backend.calls.load(Ordering::SeqCst) > 0);
        let last = locks::lock(&backend.frames).last().cloned().unwrap();
        assert_eq!(&last[0..4], &[200, 40, 40, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A newer paint request must cancel a running animation. Without this, two
    /// workspace switches in quick succession queue behind each other's 200 ms
    /// animation and the second one appears ~200 ms late.
    #[test]
    fn newer_request_cancels_the_animation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// Backend that counts frames and signals when the animation started.
        struct CountingBackend {
            frames: AtomicUsize,
            started: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        impl SurfaceBackend for CountingBackend {
            fn name(&self) -> &'static str {
                "counting"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, _frame: &[u8], _w: u32, _h: u32) {
                let n = self.frames.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    if let Some(tx) = locks::lock(&self.started).take() {
                        let _ = tx.send(());
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(CountingBackend {
            frames: AtomicUsize::new(0),
            started: std::sync::Mutex::new(None),
        });
        let eng = Arc::new(
            Engine::open(
                &dir,
                dir.join("posters"),
                Arc::new(NullPlayer::default()),
                backend.clone(),
            )
            .unwrap(),
        );
        eng.set_effect(transition::Effect::Slide);
        // Long enough that a full run is unmistakable, short enough for a test.
        eng.set_transition_ms(1200);
        let img = dir.join("a.png");
        png(&img, [200, 40, 40]);

        let (tx, rx) = std::sync::mpsc::channel();
        *locks::lock(&backend.started) = Some(tx);
        let worker = {
            let eng = Arc::clone(&eng);
            std::thread::spawn(move || {
                eng.set_wallpaper("DP-1", "1", &img.to_string_lossy())
                    .unwrap();
            })
        };
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("animation must start");
        // Supersede it while it runs.
        eng.request_repaint();
        worker.join().unwrap();

        let painted = backend.frames.load(Ordering::SeqCst);
        let full = transition::frame_count(1200);
        assert!(
            painted < full / 2,
            "expected the animation to be cut short, painted {painted} of {full} frames"
        );
        assert!(painted >= 1, "at least one frame must have been shown");
        let metrics = eng.last_animation_metrics().unwrap();
        assert!(metrics.cancelled);
        assert_eq!(
            metrics.rendered_frames, painted as u32,
            "a cancelled scheduler decision was counted as rendered"
        );
        assert_eq!(metrics.backend_calls, painted as u32);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A video assignment must survive a repaint for its own workspace (no
    /// poster frame painted over the running player) and must stop the player
    /// when the monitor moves to a still wallpaper.
    #[test]
    fn animated_wallpaper_is_not_painted_over_and_stops_on_still() {
        let dir = std::env::temp_dir().join(format!("wf-video-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let player = Arc::new(NullPlayer {
            present: true,
            ..Default::default()
        });
        let backend = Arc::new(NullBackend::default());
        let eng = Engine::open(&dir, dir.join("posters"), player.clone(), backend.clone()).unwrap();
        eng.set_effect(transition::Effect::Cut);

        let video = dir.join("clip.mp4");
        std::fs::write(&video, b"not a real video").unwrap();
        let still = dir.join("st.png");
        png(&still, [10, 20, 30]);

        let vpath = video.to_string_lossy().into_owned();
        eng.set_wallpaper("DP-1", "10", &vpath).unwrap();
        assert!(
            eng.shows("DP-1", 10),
            "video target workspace must be recorded as shown"
        );
        let plays_after_set = player
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, p)| *p == vpath)
            .count();
        assert_eq!(plays_after_set, 1, "the player must start once");

        // Repainting the same video workspace must not paint a frame (a poster
        // over the video) and must not restart the player.
        locks::lock(&backend.frames).clear();
        eng.apply_current_known(&[("DP-1".to_string(), 10)]);
        let frames = locks::lock(&backend.frames).get("DP-1").cloned();
        assert!(
            frames.is_none(),
            "no still frame may be painted while the video runs"
        );
        assert_eq!(
            player
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| *p == vpath)
                .count(),
            1,
            "the player must not be restarted for the same video"
        );

        // Switching to a still wallpaper stops it.
        eng.set_wallpaper("DP-1", "11", &still.to_string_lossy())
            .unwrap();
        eng.apply_current_known(&[("DP-1".to_string(), 11)]);
        assert!(
            !locks::lock(&eng.playing).contains_key("DP-1"),
            "the player must be released when leaving the video workspace"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_and_show_still() {
        let (eng, backend) = engine();
        let dir = eng.assignments_dir();
        let img = dir.join("a.png");
        png(&img, [9, 9, 9]);
        let out = eng
            .set_wallpaper("DP-1", "1", &img.to_string_lossy())
            .unwrap();
        assert!(!out.animated);
        assert_eq!(
            eng.get("DP-1", "1"),
            Some(img.to_string_lossy().into_owned())
        );
        let last = backend.last("DP-1").expect("frame shown");
        assert_eq!((last.0, last.1), (16, 16));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preload_counts_stills() {
        let (eng, _) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [1, 2, 3]);
        png(&b, [4, 5, 6]);
        eng.set_effect(transition::Effect::Cut);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
            .unwrap();
        // Already cached via set; preload finds both.
        assert_eq!(eng.preload_all(2), 2);
        assert_eq!(eng.preloaded_count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A removed output must not keep per-monitor state: re-adding the same
    /// connector name would otherwise reuse `shown` and skip the first paint.
    #[test]
    fn hotplug_retain_forgets_removed_outputs() {
        let (eng, _backend) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [1, 2, 3]);
        png(&b, [4, 5, 6]);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-2", "1", &b.to_string_lossy())
            .unwrap();
        assert_eq!(eng.frame_cache_len(), 2);

        eng.retain_monitors(&["DP-1".to_string()]);
        assert_eq!(eng.frame_cache_len(), 1, "removed output kept its frame");
        // Repainting DP-2 after it is re-added must paint, not skip.
        let changed = eng.apply_current_known(&[("DP-2".to_string(), 1)]);
        assert_eq!(changed, vec![("DP-2".to_string(), 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The same image assigned to many workspaces must be decoded once: the
    /// preload used to spend its whole four-image budget on duplicates.
    #[test]
    fn preload_does_not_decode_one_image_many_times() {
        let (eng, _) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("same.png");
        png(&a, [7, 8, 9]);
        for ws in 1..=4 {
            eng.set_wallpaper("DP-1", &ws.to_string(), &a.to_string_lossy())
                .unwrap();
        }
        assert_eq!(eng.preload_all(4), 1, "duplicate paths were decoded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Replacing an image in place must repaint the new pixels: the caches used
    /// to key on the path alone and keep serving the old content.
    #[test]
    fn replaced_file_content_is_redecoded() {
        let (eng, backend) = engine();
        let dir = eng.assignments_dir();
        let p = dir.join("hero.png");
        png(&p, [255, 0, 0]);
        eng.present("DP-1", None, &p.to_string_lossy()).unwrap();
        let first = backend.last("DP-1").unwrap().2;
        // Red is B,G,R,A = (0,0,255,255) in the engine's compositor order.
        assert_eq!(&first[0..4], &[0, 0, 255, 255]);

        png(&p, [0, 0, 255]);
        eng.present("DP-1", None, &p.to_string_lossy()).unwrap();
        let second = backend.last("DP-1").unwrap().2;
        assert_eq!(&second[0..4], &[255, 0, 0, 255], "stale cached pixels");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A missing file must not be assigned: the workspace would keep failing to
    /// paint until someone edited the TOML by hand.
    #[test]
    fn a_failed_present_does_not_persist_the_assignment() {
        let (eng, _) = engine();
        let dir = eng.assignments_dir();
        assert!(eng
            .set_wallpaper("DP-1", "1", "/nonexistent/typo.png")
            .is_err());
        assert_eq!(eng.get("DP-1", "1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A transition cut short by a newer request must not count as applied: the
    /// screen holds a partial blend, so the next repaint for the same target has
    /// to draw a complete frame instead of being skipped as "already shown".
    #[test]
    fn an_interrupted_transition_is_repainted() {
        use std::sync::Arc;

        #[derive(Default)]
        struct Recording {
            shown: std::sync::Mutex<Vec<Vec<u8>>>,
            started: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        }
        impl SurfaceBackend for Recording {
            fn name(&self) -> &'static str {
                "recording"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, frame: &[u8], _w: u32, _h: u32) {
                let mut shown = locks::lock(&self.shown);
                let n = shown.len();
                shown.push(frame.to_vec());
                drop(shown);
                if n == 0 {
                    if let Some(tx) = locks::lock(&self.started).take() {
                        let _ = tx.send(());
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(Recording::default());
        let eng = Arc::new(
            Engine::open(
                &dir,
                dir.join("posters"),
                Arc::new(NullPlayer::default()),
                backend.clone(),
            )
            .unwrap(),
        );
        eng.set_effect(transition::Effect::Slide);
        eng.set_transition_ms(1200);
        let img = dir.join("a.png");
        png(&img, [200, 40, 40]);

        let (tx, rx) = std::sync::mpsc::channel();
        *locks::lock(&backend.started) = Some(tx);
        let worker = {
            let eng = Arc::clone(&eng);
            let path = img.to_string_lossy().into_owned();
            std::thread::spawn(move || {
                eng.set_wallpaper("DP-1", "1", &path).unwrap();
            })
        };
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("animation must start");
        eng.request_repaint();
        worker.join().unwrap();
        let painted = locks::lock(&backend.shown).len();
        assert!(painted < transition::frame_count(1200), "not cut short");

        // The daemon's next pass (a queued event, or a re-assert) must paint.
        let changed = eng.repaint_active(&[("DP-1".into(), 1)], Some(transition::Effect::Cut));
        assert_eq!(
            changed,
            vec![("DP-1".to_string(), 1)],
            "repaint was skipped"
        );
        let last = locks::lock(&backend.shown).last().cloned().unwrap();
        assert_eq!(&last[0..4], &[40, 40, 200, 255], "partial frame left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A workspace switch uses the configured transition, like an explicit set.
    /// What it must not do is paint twice: a client that re-applies the same
    /// image through `set` used to replay the animation after the swap.
    #[test]
    fn a_workspace_switch_uses_the_configured_transition_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counter(AtomicUsize);
        impl SurfaceBackend for Counter {
            fn name(&self) -> &'static str {
                "counter"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, _frame: &[u8], _width: u32, _height: u32) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(Counter(AtomicUsize::new(0)));
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer {
                present: true,
                ..Default::default()
            }),
            backend.clone(),
        )
        .unwrap();
        eng.set_effect(transition::Effect::Slide);
        eng.set_transition_ms(1200);
        let a = dir.join("ws1.png");
        let b = dir.join("ws2.png");
        png(&a, [200, 30, 30]);
        png(&b, [30, 30, 200]);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
            .unwrap();
        let explicit = backend.0.load(Ordering::SeqCst);
        assert!(
            explicit > 2,
            "an explicit set must still animate with the configured transition"
        );

        // Workspace 2 was the last one set; switching to 1 is event-driven.
        let before = backend.0.load(Ordering::SeqCst);
        let painted = eng.apply_current_known(&[("DP-1".into(), 1)]);
        assert_eq!(painted, vec![("DP-1".to_string(), 1)]);
        assert!(
            backend.0.load(Ordering::SeqCst) - before > 1,
            "a switch animates with the configured transition"
        );

        // A second pass for the same workspace is a no-op: that is what a client
        // re-applying the palette used to turn into an extra slide.
        let before = backend.0.load(Ordering::SeqCst);
        assert!(eng.apply_current_known(&[("DP-1".into(), 1)]).is_empty());
        assert_eq!(backend.0.load(Ordering::SeqCst), before);

        // `transition = none` snaps: one frame, no animation.
        eng.set_effect(transition::Effect::Cut);
        let before = backend.0.load(Ordering::SeqCst);
        eng.apply_current_known(&[("DP-1".into(), 2)]);
        assert_eq!(
            backend.0.load(Ordering::SeqCst) - before,
            1,
            "transition = none must cut"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_current_paints_active_workspace_mapping() {
        let (eng, backend) = engine();
        let dir = eng.assignments_dir();
        let a = dir.join("ws1.png");
        let b = dir.join("ws2.png");
        png(&a, [200, 30, 30]);
        png(&b, [30, 200, 30]);
        eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
            .unwrap();
        eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
            .unwrap();

        // Workspace 1 is active: the repaint must paint ws1's image.
        eng.apply_current_known(&[("DP-1".into(), 1)]);
        let frame = backend.last("DP-1").expect("painted");
        assert_eq!(&frame.2[0..3], &[30, 30, 200]);

        // Switching to workspace 2 repaints with ws2's image.
        eng.apply_current_known(&[("DP-1".into(), 2)]);
        let frame = backend.last("DP-1").expect("painted");
        assert_eq!(&frame.2[0..3], &[30, 200, 30]);

        // An unmapped workspace keeps the current image (no guessing).
        eng.apply_current_known(&[("DP-1".into(), 9)]);
        let frame = backend.last("DP-1").expect("painted");
        assert_eq!(&frame.2[0..3], &[30, 200, 30]);

        // Unknown monitor is a no-op, never a panic.
        eng.apply_current_known(&[("HDMI-9".into(), 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_paint_on_one_monitor_does_not_cancel_another() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct PerMonitor {
            frames: Mutex<HashMap<String, usize>>,
            started: Mutex<Option<std::sync::mpsc::Sender<String>>>,
        }
        impl SurfaceBackend for PerMonitor {
            fn name(&self) -> &'static str {
                "per-monitor"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, monitor: &str, _frame: &[u8], _w: u32, _h: u32) {
                let first = {
                    let mut frames = locks::lock(&self.frames);
                    let count = frames.entry(monitor.to_string()).or_default();
                    *count += 1;
                    *count == 1
                };
                if first {
                    if let Some(tx) = locks::lock(&self.started).take() {
                        let _ = tx.send(monitor.to_string());
                    }
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-multi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(PerMonitor::default());
        let eng = Arc::new(
            Engine::open(
                &dir,
                dir.join("posters"),
                Arc::new(NullPlayer::default()),
                backend.clone(),
            )
            .unwrap(),
        );
        eng.set_effect(transition::Effect::Slide);
        eng.set_transition_ms(400);
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [200, 40, 40]);
        png(&b, [40, 40, 200]);
        let full = transition::frame_count(400);

        // A repaint request for another output must not supersede DP-1.
        let (tx, rx) = std::sync::mpsc::channel();
        *locks::lock(&backend.started) = Some(tx);
        let worker = {
            let eng = Arc::clone(&eng);
            let path = a.to_string_lossy().into_owned();
            std::thread::spawn(move || {
                eng.set_wallpaper("DP-1", "1", &path).unwrap();
            })
        };
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "DP-1"
        );
        eng.request_repaint_for("DP-2");
        worker.join().unwrap();
        assert_eq!(
            locks::lock(&backend.frames).get("DP-1").copied(),
            Some(full),
            "a request for DP-2 cut DP-1's transition short"
        );

        // Starting a real paint on DP-2 must also leave DP-1 alone.
        locks::lock(&backend.frames).clear();
        let (tx, rx) = std::sync::mpsc::channel();
        *locks::lock(&backend.started) = Some(tx);
        let worker = {
            let eng = Arc::clone(&eng);
            let path = a.to_string_lossy().into_owned();
            std::thread::spawn(move || {
                eng.set_wallpaper("DP-1", "2", &path).unwrap();
            })
        };
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(),
            "DP-1"
        );
        eng.present("DP-2", None, &b.to_string_lossy()).unwrap();
        worker.join().unwrap();
        let frames = locks::lock(&backend.frames);
        assert_eq!(frames.get("DP-1").copied(), Some(full));
        assert_eq!(frames.get("DP-2").copied(), Some(full));
        drop(frames);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_effect_finishes_on_the_incoming_frame() {
        use std::sync::Mutex;

        #[derive(Default)]
        struct LastFrame(Mutex<Option<(u32, u32, Vec<u8>)>>);
        impl SurfaceBackend for LastFrame {
            fn name(&self) -> &'static str {
                "last-frame"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, frame: &[u8], w: u32, h: u32) {
                *locks::lock(&self.0) = Some((w, h, frame.to_vec()));
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-effects-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(LastFrame::default());
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer::default()),
            backend.clone(),
        )
        .unwrap();
        eng.set_transition_ms(50);
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [200, 40, 40]);
        png(&b, [40, 40, 200]);
        for effect in [
            transition::Effect::Slide,
            transition::Effect::Fade,
            transition::Effect::Zoom,
            transition::Effect::Blur,
            transition::Effect::Wipe,
            transition::Effect::Circle,
            transition::Effect::Split,
        ] {
            eng.set_effect(effect);
            eng.present("DP-1", None, &a.to_string_lossy()).unwrap();
            eng.present("DP-1", None, &b.to_string_lossy()).unwrap();
            let (_, _, frame) = locks::lock(&backend.0).clone().expect("frame shown");
            assert_eq!(
                &frame[0..4],
                &[200, 40, 40, 255],
                "{effect:?} did not finish on the incoming frame"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_animation_that_misses_deadlines_skips_frames_and_ends_on_the_incoming_frame() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;

        /// Backend that spends longer than a 60 Hz frame interval on each
        /// presentation, forcing the scheduler to drop intermediate samples.
        struct SlowBackend {
            frames: AtomicUsize,
            last: Mutex<Option<(u32, u32, Vec<u8>)>>,
        }
        impl SurfaceBackend for SlowBackend {
            fn name(&self) -> &'static str {
                "slow"
            }
            fn available(&self) -> bool {
                true
            }
            fn show(&self, _monitor: &str, frame: &[u8], w: u32, h: u32) {
                *locks::lock(&self.last) = Some((w, h, frame.to_vec()));
                self.frames.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        }

        let dir = std::env::temp_dir().join(format!("wf-slow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let backend = Arc::new(SlowBackend {
            frames: AtomicUsize::new(0),
            last: Mutex::new(None),
        });
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer::default()),
            backend.clone(),
        )
        .unwrap();
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        png(&a, [200, 40, 40]);
        png(&b, [40, 40, 200]);
        // Cache both frames and leave `a` on screen as the transition source.
        eng.set_effect(transition::Effect::Cut);
        eng.present("DP-1", None, &b.to_string_lossy()).unwrap();
        eng.present("DP-1", None, &a.to_string_lossy()).unwrap();
        backend.frames.store(0, Ordering::SeqCst);

        eng.set_effect(transition::Effect::Slide);
        eng.set_transition_ms(200);
        eng.present("DP-1", None, &b.to_string_lossy()).unwrap();

        let shown = backend.frames.load(Ordering::SeqCst);
        assert!(
            shown >= 2 && shown < transition::frame_count(200),
            "slow rendering must skip intermediate samples, showed {shown}"
        );
        let (_, _, frame) = locks::lock(&backend.last).clone().expect("final frame");
        assert_eq!(
            &frame[0..4],
            &[200, 40, 40, 255],
            "the final frame must be the exact incoming wallpaper"
        );
        let metrics = eng.last_animation_metrics().unwrap();
        assert!(!metrics.cancelled);
        assert_eq!(metrics.rendered_frames, shown as u32);
        assert_eq!(metrics.backend_calls, shown as u32);
        assert_eq!(
            metrics.skipped_slots,
            transition::frame_count(200) as u32 - shown as u32,
            "skipped slots must match the nominal count not rendered"
        );
        assert!(metrics.late_frame_starts >= 1);
        assert!(metrics.max_start_lateness > Duration::from_millis(1));
        assert!(metrics.render_time > Duration::ZERO);
        assert!(
            metrics.backend_call_time > metrics.render_time,
            "render and backend timings must stay distinct"
        );
        assert_eq!(
            metrics.total_preparation_and_animation(),
            metrics.preparation_time + metrics.animation_elapsed
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_assigns_all_and_paints_only_the_active_workspace() {
        let (eng, backend) = engine();
        let dir = std::env::temp_dir().join(format!("wf-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        let c = dir.join("c.png");
        png(&a, [200, 40, 40]);
        png(&b, [40, 200, 40]);
        png(&c, [40, 40, 200]);
        let entries = vec![
            ("1".to_string(), a.to_string_lossy().into_owned()),
            ("2".to_string(), b.to_string_lossy().into_owned()),
            ("3".to_string(), c.to_string_lossy().into_owned()),
        ];
        let painted = eng
            .set_wallpapers_batch("DP-1", &entries, Some("2"))
            .unwrap()
            .expect("active workspace was painted");
        assert_eq!(painted.workspace, "2");
        for (ws, path) in &entries {
            assert_eq!(eng.get("DP-1", ws).as_deref(), Some(path.as_str()));
        }
        assert!(eng.shows("DP-1", 2));
        assert!(!eng.shows("DP-1", 1));
        assert!(!eng.shows("DP-1", 3));
        let (_, _, frame) = backend.last("DP-1").expect("active frame");
        assert_eq!(&frame[0..4], &[40, 200, 40, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_rejects_invalid_entries_without_mutating_assignments() {
        let (eng, _) = engine();
        let dir = std::env::temp_dir().join(format!("wf-batchbad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ok = dir.join("ok.png");
        let bad = dir.join("bad.png");
        png(&ok, [1, 2, 3]);
        std::fs::write(&bad, b"not an image").unwrap();
        let first = vec![("1".to_string(), ok.to_string_lossy().into_owned())];
        eng.set_wallpapers_batch("DP-1", &first, None).unwrap();
        let bad_batch = vec![
            ("1".to_string(), ok.to_string_lossy().into_owned()),
            ("2".to_string(), bad.to_string_lossy().into_owned()),
        ];
        assert!(eng.set_wallpapers_batch("DP-1", &bad_batch, None).is_err());
        assert_eq!(
            eng.get("DP-1", "1"),
            Some(ok.to_string_lossy().into_owned())
        );
        assert_eq!(eng.get("DP-1", "2"), None);
        let dup = vec![
            ("1".to_string(), ok.to_string_lossy().into_owned()),
            ("1".to_string(), ok.to_string_lossy().into_owned()),
        ];
        assert!(eng.set_wallpapers_batch("DP-1", &dup, None).is_err());
        let missing = vec![(
            "1".to_string(),
            dir.join("missing.png").to_string_lossy().into_owned(),
        )];
        assert!(eng.set_wallpapers_batch("DP-1", &missing, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_without_active_entry_does_not_paint() {
        let (eng, backend) = engine();
        let dir = std::env::temp_dir().join(format!("wf-batchoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = dir.join("a.png");
        png(&a, [9, 8, 7]);
        let entries = vec![("2".to_string(), a.to_string_lossy().into_owned())];
        let painted = eng
            .set_wallpapers_batch("DP-1", &entries, Some("1"))
            .unwrap();
        assert!(painted.is_none());
        assert_eq!(eng.get("DP-1", "2"), Some(a.to_string_lossy().into_owned()));
        assert!(backend.last("DP-1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn animated_without_player_errors() {
        let dir = std::env::temp_dir().join(format!("wf-eng-np-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let eng = Engine::open(
            &dir,
            dir.join("posters"),
            Arc::new(NullPlayer::default()), // present=false
            Arc::new(NullBackend::default()),
        )
        .unwrap();
        let err = eng.set_wallpaper("DP-1", "1", "/v/clip.mp4").unwrap_err();
        assert!(matches!(err, EngineError::Player(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

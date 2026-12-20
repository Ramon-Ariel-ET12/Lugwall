//! Lugwall wallpaper engine.
//!
//! This crate owns everything about placing pixels on a screen: per-monitor and
//! per-workspace assignments, still-image decoding and preloading, concurrent
//! transition lifecycles, animated playback through an external player, the
//! Hyprland workspace watcher, and presentation behind [`SurfaceBackend`].
//!
//! Transitions are admitted in request-sequence order, own immutable source and
//! destination snapshots and independent elapsed-time clocks, and are advanced
//! and composed by a single presentation owner per output. The core engine is
//! synchronous and time-injected ([`Engine::step_presentations`]); the daemon
//! drives it from its dedicated paint thread, and tests drive it with a virtual
//! clock.

pub mod assign;
pub mod backend;
pub mod decode;
#[cfg(feature = "gpu")]
pub mod gpu_render;
#[cfg(feature = "live")]
pub mod live;
pub mod locks;
pub mod monitor;
#[allow(dead_code)]
mod pacing;
pub mod player;
pub mod prep;
pub mod render;
mod scene;
pub mod transition;
pub mod watch;

pub use prep::{NativePreparer, PrepJob, PrepResult, PreparedMedia, Preparer};
pub use scene::{
    EngineCounters, EngineDiagnostics, EngineEvent, OutputDiagnostics, PaintRequest, RequestKind,
    RequestResult, RequestState, SetOutcome, StepReport, TransitionDiagnostics, TransitionState,
    WorkspaceEvent,
};

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::assign::Assignments;
use crate::decode::{is_animated, load, Decoded};
use crate::player::{palette_source_for, PaletteSource, Player};
use crate::prep::PrepService;
use crate::render::{CpuRenderer, Frame, FrameRenderer, GraphicsInfo, RenderError, RendererKind};
use crate::scene::{visible_layer_sequence, ActiveTransition, WallpaperSnapshot};
use crate::transition::{Direction, Easing, Effect};

/// Decoded source images kept warm (four 1080p wallpapers ≈ 25 MB).
const PRELOADED_CAP: usize = 4;
/// Cover-fitted frames kept warm (one per monitor plus one in flight).
const FRAME_CACHE_CAP: usize = 3;

/// Maximum concurrently animating transitions on one output. Started
/// transitions are never cancelled to make room; extra prepared requests wait
/// in the ordered admission queue until an active slot is released.
pub const MAX_ACTIVE_TRANSITIONS_PER_OUTPUT: usize = 16;
/// Maximum prepared/preparing requests queued behind the active transitions of
/// one output. Overflow is explicit backpressure (reported and counted), never
/// silent replacement of a running transition.
pub const MAX_PENDING_REQUESTS_PER_OUTPUT: usize = 64;
/// Number of background media preparation workers.
pub const PREP_WORKERS: usize = 4;
/// Bounded preparation job queue.
pub const PREP_QUEUE_CAP: usize = 128;
/// A visible transition that cannot present a frame for this long is failed
/// rather than freezing every animation on the output.
const MAX_PRESENTATION_STALL: Duration = Duration::from_secs(5);
/// Retry spacing when the compositor has no frame callback / free buffer yet.
/// This is an explicit scheduler retry, not a blocking wait inside presentation.
const FRAME_RETRY: Duration = Duration::from_millis(2);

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
    #[error("daemon is stopping")]
    Stopping,
    #[error("engine overloaded: {0}")]
    Overloaded(String),
    #[error("stale event sequence {sequence} (last received {last})")]
    StaleSequence { sequence: u64, last: u64 },
    #[error("preparation failed: {0}")]
    Preparation(String),
    #[error("renderer: {0}")]
    Render(String),
}

/// Presentation sink for decoded frames.
pub trait SurfaceBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// True when frames actually reach a screen.
    fn available(&self) -> bool;
    /// Present `frame`, already cover-fit to `width`×`height` and in the
    /// engine's frame order: ARGB8888 little-endian (B,G,R,A in memory).
    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32);

    /// Present a backend-native frame.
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

    /// Release GPU presentation resources after the engine falls back to CPU.
    fn detach_gpu(&self) {}

    /// True when output `monitor` may accept the next composed frame. The
    /// default is always ready (headless/test backends); the live backend
    /// gates this on the output-owned `wl_surface.frame` callback.
    fn frame_ready(&self, _monitor: &str) -> bool {
        true
    }
}

/// Trace helper: `LUGWALL_DEBUG=1` makes engine decisions visible on stderr.
pub(crate) fn debug_log(msg: &str) {
    if std::env::var("LUGWALL_DEBUG")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        eprintln!("lugwall[{:?}]: {msg}", std::thread::current().id());
    }
}

type RecordedFrame = (u32, u32, Vec<u8>);

/// Headless backend: records the last frame per monitor.
#[derive(Debug, Default)]
pub struct NullBackend {
    frames: Mutex<HashMap<String, RecordedFrame>>,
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

/// Insertion-ordered cache with a hard entry cap.
#[derive(Debug)]
struct Bounded<V> {
    cap: usize,
    map: HashMap<FrameKey, V>,
    order: std::collections::VecDeque<FrameKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FrameKey {
    monitor: String,
    path: String,
    w: u32,
    h: u32,
    stamp: u64,
}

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
            map: HashMap::with_capacity(cap),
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

    fn retain(&mut self, keep: impl Fn(&FrameKey) -> bool) {
        self.map.retain(|key, _| keep(key));
        self.order.retain(|key| keep(key));
    }
}

#[derive(Debug, Clone, Copy)]
struct TransitionSettings {
    effect: Effect,
    duration_ms: u64,
    easing: Easing,
}

impl Default for TransitionSettings {
    fn default() -> Self {
        Self {
            effect: Effect::Slide,
            duration_ms: transition::DEFAULT_DURATION_MS,
            easing: Easing::default(),
        }
    }
}

#[derive(Clone)]
struct PendingRequest {
    request: PaintRequest,
    prepared: Option<Result<PreparedMedia, String>>,
}

#[derive(Clone)]
struct CompletedLayer {
    sequence_id: u64,
    snapshot: WallpaperSnapshot,
    kind: RequestKind,
}

struct OutputRuntime {
    output_id: String,
    active: Vec<ActiveTransition>,
    pending: BTreeMap<u64, PendingRequest>,
    completed_top: Option<CompletedLayer>,
    presented_frame: Option<Arc<Frame>>,
    presented_path: Option<String>,
    presented_workspace: Option<String>,
    presented_workspace_id: Option<i32>,
    presented_sequence: Option<u64>,
    presented_animated: bool,
    presented_palette_path: PathBuf,
    last_received_sequence: u64,
    last_activated_sequence: u64,
    last_completed_sequence: u64,
    last_activated_workspace: Option<String>,
    last_activated_workspace_id: Option<i32>,
    last_activated_path: Option<String>,
    requested_workspace: Option<String>,
    incomplete: bool,
    needs_fallback_present: bool,
    retry_at: Option<Instant>,
    stall_since: Option<Instant>,
    last_frame_ready: bool,
    playing_path: Option<String>,
    active_peak: usize,
}

impl OutputRuntime {
    fn new(output_id: &str) -> Self {
        Self {
            output_id: output_id.to_string(),
            active: Vec::new(),
            pending: BTreeMap::new(),
            completed_top: None,
            presented_frame: None,
            presented_path: None,
            presented_workspace: None,
            presented_workspace_id: None,
            presented_sequence: None,
            presented_animated: false,
            presented_palette_path: PathBuf::new(),
            last_received_sequence: 0,
            last_activated_sequence: 0,
            last_completed_sequence: 0,
            last_activated_workspace: None,
            last_activated_workspace_id: None,
            last_activated_path: None,
            requested_workspace: None,
            incomplete: false,
            needs_fallback_present: false,
            retry_at: None,
            stall_since: None,
            last_frame_ready: true,
            playing_path: None,
            active_peak: 0,
        }
    }
}

type WakeCouple = Arc<(Mutex<u64>, Condvar)>;
type WakeHook = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// The wallpaper engine. All methods are thread-safe: request submission and
/// diagnostics can run from IPC/watcher threads while the dedicated paint
/// thread calls [`Engine::step_presentations`]. Only one thread may step at a
/// time, and all Wayland/backend interaction happens from that thread.
pub struct Engine {
    assignments: Mutex<Assignments>,
    preloaded: RwLock<Bounded<Arc<Decoded>>>,
    poster_dir: PathBuf,
    player: Arc<dyn Player>,
    backend: Arc<dyn SurfaceBackend>,
    renderer: RwLock<Arc<dyn FrameRenderer>>,
    graphics: RwLock<GraphicsInfo>,
    transition: Mutex<TransitionSettings>,
    sizes: Mutex<HashMap<String, (u32, u32)>>,
    frame_cache: Mutex<Bounded<Arc<Frame>>>,
    outputs: Mutex<HashMap<String, Arc<Mutex<OutputRuntime>>>>,
    next_sequence: AtomicU64,
    stop_requested: AtomicBool,
    counters: Mutex<EngineCounters>,
    results: Mutex<BTreeMap<u64, RequestResult>>,
    prep: PrepService,
    stepping: Mutex<()>,
    wake: WakeCouple,
    results_wake: WakeCouple,
    wake_hook: WakeHook,
    epoch: Instant,
    last_step: Mutex<Instant>,
}

impl Engine {
    pub fn open(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
    ) -> Result<Self, EngineError> {
        let presentation = if backend.available() && backend.name() == "wayland" {
            "wl_shm"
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

    pub fn open_with_graphics(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
        renderer: Arc<dyn FrameRenderer>,
        graphics: GraphicsInfo,
    ) -> Result<Self, EngineError> {
        Self::open_with_graphics_and_preparer(
            dir,
            poster_dir,
            player,
            backend,
            renderer,
            graphics,
            Arc::new(NativePreparer),
        )
    }

    pub fn open_with_preparer(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
        preparer: Arc<dyn Preparer>,
    ) -> Result<Self, EngineError> {
        let presentation = "headless";
        let info = GraphicsInfo::cpu("cpu", backend.name(), presentation);
        Self::open_with_graphics_and_preparer(
            dir,
            poster_dir,
            player,
            backend,
            Arc::new(CpuRenderer),
            info,
            preparer,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_with_graphics_and_preparer(
        dir: &Path,
        poster_dir: PathBuf,
        player: Arc<dyn Player>,
        backend: Arc<dyn SurfaceBackend>,
        renderer: Arc<dyn FrameRenderer>,
        graphics: GraphicsInfo,
        preparer: Arc<dyn Preparer>,
    ) -> Result<Self, EngineError> {
        let wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let results_wake = Arc::new((Mutex::new(0u64), Condvar::new()));
        let wake_hook: WakeHook = Arc::new(Mutex::new(None));
        let on_ready: Option<Arc<dyn Fn() + Send + Sync>> = {
            let wake = Arc::clone(&wake);
            let hook = Arc::clone(&wake_hook);
            Some(Arc::new(move || {
                {
                    let (lock, cvar) = &*wake;
                    let mut g = match lock.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    *g = g.wrapping_add(1);
                    cvar.notify_all();
                }
                if let Some(cb) = locks::lock(&hook).as_ref() {
                    cb();
                }
            }))
        };
        let prep = PrepService::start(preparer, PREP_WORKERS, PREP_QUEUE_CAP, on_ready);
        Ok(Self {
            assignments: Mutex::new(Assignments::load(dir)?),
            preloaded: RwLock::new(Bounded::new(PRELOADED_CAP)),
            poster_dir,
            player,
            backend,
            renderer: RwLock::new(renderer),
            graphics: RwLock::new(graphics),
            transition: Mutex::new(TransitionSettings::default()),
            sizes: Mutex::new(HashMap::new()),
            frame_cache: Mutex::new(Bounded::new(FRAME_CACHE_CAP)),
            outputs: Mutex::new(HashMap::new()),
            next_sequence: AtomicU64::new(1),
            stop_requested: AtomicBool::new(false),
            counters: Mutex::new(EngineCounters::default()),
            results: Mutex::new(BTreeMap::new()),
            prep,
            stepping: Mutex::new(()),
            wake,
            results_wake,
            wake_hook,
            epoch: Instant::now(),
            last_step: Mutex::new(Instant::now()),
        })
    }

    /// Paint loop wake hook (called when a request is submitted, preparation
    /// finishes or shutdown is requested).
    pub fn set_wake_hook(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *locks::lock(&self.wake_hook) = Some(hook);
    }

    fn notify_wake(&self) {
        {
            let (lock, cvar) = &*self.wake;
            let mut g = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *g = g.wrapping_add(1);
            cvar.notify_all();
        }
        if let Some(cb) = locks::lock(&self.wake_hook).as_ref() {
            cb();
        }
    }

    /// Current external wake generation; pass it to [`Self::wait_for_wake`].
    pub fn wake_generation(&self) -> u64 {
        let (lock, _) = &*self.wake;
        let g = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *g
    }

    /// Wait until an external submit/prep/stop wake arrives after `after`, or
    /// the optional timeout expires. Used by the daemon paint thread instead of
    /// polling or sleeping through animation frames.
    pub fn wait_for_wake(&self, after: u64, timeout: Option<Duration>) -> u64 {
        let (lock, cvar) = &*self.wake;
        let mut g = match lock.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        loop {
            if *g != after {
                return *g;
            }
            match timeout {
                None => {
                    g = match cvar.wait(g) {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                }
                Some(d) => {
                    let (next, _) = match cvar.wait_timeout(g, d) {
                        Ok(v) => v,
                        Err(p) => p.into_inner(),
                    };
                    g = next;
                    if *g == after {
                        return *g;
                    }
                }
            }
        }
    }

    fn bump_results(&self) {
        {
            let (lock, cvar) = &*self.results_wake;
            let mut g = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *g = g.wrapping_add(1);
            cvar.notify_all();
        }
    }

    fn record_result(&self, result: RequestResult) {
        let mut map = locks::lock(&self.results);
        map.insert(result.sequence_id, result);
        while map.len() > 512 {
            if let Some(first) = map.keys().next().copied() {
                map.remove(&first);
            } else {
                break;
            }
        }
        drop(map);
        self.bump_results();
    }

    pub fn request_result(&self, sequence_id: u64) -> Option<RequestResult> {
        locks::lock(&self.results).get(&sequence_id).cloned()
    }

    /// Wait for a request to reach Prepared or Failed (pipeline worker) or
    /// Completed/Failed (terminal waiters). The daemon paint thread must be
    /// stepping the engine concurrently.
    pub fn wait_for_request(
        &self,
        sequence_id: u64,
        terminal: bool,
        timeout: Duration,
    ) -> Option<RequestResult> {
        let deadline = Instant::now() + timeout;
        let satisfies = |result: &RequestResult| {
            result.state == RequestState::Failed
                || (!terminal && result.state == RequestState::Prepared)
                || (terminal && result.state == RequestState::Completed)
        };
        let (lock, cvar) = &*self.results_wake;
        loop {
            let g = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            // Check while holding the wake mutex so a concurrent record_result
            // cannot slip its notification between the check and wait.
            if let Some(result) = self.request_result(sequence_id) {
                if satisfies(&result) {
                    return Some(result);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return self.request_result(sequence_id);
            }
            let remaining = deadline.saturating_duration_since(now);
            let _ = cvar.wait_timeout(g, remaining);
        }
    }

    fn output_handle(&self, output_id: &str) -> Arc<Mutex<OutputRuntime>> {
        let mut outputs = locks::lock(&self.outputs);
        Arc::clone(
            outputs
                .entry(output_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(OutputRuntime::new(output_id)))),
        )
    }

    fn get_output_handle(&self, output_id: &str) -> Option<Arc<Mutex<OutputRuntime>>> {
        locks::lock(&self.outputs).get(output_id).cloned()
    }

    pub fn next_sequence_id(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::SeqCst)
    }

    fn reserve_sequence(&self, sequence_id: u64) -> u64 {
        if sequence_id == 0 {
            self.next_sequence_id()
        } else {
            let _ = self
                .next_sequence
                .fetch_max(sequence_id + 1, Ordering::SeqCst);
            sequence_id
        }
    }

    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.abort_for_shutdown("daemon stopping");
        self.notify_wake();
        self.bump_results();
    }

    /// Fail every pending/active transition on shutdown so no lifecycle entry
    /// is left non-terminal and blocked waiters are released.
    pub fn abort_for_shutdown(&self, reason: &str) {
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        for handle in handles {
            let (monitor, pending, active) = {
                let mut out = locks::lock(&handle);
                let monitor = out.output_id.clone();
                let pending: Vec<PendingRequest> = out.pending.values().cloned().collect();
                let active: Vec<ActiveTransition> = std::mem::take(&mut out.active);
                out.pending.clear();
                if !active.is_empty() || !pending.is_empty() {
                    out.incomplete = true;
                }
                (monitor, pending, active)
            };
            for pending in pending {
                locks::lock(&self.counters).failed_requests += 1;
                self.record_result(RequestResult {
                    sequence_id: pending.request.sequence_id,
                    output_id: monitor.clone(),
                    workspace: pending.request.workspace.clone(),
                    workspace_id: pending.request.workspace_id,
                    path: pending.request.path.clone(),
                    state: RequestState::Failed,
                    outcome: None,
                    error: Some(reason.to_string()),
                    kind: pending.request.kind,
                });
            }
            for t in active {
                locks::lock(&self.counters).failed_transitions += 1;
                locks::lock(&self.counters).released_transitions += 1;
                self.record_result(RequestResult {
                    sequence_id: t.sequence_id,
                    output_id: monitor.clone(),
                    workspace: t.destination.workspace.clone(),
                    workspace_id: t.destination.workspace_id,
                    path: t.destination.path.clone(),
                    state: RequestState::Failed,
                    outcome: None,
                    error: Some(reason.to_string()),
                    kind: t.request_kind,
                });
            }
        }
    }

    /// True when this output still has pending preparation or active transitions.
    pub fn has_activity(&self, monitor: &str) -> bool {
        self.get_output_handle(monitor)
            .map(|h| {
                let out = locks::lock(&h);
                !out.active.is_empty() || !out.pending.is_empty()
            })
            .unwrap_or(false)
    }

    /// Latest committed destination for re-assert cuts.
    pub fn latest_committed_target(
        &self,
        monitor: &str,
    ) -> Option<(Option<String>, Option<i32>, String)> {
        let handle = self.get_output_handle(monitor)?;
        let out = locks::lock(&handle);
        out.completed_top.as_ref().map(|layer| {
            (
                layer.snapshot.workspace.clone(),
                layer.snapshot.workspace_id,
                layer.snapshot.path.clone(),
            )
        })
    }

    pub fn is_stopping(&self) -> bool {
        self.stop_requested.load(Ordering::SeqCst)
    }

    fn renderer(&self) -> Arc<dyn FrameRenderer> {
        locks::read(&self.renderer).clone()
    }

    pub fn graphics_info(&self) -> GraphicsInfo {
        locks::read(&self.graphics).clone()
    }

    /// Swap the renderer to CPU after a GPU failure. Output frames from the
    /// failed GPU are invalidated by the caller; caches are cleared here.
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
        locks::lock(&self.counters).gpu_fallbacks += 1;
    }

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
                let had = out.playing_path.take().is_some();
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
                let pending: Vec<PendingRequest> = out.pending.values().cloned().collect();
                let active: Vec<ActiveTransition> = std::mem::take(&mut out.active);
                out.pending.clear();
                out.incomplete = true;
                (
                    pending,
                    active,
                    out.playing_path.take(),
                    out.output_id.clone(),
                )
            };
            for p in pending {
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
            for t in active {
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
        locks::lock(&self.frame_cache).retain(|key| keep(&key.monitor));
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
            PaletteSource::PosterNeeded(p) => player::poster_path(&self.poster_dir, &p),
        }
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
        let mut seen = std::collections::HashSet::new();
        paths.retain(|p| seen.insert(p.clone()));
        paths.truncate(PRELOADED_CAP);
        let workers = workers.min(paths.len().max(1));
        let queue = Mutex::new(paths.into_iter());
        let done = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| loop {
                    let next = locks::lock(&queue).next();
                    let Some(path) = next else { break };
                    if let Ok(img) = load(&path) {
                        locks::write(&self.preloaded).insert(FrameKey::cache(&path), img);
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        done.load(Ordering::Relaxed)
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

    /// Validate a wallpaper path without decoding all pixels.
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

    fn frame_for(
        &self,
        renderer: &Arc<dyn FrameRenderer>,
        monitor: &str,
        path: &str,
        img: &Arc<Decoded>,
        w: u32,
        h: u32,
    ) -> Result<Arc<Frame>, RenderError> {
        let key = FrameKey::new(monitor, path, w, h);
        if let Some(frame) = locks::lock(&self.frame_cache).get(&key) {
            return Ok(frame);
        }
        let frame = Arc::new(renderer.cover_fit(img, w, h)?);
        locks::lock(&self.frame_cache).insert(key, Arc::clone(&frame));
        Ok(frame)
    }

    /// Frame for the color engine's fallback/test path without going through
    /// the async request queue.
    pub fn seed_shown(&self, monitor: &str, workspace: i32, path: &str) {
        let handle = self.output_handle(monitor);
        let mut out = locks::lock(&handle);
        out.last_activated_workspace = Some(workspace.to_string());
        out.last_activated_workspace_id = Some(workspace);
        out.last_activated_path = Some(path.to_string());
        out.requested_workspace = Some(workspace.to_string());
        out.incomplete = false;
        out.presented_path = Some(path.to_string());
        out.presented_workspace = Some(workspace.to_string());
        out.presented_workspace_id = Some(workspace);
        out.presented_sequence = Some(0);
        out.presented_animated = is_animated(path);
        drop(out);
        if !is_animated(path) {
            if let Some(img) = self.still(path) {
                let (w, h) = self.output_size(monitor).unwrap_or((img.width, img.height));
                let renderer = self.renderer();
                if let Ok(frame) = self.frame_for(&renderer, monitor, path, &img, w, h) {
                    let mut out = locks::lock(&handle);
                    out.presented_frame = Some(frame);
                    out.presented_palette_path = PathBuf::from(path);
                    if out.completed_top.is_none() {
                        out.completed_top = Some(CompletedLayer {
                            sequence_id: 0,
                            snapshot: WallpaperSnapshot {
                                path: path.to_string(),
                                workspace: Some(workspace.to_string()),
                                workspace_id: Some(workspace),
                                animated: false,
                                palette_path: PathBuf::from(path),
                                frame: out.presented_frame.clone().unwrap(),
                            },
                            kind: RequestKind::Startup,
                        });
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn frame_cache_len(&self) -> usize {
        locks::lock(&self.frame_cache).len()
    }

    /// Check whether the latest target for `(monitor, workspace)` is already
    /// pending, active or completed. Used by the watcher to suppress duplicate
    /// composer event bursts without cancelling anything.
    pub fn shows(&self, monitor: &str, workspace: i32) -> bool {
        let ws = workspace.to_string();
        let Some(path) = self.get(monitor, &ws) else {
            return false;
        };
        let Some(handle) = self.get_output_handle(monitor) else {
            return false;
        };
        let out = locks::lock(&handle);
        if out.requested_workspace.as_deref() != Some(ws.as_str()) {
            return false;
        }
        let latest_pending = out.pending.values().last().map(|p| &p.request);
        if let Some(req) = latest_pending {
            return req.workspace.as_deref() == Some(ws.as_str()) && req.path == path;
        }
        let latest_active = out.active.iter().max_by_key(|t| t.sequence_id);
        if let Some(t) = latest_active {
            return t.destination.workspace.as_deref() == Some(ws.as_str())
                && t.destination.path == path;
        }
        out.presented_workspace.as_deref() == Some(ws.as_str())
            && out.presented_path.as_deref() == Some(path.as_str())
    }

    pub fn submit_workspace_event(
        &self,
        event: WorkspaceEvent,
        effect: Effect,
        duration_ms: u64,
        easing: Easing,
    ) -> Result<Option<u64>, EngineError> {
        // Resolve the assignment with the captured workspace identity. Never
        // substitute a later global active-workspace query result.
        let Some(path) = self.get(&event.output_id, &event.workspace) else {
            locks::lock(&self.counters).unmapped_events += 1;
            return Ok(None);
        };
        let request = PaintRequest {
            sequence_id: event.sequence_id,
            output_id: event.output_id,
            workspace: Some(event.workspace),
            workspace_id: Some(event.workspace_id),
            path,
            effect,
            direction: None,
            duration_ms,
            easing,
            kind: RequestKind::Workspace,
            persist_assignment: false,
            received_at: Some(event.received_at),
        };
        self.submit_request(request).map(Some)
    }

    /// Submit an explicit set/preview/startup/reassert request asynchronously.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_set(
        &self,
        monitor: &str,
        workspace: Option<&str>,
        path: &str,
        effect: Effect,
        duration_ms: u64,
        easing: Easing,
        kind: RequestKind,
        persist_assignment: bool,
    ) -> Result<u64, EngineError> {
        let workspace_id = workspace.and_then(|ws| ws.parse::<i32>().ok());
        let request = PaintRequest {
            sequence_id: 0,
            output_id: monitor.to_string(),
            workspace: workspace.map(str::to_string),
            workspace_id,
            path: path.to_string(),
            effect,
            direction: Some(Direction::Flat),
            duration_ms,
            easing,
            kind,
            persist_assignment,
            received_at: None,
        };
        self.submit_request(request)
    }

    /// Queue one paint request. Media preparation starts immediately on a
    /// bounded worker; admission happens in sequence order inside
    /// [`Engine::step_presentations`].
    pub fn submit_request(&self, mut request: PaintRequest) -> Result<u64, EngineError> {
        if self.is_stopping() {
            return Err(EngineError::Stopping);
        }
        if !assign::valid_monitor(&request.output_id) {
            return Err(EngineError::Assign(assign::AssignError::InvalidMonitor(
                request.output_id,
            )));
        }
        if request.path.is_empty() {
            return Err(EngineError::Decode(decode::DecodeError::Decode {
                path: String::new(),
                detail: "empty wallpaper path".into(),
            }));
        }
        if is_animated(&request.path) && !self.player.available() {
            return Err(EngineError::Player(player::PlayerError::Missing));
        }
        request.sequence_id = self.reserve_sequence(request.sequence_id);
        if request.workspace_id.is_none() {
            request.workspace_id = request
                .workspace
                .as_deref()
                .and_then(|ws| ws.parse::<i32>().ok());
        }
        // Per-output ordered admission: in addition to the global monotonic
        // sequence, reject regressions for this output.
        let handle = self.output_handle(&request.output_id);
        let sequence_id = request.sequence_id;
        let output_id = request.output_id.clone();
        let path = request.path.clone();
        {
            let mut out = locks::lock(&handle);
            if sequence_id <= out.last_received_sequence {
                drop(out);
                locks::lock(&self.counters).stale_events += 1;
                return Err(EngineError::StaleSequence {
                    sequence: sequence_id,
                    last: self
                        .get_output_handle(&output_id)
                        .map(|h| locks::lock(&h).last_received_sequence)
                        .unwrap_or(0),
                });
            }
            if out.pending.len() >= MAX_PENDING_REQUESTS_PER_OUTPUT {
                drop(out);
                locks::lock(&self.counters).overload_events += 1;
                return Err(EngineError::Overloaded(format!(
                    "pending request limit {MAX_PENDING_REQUESTS_PER_OUTPUT} reached on {output_id}"
                )));
            }
            out.last_received_sequence = sequence_id;
            if request.kind == RequestKind::Workspace || request.kind == RequestKind::Set {
                out.requested_workspace = request.workspace.clone();
            }
            let pending_count = out.pending.len() + 1;
            out.pending.insert(
                sequence_id,
                PendingRequest {
                    request: request.clone(),
                    prepared: None,
                },
            );
            drop(out);
            let mut counters = locks::lock(&self.counters);
            counters.max_pending_requests = counters.max_pending_requests.max(pending_count);
        }
        let job = PrepJob {
            sequence_id,
            output_id: output_id.clone(),
            path,
            poster_dir: self.poster_dir.clone(),
        };
        if let Err(err) = self.prep.submit(job) {
            let mut out = locks::lock(&handle);
            out.pending.remove(&sequence_id);
            drop(out);
            locks::lock(&self.counters).overload_events += 1;
            return Err(EngineError::Overloaded(err));
        }
        self.notify_wake();
        Ok(sequence_id)
    }

    fn ingest_prep_results(&self) {
        while let Some(result) = self.prep.try_recv() {
            let Some(handle) = self.get_output_handle(&result.output_id) else {
                continue;
            };
            let mut out = locks::lock(&handle);
            if let Some(pending) = out.pending.get_mut(&result.sequence_id) {
                if pending.request.path == result.path && pending.prepared.is_none() {
                    pending.prepared = Some(result.result);
                }
            }
        }
    }

    /// Advance every active transition on every output and present one
    /// coherent composed frame where one is due and the backend is ready.
    pub fn step_presentations(&self, now: Instant) -> StepReport {
        let _stepping = locks::lock(&self.stepping);
        if self.is_stopping() {
            self.abort_for_shutdown("daemon stopping");
            return StepReport::default();
        }
        self.ingest_prep_results();
        *locks::lock(&self.last_step) = now;
        let mut report = StepReport::default();
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let outputs = locks::lock(&self.outputs);
            let mut list: Vec<(String, Arc<Mutex<OutputRuntime>>)> = outputs
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();
            list.sort_by(|a, b| a.0.cmp(&b.0));
            list
        };
        for (name, handle) in handles {
            self.admit_ready(&name, &handle, now, &mut report);
            self.advance_and_present(&name, &handle, now, &mut report);
            self.reconcile_player(&name, &handle);
        }
        // Aggregate counts.
        let mut active = 0usize;
        let mut pending = 0usize;
        for (_, handle) in {
            let outputs = locks::lock(&self.outputs);
            outputs
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect::<Vec<_>>()
        } {
            let out = locks::lock(&handle);
            active += out.active.len();
            pending += out.pending.len();
        }
        report.active_transitions = active;
        report.pending_requests = pending;
        self.bump_results();
        report
    }

    fn admit_ready(
        &self,
        _name: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        loop {
            let ready = {
                let out = locks::lock(handle);
                if out.active.len() >= MAX_ACTIVE_TRANSITIONS_PER_OUTPUT {
                    break;
                }
                let Some((&seq, _)) = out.pending.iter().next() else {
                    break;
                };
                let Some(pending) = out.pending.get(&seq) else {
                    break;
                };
                if pending.prepared.is_none() {
                    break;
                }
                true
            };
            if !ready {
                break;
            }
            let (request, prepared) = {
                let mut out = locks::lock(handle);
                let Some((&seq, _)) = out.pending.iter().next() else {
                    break;
                };
                let Some(pending) = out.pending.remove(&seq) else {
                    break;
                };
                let prepared = pending.prepared.expect("checked ready");
                (pending.request, prepared)
            };
            let media = match prepared {
                Ok(media) => media,
                Err(error) => {
                    self.fail_request(&request, error, report);
                    continue;
                }
            };
            locks::write(&self.preloaded)
                .insert(FrameKey::cache(&request.path), Arc::clone(&media.image));
            let built = self.build_active(handle, &request, media.clone(), now);
            let active = match built {
                Ok(mut active) => {
                    active.state = TransitionState::Running;
                    active
                }
                Err(error) => {
                    self.fail_request(&request, error, report);
                    continue;
                }
            };
            if request.persist_assignment {
                if let Some(workspace) = &request.workspace {
                    if let Err(e) = locks::lock(&self.assignments).set(
                        &request.output_id,
                        workspace,
                        &request.path,
                    ) {
                        self.fail_request(&request, e.to_string(), report);
                        continue;
                    }
                }
            }
            let outcome = SetOutcome {
                monitor: request.output_id.clone(),
                workspace: request.workspace.clone().unwrap_or_default(),
                path: PathBuf::from(&request.path),
                animated: media.animated,
                palette_path: media.palette_path.clone(),
            };
            let started_event = EngineEvent::TransitionStarted {
                sequence_id: request.sequence_id,
                output_id: request.output_id.clone(),
                source_workspace: active.source.workspace.clone(),
                destination_workspace: active.destination.workspace.clone(),
                source_workspace_id: active.source.workspace_id,
                destination_workspace_id: active.destination.workspace_id,
                source_path: active.source.path.clone(),
                destination_path: active.destination.path.clone(),
                effect: active.effect,
                easing: active.easing,
                direction: active.direction,
                duration_ms: active.duration.as_millis() as u64,
                kind: active.request_kind,
                started_at: active.started_at,
            };
            {
                let mut out = locks::lock(handle);
                out.active.push(active);
                out.active.sort_by_key(|t| t.sequence_id);
                out.last_activated_sequence = out.last_activated_sequence.max(request.sequence_id);
                out.last_activated_workspace = request.workspace.clone();
                out.last_activated_workspace_id = request.workspace_id;
                out.last_activated_path = Some(request.path.clone());
                out.active_peak = out.active_peak.max(out.active.len());
            }
            {
                let mut counters = locks::lock(&self.counters);
                counters.started_transitions += 1;
                counters.prepared_requests += 1;
                let active_count = locks::lock(handle).active.len();
                counters.max_concurrent_transitions =
                    counters.max_concurrent_transitions.max(active_count);
            }
            self.record_result(RequestResult {
                sequence_id: request.sequence_id,
                output_id: request.output_id.clone(),
                workspace: request.workspace.clone(),
                workspace_id: request.workspace_id,
                path: request.path.clone(),
                state: RequestState::Prepared,
                outcome: Some(outcome),
                error: None,
                kind: request.kind,
            });
            report.events.push(EngineEvent::RequestPrepared {
                sequence_id: request.sequence_id,
                output_id: request.output_id.clone(),
                workspace: request.workspace.clone(),
                workspace_id: request.workspace_id,
                path: request.path.clone(),
                animated: media.animated,
                palette_path: media.palette_path,
                kind: request.kind,
            });
            if let EngineEvent::TransitionStarted {
                sequence_id,
                output_id,
                source_workspace,
                destination_workspace,
                source_path,
                destination_path,
                effect,
                duration_ms,
                kind,
                ..
            } = &started_event
            {
                debug_log(&format!(
                    "transition: started seq={sequence_id} output={output_id} src_ws={source_workspace:?} dst_ws={destination_workspace:?} src={source_path} dst={destination_path} effect={effect:?} duration={duration_ms}ms kind={kind:?}"
                ));
            }
            report.events.push(started_event);
        }
    }

    fn fail_request(&self, request: &PaintRequest, error: String, report: &mut StepReport) {
        locks::lock(&self.counters).failed_requests += 1;
        self.record_result(RequestResult {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            workspace: request.workspace.clone(),
            workspace_id: request.workspace_id,
            path: request.path.clone(),
            state: RequestState::Failed,
            outcome: None,
            error: Some(error.clone()),
            kind: request.kind,
        });
        report.events.push(EngineEvent::RequestFailed {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            workspace: request.workspace.clone(),
            workspace_id: request.workspace_id,
            path: request.path.clone(),
            error,
            kind: request.kind,
        });
    }

    fn build_active(
        &self,
        handle: &Arc<Mutex<OutputRuntime>>,
        request: &PaintRequest,
        media: PreparedMedia,
        now: Instant,
    ) -> Result<ActiveTransition, String> {
        let (
            source_frame_hint,
            source_ws,
            source_ws_id,
            source_path,
            source_animated,
            source_palette,
            live_match,
        ) = {
            let out = locks::lock(handle);
            (
                out.presented_frame.clone(),
                out.last_activated_workspace
                    .clone()
                    .or_else(|| out.presented_workspace.clone()),
                out.last_activated_workspace_id
                    .or(out.presented_workspace_id),
                out.last_activated_path
                    .clone()
                    .or_else(|| out.presented_path.clone())
                    .unwrap_or_default(),
                out.presented_animated,
                out.presented_palette_path.clone(),
                media.animated && out.playing_path.as_deref() == Some(request.path.as_str()),
            )
        };
        let w_h = self
            .output_size(&request.output_id)
            .unwrap_or((media.image.width, media.image.height));
        let (w, h) = w_h;
        decode::checked_frame_bytes(w, h)?;
        let mut renderer = self.renderer();
        let mut dest_frame = match self.frame_for(
            &renderer,
            &request.output_id,
            &request.path,
            &media.image,
            w,
            h,
        ) {
            Ok(frame) => frame,
            Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                self.disable_gpu(&e.to_string());
                renderer = self.renderer();
                let frame = renderer
                    .cover_fit(&media.image, w, h)
                    .map_err(|e| e.to_string())?;
                Arc::new(frame)
            }
            Err(e) => return Err(e.to_string()),
        };
        let mut source_frame = source_frame_hint
            .filter(|f| f.matches_size(w, h) && frame_matches_kind(f, renderer.kind()))
            .unwrap_or_else(|| Arc::new(renderer.blank(w, h).expect("validated frame size")));
        let direction = request
            .direction
            .unwrap_or_else(|| direction_for(source_ws_id, request.workspace_id.unwrap_or(0)));
        let live_match = live_match && media.animated;
        let mut instant = request.effect.is_instant()
            || !self.backend.available()
            || live_match
            || request.duration_ms == 0;
        let mut render_job: Option<Box<dyn crate::render::FrameTransition>> = None;
        if !instant {
            match renderer.transition(
                &source_frame,
                &dest_frame,
                w,
                h,
                request.effect,
                direction,
                request.easing,
            ) {
                Ok(mut job) => match job.prepare() {
                    Ok(()) => render_job = Some(job),
                    Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                        self.disable_gpu(&e.to_string());
                        renderer = self.renderer();
                        dest_frame = Arc::new(
                            renderer
                                .cover_fit(&media.image, w, h)
                                .map_err(|e| e.to_string())?,
                        );
                        source_frame = Arc::new(renderer.blank(w, h).map_err(|e| e.to_string())?);
                        instant = true;
                    }
                    Err(e) => return Err(e.to_string()),
                },
                Err(e) if renderer.kind() == RendererKind::Gpu && is_gpu_render_error(&e) => {
                    self.disable_gpu(&e.to_string());
                    renderer = self.renderer();
                    dest_frame = Arc::new(
                        renderer
                            .cover_fit(&media.image, w, h)
                            .map_err(|e| e.to_string())?,
                    );
                    source_frame = Arc::new(renderer.blank(w, h).map_err(|e| e.to_string())?);
                    instant = true;
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        let duration = if instant {
            Duration::ZERO
        } else {
            Duration::from_millis(request.duration_ms.clamp(50, 2000))
        };
        let source = WallpaperSnapshot {
            path: source_path,
            workspace: source_ws,
            workspace_id: source_ws_id,
            animated: source_animated,
            palette_path: source_palette,
            frame: source_frame,
        };
        let destination = WallpaperSnapshot {
            path: request.path.clone(),
            workspace: request.workspace.clone(),
            workspace_id: request.workspace_id,
            animated: media.animated,
            palette_path: media.palette_path,
            frame: dest_frame,
        };
        Ok(ActiveTransition {
            sequence_id: request.sequence_id,
            output_id: request.output_id.clone(),
            source,
            destination,
            effect: if instant { Effect::Cut } else { request.effect },
            direction,
            easing: request.easing,
            duration,
            started_at: now,
            state: TransitionState::Created,
            width: w,
            height: h,
            render: render_job,
            front: None,
            scratch: None,
            scratch_progress: None,
            next_due: if instant {
                now
            } else {
                now + transition::frame_period()
            },
            final_pending: instant,
            final_presented: false,
            rendered_frames: 0,
            presented_frames: 0,
            last_presented_at: None,
            last_frame_interval: None,
            max_frame_interval: None,
            last_reported_progress: 0.0,
            request_kind: request.kind,
            live_player_match: live_match,
        })
    }

    fn advance_and_present(
        &self,
        name: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let ready = self.backend.frame_ready(name);
        enum Extracted {
            None,
            Visible(ActiveTransition),
            LiveMatch(ActiveTransition),
            Fallback(CompletedLayer),
        }
        let mut occluded_completed: Vec<ActiveTransition> = Vec::new();
        let mut extracted = Extracted::None;
        let mut stall_elapsed = false;
        {
            let mut out = locks::lock(handle);
            out.last_frame_ready = ready;
            let completed_seq = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id)
                .unwrap_or(0);
            let visible_seq = visible_layer_sequence(
                out.active
                    .iter()
                    .filter(|t| t.state == TransitionState::Running)
                    .map(|t| t.sequence_id),
            )
            .filter(|seq| *seq > completed_seq);
            let mut kept = Vec::with_capacity(out.active.len());
            let mut stall_since = out.stall_since;
            let mut retry_at = out.retry_at;
            for mut t in out.active.drain(..) {
                if t.state != TransitionState::Running {
                    kept.push(t);
                    continue;
                }
                let progress = t.progress_at(now);
                if Some(t.sequence_id) != visible_seq {
                    if progress >= 1.0 {
                        t.state = TransitionState::Completed;
                        occluded_completed.push(t);
                    } else {
                        kept.push(t);
                    }
                    continue;
                }
                // Visible top transition.
                if progress >= 1.0 {
                    t.final_pending = true;
                    if t.live_player_match {
                        t.state = TransitionState::Completed;
                        extracted = Extracted::LiveMatch(t);
                        continue;
                    }
                    if ready {
                        extracted = Extracted::Visible(t);
                        continue;
                    }
                    if stall_since.is_none() {
                        stall_since = Some(now);
                    }
                    retry_at = Some(now + FRAME_RETRY);
                    if now.saturating_duration_since(stall_since.unwrap_or(now))
                        >= MAX_PRESENTATION_STALL
                    {
                        stall_elapsed = true;
                    }
                    kept.push(t);
                } else if now >= t.next_due {
                    if ready {
                        extracted = Extracted::Visible(t);
                        continue;
                    }
                    if stall_since.is_none() {
                        stall_since = Some(now);
                    }
                    retry_at = Some(now + FRAME_RETRY);
                    if now.saturating_duration_since(stall_since.unwrap_or(now))
                        >= MAX_PRESENTATION_STALL
                    {
                        stall_elapsed = true;
                    }
                    kept.push(t);
                } else {
                    kept.push(t);
                }
            }
            out.active = kept;
            out.stall_since = stall_since;
            out.retry_at = retry_at;
            if matches!(extracted, Extracted::None)
                && occluded_completed.is_empty()
                && visible_seq.is_none()
                && out.needs_fallback_present
                && ready
            {
                if let Some(layer) = out.completed_top.clone() {
                    out.needs_fallback_present = false;
                    extracted = Extracted::Fallback(layer);
                } else {
                    out.needs_fallback_present = false;
                }
            }
            if stall_elapsed {
                out.stall_since = None;
            }
        }

        // Occluded transitions finish their lifecycle without rendering or
        // presenting: their pixels are hidden below a newer opaque layer.
        for t in occluded_completed {
            self.finish_occluded(t, handle, now, report);
        }

        if stall_elapsed {
            // Fail the visible transition that could not present for 5s; the
            // fallback path below will present the latest completed layer.
            if let Extracted::Visible(_) | Extracted::None = extracted {
                // The stalled transition is still in `active`; find and fail it.
                let failed = {
                    let mut out = locks::lock(handle);
                    let completed_seq = out
                        .completed_top
                        .as_ref()
                        .map(|c| c.sequence_id)
                        .unwrap_or(0);
                    let index = out
                        .active
                        .iter()
                        .filter(|t| t.sequence_id > completed_seq)
                        .max_by_key(|t| t.sequence_id)
                        .map(|t| t.sequence_id);
                    index.and_then(|seq| {
                        let pos = out.active.iter().position(|t| t.sequence_id == seq)?;
                        Some(out.active.remove(pos))
                    })
                };
                if let Some(t) = failed {
                    self.finish_failed(
                        t,
                        "presentation stalled for 5s".into(),
                        false,
                        name,
                        handle,
                        now,
                        report,
                    );
                }
                return;
            }
        }

        match extracted {
            Extracted::None => {}
            Extracted::LiveMatch(t) => {
                let frame = Arc::clone(&t.destination.frame);
                self.finish_completed(t, frame, true, false, handle, now, report);
            }
            Extracted::Fallback(layer) => {
                let (w, h) = self.output_size(name).unwrap_or((0, 0));
                match self
                    .backend
                    .present_frame(name, &layer.snapshot.frame, w, h)
                {
                    Ok(()) => {
                        {
                            let mut out = locks::lock(handle);
                            out.presented_frame = Some(Arc::clone(&layer.snapshot.frame));
                            out.presented_path = Some(layer.snapshot.path.clone());
                            out.presented_workspace = layer.snapshot.workspace.clone();
                            out.presented_workspace_id = layer.snapshot.workspace_id;
                            out.presented_sequence = Some(layer.sequence_id);
                            out.presented_animated = layer.snapshot.animated;
                            out.presented_palette_path = layer.snapshot.palette_path.clone();
                            out.incomplete = false;
                            out.retry_at = None;
                        }
                        locks::lock(&self.counters).presented_frames += 1;
                        report.events.push(EngineEvent::WallpaperCommitted {
                            sequence_id: layer.sequence_id,
                            output_id: name.to_string(),
                            workspace: layer.snapshot.workspace.clone(),
                            workspace_id: layer.snapshot.workspace_id,
                            path: layer.snapshot.path.clone(),
                            palette_path: layer.snapshot.palette_path.clone(),
                            animated: layer.snapshot.animated,
                            presented: true,
                            kind: layer.kind,
                        });
                    }
                    Err(RenderError::Backpressure(_)) => {
                        let mut out = locks::lock(handle);
                        out.needs_fallback_present = true;
                        out.retry_at = Some(now + FRAME_RETRY);
                    }
                    Err(e) => {
                        let mut out = locks::lock(handle);
                        out.incomplete = true;
                        out.needs_fallback_present = false;
                        debug_log(&format!("fallback presentation failed on {name}: {e}"));
                    }
                }
            }
            Extracted::Visible(t) => {
                let (mut t, outcome) = self.render_or_present(name, t, now);
                match outcome {
                    RenderOutcome::Intermediate {
                        frame,
                        rendered,
                        presented,
                        old_front,
                    } => {
                        let seq = t.sequence_id;
                        {
                            let mut out = locks::lock(handle);
                            out.active.push(t);
                            out.active.sort_by_key(|x| x.sequence_id);
                            out.presented_frame = Some(Arc::clone(&frame));
                            let snapshot = out
                                .active
                                .iter()
                                .find(|x| x.sequence_id == seq)
                                .map(|x| {
                                    (
                                        x.destination.path.clone(),
                                        x.destination.workspace.clone(),
                                        x.destination.workspace_id,
                                        x.destination.animated,
                                        x.destination.palette_path.clone(),
                                    )
                                })
                                .unwrap_or((String::new(), None, None, false, PathBuf::new()));
                            out.presented_path = Some(snapshot.0);
                            out.presented_workspace = snapshot.1;
                            out.presented_workspace_id = snapshot.2;
                            out.presented_animated = snapshot.3;
                            out.presented_palette_path = snapshot.4;
                            out.presented_sequence = Some(seq);
                            out.retry_at = None;
                            out.stall_since = None;
                        }
                        if let Some(old) = old_front {
                            if let Ok(recycled) = Arc::try_unwrap(old) {
                                let mut out = locks::lock(handle);
                                if let Some(active) =
                                    out.active.iter_mut().find(|x| x.sequence_id == seq)
                                {
                                    if active.scratch.is_none() {
                                        active.scratch = Some(recycled);
                                    }
                                }
                            }
                        }
                        let _ = rendered;
                        if presented {
                            locks::lock(&self.counters).presented_frames += 1;
                        }
                    }
                    RenderOutcome::Final { frame, presented } => {
                        t.state = TransitionState::Completed;
                        self.finish_completed(t, frame, presented, true, handle, now, report);
                    }
                    RenderOutcome::LiveMatchFinal { frame } => {
                        t.state = TransitionState::Completed;
                        self.finish_completed(t, frame, true, false, handle, now, report);
                    }
                    RenderOutcome::Backpressure(msg) => {
                        debug_log(&format!("{name}: presentation backpressure: {msg}"));
                        let final_pending = t.final_pending;
                        {
                            let mut out = locks::lock(handle);
                            out.active.push(t);
                            out.active.sort_by_key(|x| x.sequence_id);
                            out.retry_at = Some(now + FRAME_RETRY);
                            if out.stall_since.is_none() {
                                out.stall_since = Some(now);
                            }
                            if final_pending {
                                out.incomplete = true;
                            }
                        }
                        locks::lock(&self.counters).backpressure_retries += 1;
                    }
                    RenderOutcome::Failed { error, gpu } => {
                        self.finish_failed(t, error, gpu, name, handle, now, report);
                    }
                }
            }
        }
    }

    fn render_or_present(
        &self,
        monitor: &str,
        mut t: ActiveTransition,
        now: Instant,
    ) -> (ActiveTransition, RenderOutcome) {
        let progress = t.progress_at(now);
        let (w, h) = (t.width, t.height);
        if progress >= 1.0 || t.duration.is_zero() {
            if t.live_player_match {
                let frame = Arc::clone(&t.destination.frame);
                return (t, RenderOutcome::LiveMatchFinal { frame });
            }
            return match self
                .backend
                .present_frame(monitor, &t.destination.frame, w, h)
            {
                Ok(()) => {
                    t.final_presented = true;
                    t.note_presented(now);
                    let frame = Arc::clone(&t.destination.frame);
                    (
                        t,
                        RenderOutcome::Final {
                            frame,
                            presented: true,
                        },
                    )
                }
                Err(RenderError::Backpressure(msg)) => (t, RenderOutcome::Backpressure(msg)),
                Err(e) => {
                    let gpu =
                        is_gpu_render_error(&e) && self.renderer().kind() == RendererKind::Gpu;
                    (
                        t,
                        RenderOutcome::Failed {
                            error: e.to_string(),
                            gpu,
                        },
                    )
                }
            };
        }
        let renderer = self.renderer();
        if t.scratch.is_none() {
            match renderer.create_target(w, h) {
                Ok(frame) => t.scratch = Some(frame),
                Err(e) => {
                    let gpu = is_gpu_render_error(&e) && renderer.kind() == RendererKind::Gpu;
                    return (
                        t,
                        RenderOutcome::Failed {
                            error: e.to_string(),
                            gpu,
                        },
                    );
                }
            }
        }
        let mut rendered = false;
        if t.scratch_progress != Some(progress) {
            let render_result = {
                let Some(job) = t.render.as_mut() else {
                    return (
                        t,
                        RenderOutcome::Failed {
                            error: "missing transition renderer".into(),
                            gpu: false,
                        },
                    );
                };
                let Some(scratch) = t.scratch.as_mut() else {
                    return (
                        t,
                        RenderOutcome::Failed {
                            error: "missing transition target".into(),
                            gpu: false,
                        },
                    );
                };
                job.render(scratch, progress)
            };
            match render_result {
                Ok(()) => {
                    t.rendered_frames += 1;
                    t.scratch_progress = Some(progress);
                    rendered = true;
                }
                Err(e) => {
                    let gpu = is_gpu_render_error(&e) && renderer.kind() == RendererKind::Gpu;
                    return (
                        t,
                        RenderOutcome::Failed {
                            error: e.to_string(),
                            gpu,
                        },
                    );
                }
            }
        }
        let present_result = match t.scratch.as_ref() {
            Some(scratch) => self.backend.present_frame(monitor, scratch, w, h),
            None => Err(RenderError::Present("missing render target".into())),
        };
        match present_result {
            Ok(()) => {
                let frame = t.scratch.take().expect("rendered target");
                let new_front = Arc::new(frame);
                let old_front = t.front.replace(Arc::clone(&new_front));
                t.scratch_progress = None;
                t.note_presented(now);
                t.next_due = t.next_sample_deadline(now);
                t.last_reported_progress = progress;
                (
                    t,
                    RenderOutcome::Intermediate {
                        frame: new_front,
                        rendered,
                        presented: true,
                        old_front,
                    },
                )
            }
            Err(RenderError::Backpressure(msg)) => (t, RenderOutcome::Backpressure(msg)),
            Err(e) => {
                let gpu = is_gpu_render_error(&e) && renderer.kind() == RendererKind::Gpu;
                (
                    t,
                    RenderOutcome::Failed {
                        error: e.to_string(),
                        gpu,
                    },
                )
            }
        }
    }

    fn finish_occluded(
        &self,
        t: ActiveTransition,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let update_fallback = {
            let mut out = locks::lock(handle);
            let newer = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id < t.sequence_id)
                .unwrap_or(true);
            if newer {
                out.completed_top = Some(CompletedLayer {
                    sequence_id: t.sequence_id,
                    snapshot: t.destination.clone(),
                    kind: t.request_kind,
                });
            }
            out.last_completed_sequence = out.last_completed_sequence.max(t.sequence_id);
            newer
        };
        let _ = update_fallback;
        self.record_transition_completed(&t, now, report);
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Completed,
            outcome: Some(SetOutcome {
                monitor: t.output_id.clone(),
                workspace: t.destination.workspace.clone().unwrap_or_default(),
                path: PathBuf::from(&t.destination.path),
                animated: t.destination.animated,
                palette_path: t.destination.palette_path.clone(),
            }),
            error: None,
            kind: t.request_kind,
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
        });
        locks::lock(&self.counters).released_transitions += 1;
    }

    fn record_transition_completed(
        &self,
        t: &ActiveTransition,
        now: Instant,
        report: &mut StepReport,
    ) {
        locks::lock(&self.counters).completed_transitions += 1;
        debug_log(&format!(
            "transition: completed seq={} output={} src_ws={:?} dst_ws={:?} dst={} rendered={} presented={} max_interval={:.1}ms elapsed={:.1}ms kind={:?}",
            t.sequence_id,
            t.output_id,
            t.source.workspace,
            t.destination.workspace,
            t.destination.path,
            t.rendered_frames,
            t.presented_frames,
            t.max_frame_interval
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0),
            now.saturating_duration_since(t.started_at).as_secs_f64() * 1000.0,
            t.request_kind,
        ));
        report.events.push(EngineEvent::TransitionCompleted {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            source_workspace: t.source.workspace.clone(),
            destination_workspace: t.destination.workspace.clone(),
            source_workspace_id: t.source.workspace_id,
            destination_workspace_id: t.destination.workspace_id,
            source_path: t.source.path.clone(),
            destination_path: t.destination.path.clone(),
            palette_path: t.destination.palette_path.clone(),
            animated: t.destination.animated,
            kind: t.request_kind,
            started_at: t.started_at,
            completed_at: now,
            rendered_frames: t.rendered_frames,
            presented_frames: t.presented_frames,
            progress: 1.0,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_completed(
        &self,
        t: ActiveTransition,
        frame: Arc<Frame>,
        presented: bool,
        emit_commit: bool,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        let is_new_top;
        {
            let mut out = locks::lock(handle);
            is_new_top = out
                .completed_top
                .as_ref()
                .map(|c| t.sequence_id > c.sequence_id)
                .unwrap_or(true);
            if is_new_top {
                out.completed_top = Some(CompletedLayer {
                    sequence_id: t.sequence_id,
                    snapshot: t.destination.clone(),
                    kind: t.request_kind,
                });
            }
            out.last_completed_sequence = out.last_completed_sequence.max(t.sequence_id);
            out.presented_frame = Some(Arc::clone(&frame));
            out.presented_path = Some(t.destination.path.clone());
            out.presented_workspace = t.destination.workspace.clone();
            out.presented_workspace_id = t.destination.workspace_id;
            out.presented_sequence = Some(t.sequence_id);
            out.presented_animated = t.destination.animated;
            out.presented_palette_path = t.destination.palette_path.clone();
            out.incomplete = false;
            out.retry_at = None;
            out.stall_since = None;
        }
        self.record_transition_completed(&t, now, report);
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Completed,
            outcome: Some(SetOutcome {
                monitor: t.output_id.clone(),
                workspace: t.destination.workspace.clone().unwrap_or_default(),
                path: PathBuf::from(&t.destination.path),
                animated: t.destination.animated,
                palette_path: t.destination.palette_path.clone(),
            }),
            error: None,
            kind: t.request_kind,
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: t.output_id.clone(),
        });
        locks::lock(&self.counters).released_transitions += 1;
        if emit_commit {
            if presented {
                locks::lock(&self.counters).presented_frames += 1;
            }
            if is_new_top {
                report.events.push(EngineEvent::WallpaperCommitted {
                    sequence_id: t.sequence_id,
                    output_id: t.output_id.clone(),
                    workspace: t.destination.workspace.clone(),
                    workspace_id: t.destination.workspace_id,
                    path: t.destination.path.clone(),
                    palette_path: t.destination.palette_path.clone(),
                    animated: t.destination.animated,
                    presented,
                    kind: t.request_kind,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_failed(
        &self,
        mut t: ActiveTransition,
        error: String,
        gpu_error: bool,
        monitor: &str,
        handle: &Arc<Mutex<OutputRuntime>>,
        now: Instant,
        report: &mut StepReport,
    ) {
        if gpu_error && self.renderer().kind() == RendererKind::Gpu {
            self.disable_gpu(&error);
            // Fail other active transitions that hold invalid GPU resources.
            self.fail_other_gpu_transitions(monitor, t.sequence_id, now, report);
            // Present this transition's destination as a CPU fallback so the
            // latest accepted wallpaper still reaches the screen.
            if let Ok(cpu_frame) = self.load_cpu_destination(&t) {
                let (w, h) = (t.width, t.height);
                if self
                    .backend
                    .present_frame(monitor, &cpu_frame, w, h)
                    .is_ok()
                {
                    t.state = TransitionState::Completed;
                    t.destination.frame = Arc::clone(&cpu_frame);
                    self.finish_completed(t, cpu_frame, true, true, handle, now, report);
                    return;
                }
            }
        }
        t.state = TransitionState::Failed;
        locks::lock(&self.counters).failed_transitions += 1;
        locks::lock(&self.counters).released_transitions += 1;
        debug_log(&format!(
            "transition: failed seq={} output={} dst_ws={:?} dst={} error={} kind={:?}",
            t.sequence_id,
            t.output_id,
            t.destination.workspace,
            t.destination.path,
            error,
            t.request_kind,
        ));
        report.events.push(EngineEvent::TransitionFailed {
            sequence_id: t.sequence_id,
            output_id: monitor.to_string(),
            destination_workspace: t.destination.workspace.clone(),
            destination_workspace_id: t.destination.workspace_id,
            destination_path: t.destination.path.clone(),
            error: error.clone(),
        });
        report.events.push(EngineEvent::TransitionReleased {
            sequence_id: t.sequence_id,
            output_id: monitor.to_string(),
        });
        self.record_result(RequestResult {
            sequence_id: t.sequence_id,
            output_id: monitor.to_string(),
            workspace: t.destination.workspace.clone(),
            workspace_id: t.destination.workspace_id,
            path: t.destination.path.clone(),
            state: RequestState::Failed,
            outcome: None,
            error: Some(error),
            kind: t.request_kind,
        });
        let mut out = locks::lock(handle);
        out.incomplete = true;
        out.needs_fallback_present = out.completed_top.is_some();
        out.retry_at = Some(now);
    }

    fn load_cpu_destination(&self, t: &ActiveTransition) -> Result<Arc<Frame>, EngineError> {
        let source_path = if t.destination.animated {
            t.destination.palette_path.to_string_lossy().into_owned()
        } else {
            t.destination.path.clone()
        };
        let image = load(&source_path).map_err(EngineError::Decode)?;
        let (w, h) = self
            .output_size(&t.output_id)
            .unwrap_or((t.width, t.height));
        let cpu = CpuRenderer;
        Ok(Arc::new(
            cpu.cover_fit(&image, w, h)
                .map_err(|e| EngineError::Render(e.to_string()))?,
        ))
    }

    fn fail_other_gpu_transitions(
        &self,
        current_monitor: &str,
        current_seq: u64,
        now: Instant,
        report: &mut StepReport,
    ) {
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let outputs = locks::lock(&self.outputs);
            outputs
                .iter()
                .map(|(name, h)| (name.clone(), Arc::clone(h)))
                .collect()
        };
        for (name, handle) in handles {
            let drained: Vec<ActiveTransition> = {
                let mut out = locks::lock(&handle);
                let mut keep = Vec::new();
                let mut drained = Vec::new();
                for t in out.active.drain(..) {
                    if name == current_monitor && t.sequence_id == current_seq {
                        keep.push(t);
                    } else {
                        drained.push(t);
                    }
                }
                out.active = keep;
                if name != current_monitor {
                    out.presented_frame = None;
                    out.completed_top = None;
                    out.incomplete = true;
                }
                drained
            };
            for t in drained {
                self.record_result(RequestResult {
                    sequence_id: t.sequence_id,
                    output_id: name.clone(),
                    workspace: t.destination.workspace.clone(),
                    workspace_id: t.destination.workspace_id,
                    path: t.destination.path.clone(),
                    state: RequestState::Failed,
                    outcome: None,
                    error: Some("GPU fallback".into()),
                    kind: t.request_kind,
                });
                report.events.push(EngineEvent::TransitionFailed {
                    sequence_id: t.sequence_id,
                    output_id: name.clone(),
                    destination_workspace: t.destination.workspace.clone(),
                    destination_workspace_id: t.destination.workspace_id,
                    destination_path: t.destination.path.clone(),
                    error: "GPU fallback".into(),
                });
                locks::lock(&self.counters).failed_transitions += 1;
                locks::lock(&self.counters).released_transitions += 1;
                let _ = now;
            }
        }
    }

    fn reconcile_player(&self, monitor: &str, handle: &Arc<Mutex<OutputRuntime>>) {
        enum Action {
            None,
            Play(String),
            Stop,
        }
        let action = {
            let out = locks::lock(handle);
            let max_active = out
                .active
                .iter()
                .filter(|t| t.state == TransitionState::Running)
                .map(|t| t.sequence_id)
                .max()
                .unwrap_or(0);
            let completed_seq = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id)
                .unwrap_or(0);
            if max_active > completed_seq {
                Action::None
            } else {
                match &out.completed_top {
                    Some(layer) if layer.snapshot.animated => {
                        if out.playing_path.as_deref() == Some(layer.snapshot.path.as_str()) {
                            Action::None
                        } else {
                            Action::Play(layer.snapshot.path.clone())
                        }
                    }
                    _ => {
                        if let Some(playing) = &out.playing_path {
                            let referenced = out.active.iter().any(|t| {
                                t.source.path == *playing || t.destination.path == *playing
                            });
                            if referenced {
                                Action::None
                            } else {
                                Action::Stop
                            }
                        } else {
                            Action::None
                        }
                    }
                }
            }
        };
        match action {
            Action::None => {}
            Action::Play(path) => match self.player.play(monitor, &path) {
                Ok(()) => {
                    let mut out = locks::lock(handle);
                    out.playing_path = Some(path);
                }
                Err(e) => {
                    eprintln!("lugwall: player failed on {monitor} ({path}): {e}");
                    let mut out = locks::lock(handle);
                    out.playing_path = None;
                }
            },
            Action::Stop => {
                self.player.stop(monitor);
                let mut out = locks::lock(handle);
                out.playing_path = None;
            }
        }
    }

    /// Earliest time the paint loop should call `step_presentations` again.
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        let handles: Vec<Arc<Mutex<OutputRuntime>>> = {
            let outputs = locks::lock(&self.outputs);
            outputs.values().cloned().collect()
        };
        let mut earliest: Option<Instant> = None;
        let mut consider = |at: Instant| {
            earliest = Some(match earliest {
                Some(current) => current.min(at),
                None => at,
            });
        };
        for handle in handles {
            let out = locks::lock(&handle);
            if out.needs_fallback_present {
                consider(now);
            }
            if let Some(retry) = out.retry_at {
                consider(retry);
            }
            if !out.pending.is_empty() {
                let head_ready = out
                    .pending
                    .values()
                    .next()
                    .map(|p| p.prepared.is_some())
                    .unwrap_or(false);
                if head_ready && out.active.len() < MAX_ACTIVE_TRANSITIONS_PER_OUTPUT {
                    consider(now);
                }
            }
            let completed_seq = out
                .completed_top
                .as_ref()
                .map(|c| c.sequence_id)
                .unwrap_or(0);
            let top_active_seq = out
                .active
                .iter()
                .filter(|t| t.state == TransitionState::Running)
                .map(|t| t.sequence_id)
                .max();
            let visible_seq = top_active_seq.filter(|s| *s > completed_seq);
            for t in &out.active {
                if t.state != TransitionState::Running {
                    continue;
                }
                let end = t.started_at + t.duration;
                if Some(t.sequence_id) == visible_seq {
                    if out.retry_at.is_some() {
                        // A retry is already scheduled; do not also spin on a
                        // past due timestamp.
                    } else if t.final_pending {
                        consider(now);
                    } else {
                        let due = t.next_due.min(end);
                        consider(due.max(now));
                    }
                } else if end > now {
                    consider(end);
                }
            }
        }
        earliest
    }

    pub fn diagnostics(&self) -> EngineDiagnostics {
        let now = *locks::lock(&self.last_step);
        let mut outputs = BTreeMap::new();
        let mut prep_in_flight = 0usize;
        let handles: Vec<(String, Arc<Mutex<OutputRuntime>>)> = {
            let map = locks::lock(&self.outputs);
            map.iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect()
        };
        for (name, handle) in handles {
            let out = locks::lock(&handle);
            prep_in_flight += out
                .pending
                .values()
                .filter(|p| p.prepared.is_none())
                .count();
            let active_transitions = out
                .active
                .iter()
                .map(|t| t.diagnostics(now, self.epoch))
                .collect::<Vec<_>>();
            outputs.insert(
                name,
                OutputDiagnostics {
                    output_id: out.output_id.clone(),
                    active_transitions,
                    pending_transitions: out.pending.len(),
                    last_received_sequence: out.last_received_sequence,
                    last_activated_sequence: out.last_activated_sequence,
                    last_completed_sequence: out.last_completed_sequence,
                    requested_workspace: out.requested_workspace.clone(),
                    presented_workspace: out.presented_workspace.clone(),
                    presented_wallpaper: out.presented_path.clone(),
                    presented_sequence: out.presented_sequence,
                    incomplete: out.incomplete,
                    frame_callback_ready: out.last_frame_ready,
                    playing_path: out.playing_path.clone(),
                    active_peak: out.active_peak,
                    active_render_targets: out
                        .active
                        .iter()
                        .map(|t| usize::from(t.front.is_some()) + usize::from(t.scratch.is_some()))
                        .sum(),
                },
            );
        }
        EngineDiagnostics {
            outputs,
            counters: locks::lock(&self.counters).clone(),
            prep_in_flight,
            frame_cache_entries: locks::lock(&self.frame_cache).map.len(),
            preloaded_cache_entries: locks::read(&self.preloaded).map.len(),
        }
    }

    pub fn active_transitions(&self, monitor: &str) -> Vec<TransitionDiagnostics> {
        let now = *locks::lock(&self.last_step);
        let Some(handle) = self.get_output_handle(monitor) else {
            return Vec::new();
        };
        let out = locks::lock(&handle);
        out.active
            .iter()
            .map(|t| t.diagnostics(now, self.epoch))
            .collect()
    }

    // -----------------------------------------------------------------------
    // Compatibility synchronous helpers
    // -----------------------------------------------------------------------

    fn drive_until(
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
                    RequestState::Failed => {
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

    fn outcome_from_result(result: RequestResult) -> Result<SetOutcome, EngineError> {
        if result.state == RequestState::Failed {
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

    fn validate_batch_entries(&self, entries: &[(String, String)]) -> Result<(), EngineError> {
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

    fn latest_target(&self, monitor: &str, workspace: i32) -> Option<String> {
        self.get(monitor, &workspace.to_string())
    }

    fn should_skip_repaint(&self, monitor: &str, workspace: i32, path: &str) -> bool {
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

enum RenderOutcome {
    Intermediate {
        frame: Arc<Frame>,
        rendered: bool,
        presented: bool,
        old_front: Option<Arc<Frame>>,
    },
    Final {
        frame: Arc<Frame>,
        presented: bool,
    },
    LiveMatchFinal {
        frame: Arc<Frame>,
    },
    Backpressure(String),
    Failed {
        error: String,
        gpu: bool,
    },
}

fn frame_matches_kind(frame: &Frame, kind: RendererKind) -> bool {
    match (frame, kind) {
        (Frame::Cpu(_), RendererKind::Cpu) => true,
        #[cfg(feature = "gpu")]
        (Frame::Gpu(_), RendererKind::Gpu) => true,
        #[cfg(feature = "gpu")]
        _ => false,
        #[cfg(not(feature = "gpu"))]
        _ => false,
    }
}

fn is_gpu_render_error(error: &RenderError) -> bool {
    matches!(error, RenderError::Gpu(_) | RenderError::Backend(_))
}

#[cfg(test)]
mod tests;

fn direction_for(from: Option<i32>, to: i32) -> Direction {
    transition::direction_for(from, to)
}

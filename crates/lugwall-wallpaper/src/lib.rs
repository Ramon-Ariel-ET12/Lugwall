//! Lugwall wallpaper engine.
//!
//! This crate owns everything about placing pixels on a screen: per-monitor and
//! per-workspace assignments, still-image decoding and preloading, concurrent
//! transition lifecycles, native animated playback, the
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
mod engine_admission;
mod engine_composition;
mod engine_playback;
#[cfg(feature = "gpu")]
pub mod gpu_render;
#[cfg(feature = "live")]
pub mod live;
pub mod locks;
pub mod media;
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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::assign::Assignments;
use crate::decode::{is_animated, load, Decoded};
use crate::player::{palette_source_for, PaletteSource, PlaybackEvent, Player};
use crate::prep::PrepService;
use crate::render::{CpuRenderer, Frame, FrameRenderer, GraphicsInfo, RenderError, RendererKind};
use crate::scene::{ActiveTransition, WallpaperSnapshot};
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

struct QueuedPlaybackFrame {
    image: Arc<Decoded>,
    pts_us: i64,
}

#[derive(Default)]
struct PlaybackRuntime {
    started: bool,
    origin: Option<Instant>,
    pending: VecDeque<QueuedPlaybackFrame>,
    next_due: Option<Instant>,
    error: Option<String>,
    frames_decoded: u64,
    frames_dropped: u64,
    frames_presented: u64,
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
    /// Immutable snapshot of the last activated destination (or seeded image).
    /// New transitions take their source from here, never from a later global
    /// query or a partially presented frame.
    latest_destination: Option<WallpaperSnapshot>,
    requested_workspace: Option<String>,
    incomplete: bool,
    needs_fallback_present: bool,
    retry_at: Option<Instant>,
    stall_since: Option<Instant>,
    last_frame_ready: bool,
    playing_path: Option<String>,
    playback: BTreeMap<String, PlaybackRuntime>,
    live_frames: HashMap<String, Arc<Frame>>,
    live_pending_present: bool,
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
            latest_destination: None,
            requested_workspace: None,
            incomplete: false,
            needs_fallback_present: false,
            retry_at: None,
            stall_since: None,
            last_frame_ready: true,
            playing_path: None,
            playback: BTreeMap::new(),
            live_frames: HashMap::new(),
            live_pending_present: false,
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
        let player_hook = on_ready.clone();
        let prep = PrepService::start(preparer, PREP_WORKERS, PREP_QUEUE_CAP, on_ready);
        if let Some(hook) = player_hook {
            player.set_wake_hook(hook);
        }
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
                let pending: Vec<PendingRequest> = out.pending.values().cloned().collect();
                let active: Vec<ActiveTransition> = std::mem::take(&mut out.active);
                out.pending.clear();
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
        let img = load(path)
            .ok()
            .or_else(|| media::probe(Path::new(path)).ok().map(|probe| probe.first))?;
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
        match media::probe(Path::new(path)) {
            Ok(probe) if probe.animated => {
                if !self.player.available() {
                    return Err(EngineError::Player(player::PlayerError::Missing));
                }
                Ok(())
            }
            // A static frame decoded by FFmpeg is valid even when the image
            // crate lacks that still format.
            Ok(_) => Ok(()),
            Err(_) => {
                if is_animated(path) {
                    if !self.player.available() {
                        return Err(EngineError::Player(player::PlayerError::Missing));
                    }
                    return Ok(());
                }
                decode::validate(path)?;
                Ok(())
            }
        }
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
                    out.presented_frame = Some(Arc::clone(&frame));
                    out.presented_palette_path = PathBuf::from(path);
                    let snapshot = WallpaperSnapshot {
                        path: path.to_string(),
                        workspace: Some(workspace.to_string()),
                        workspace_id: Some(workspace),
                        animated: false,
                        palette_path: PathBuf::from(path),
                        frame,
                    };
                    out.latest_destination = Some(snapshot.clone());
                    if out.completed_top.is_none() {
                        out.completed_top = Some(CompletedLayer {
                            sequence_id: 0,
                            snapshot,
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

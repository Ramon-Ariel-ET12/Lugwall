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
mod engine_assets;
mod engine_compat;
mod engine_composition;
mod engine_controls;
mod engine_fallback;
mod engine_playback;
mod engine_submit;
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
#[cfg(test)]
mod tests;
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

/// Prepared source media kept warm (bounded by both entry count and bytes).
const PRELOADED_CAP: usize = 8;
const PRELOADED_BYTES_CAP: usize = 8 * 1024 * 1024;
/// Startup warming only decodes a handful of assignments so a large assignment
/// file does not churn the whole set before the first paint.
const PRELOAD_WARM_CAP: usize = 4;
/// Cover-fitted frames kept warm (bounded by bytes so 4K frames cannot pin
/// hundreds of MiB; enough entries for a typical multi-workspace set).
const FRAME_CACHE_CAP: usize = 8;
const FRAME_CACHE_BYTES_CAP: usize = 48 * 1024 * 1024;
/// Maximum concurrently animating transitions on one output. Started
/// transitions are never cancelled to make room; extra prepared requests wait
/// in the ordered admission queue until an active slot is released.
pub const MAX_ACTIVE_TRANSITIONS_PER_OUTPUT: usize = 16;
/// Byte budget for frames reserved by active transitions on one output
/// (destination frame, render targets and blur intermediates). The count cap
/// above still applies; at 1080p this admits roughly five simultaneous
/// transitions, at 4K one, instead of allowing 16 full-frame targets.
pub const MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT: usize = 128 * 1024 * 1024;
/// Maximum decoded bytes retained by prepared-but-unadmitted requests on one
/// output. Requests beyond the budget stay in the ordered queue and are
/// decoded when an earlier request is admitted/released.
const MAX_PENDING_PREPARED_BYTES_PER_OUTPUT: usize = 64 * 1024 * 1024;
/// Maximum prepared/preparing requests queued behind the active transitions of
/// one output. Overflow is explicit backpressure (reported and counted), never
/// silent replacement of a running transition.
pub const MAX_PENDING_REQUESTS_PER_OUTPUT: usize = 64;
/// Number of background media preparation workers. Two workers keep the
/// async decode pipeline responsive while bounding per-thread decode arenas.
pub const PREP_WORKERS: usize = 2;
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

/// Insertion-ordered cache with a hard entry cap and an optional byte budget.
/// The oldest entry is evicted until both limits hold; a single value larger
/// than the byte cap is still admitted alone so a frame is never uncacheable.
#[derive(Debug)]
struct Bounded<V> {
    cap: usize,
    byte_cap: usize,
    bytes: usize,
    map: HashMap<FrameKey, (V, usize)>,
    order: VecDeque<FrameKey>,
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

fn prepared_bytes(media: &PreparedMedia) -> usize {
    media.image.as_ref().map_or(0, |image| image.rgba.len())
}

fn frame_bytes(frame: &Frame) -> usize {
    match frame {
        Frame::Cpu(bytes) => bytes.len(),
        #[cfg(feature = "gpu")]
        Frame::Gpu(tex) => (tex.width() as usize)
            .saturating_mul(tex.height() as usize)
            .saturating_mul(4),
    }
}

impl<V: Clone> Bounded<V> {
    fn new(cap: usize, byte_cap: usize) -> Self {
        Self {
            cap,
            byte_cap,
            bytes: 0,
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
        }
    }

    fn get(&self, key: &FrameKey) -> Option<V> {
        self.map.get(key).map(|(value, _)| value.clone())
    }

    fn contains(&self, key: &FrameKey) -> bool {
        self.map.contains_key(key)
    }

    fn evict(&mut self) {
        while self.map.len() > self.cap || (self.bytes > self.byte_cap && self.map.len() > 1) {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, weight)) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(weight);
            }
        }
    }

    fn insert(&mut self, key: FrameKey, value: V, weight: usize) {
        if let Some((slot, old_weight)) = self.map.get_mut(&key) {
            self.bytes = self.bytes.saturating_sub(*old_weight);
            *slot = value;
            *old_weight = weight;
            self.bytes = self.bytes.saturating_add(weight);
            self.evict();
            return;
        }
        self.map.insert(key.clone(), (value, weight));
        self.order.push_back(key);
        self.bytes = self.bytes.saturating_add(weight);
        self.evict();
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn bytes(&self) -> usize {
        self.bytes
    }

    fn map_clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.bytes = 0;
    }

    fn retain(&mut self, keep: impl Fn(&FrameKey) -> bool) {
        let mut removed = 0usize;
        self.map.retain(|key, (_, weight)| {
            if keep(key) {
                true
            } else {
                removed = removed.saturating_add(*weight);
                false
            }
        });
        self.order.retain(|key| keep(key));
        self.bytes = self.bytes.saturating_sub(removed);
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
    /// A preparation job has been submitted and its result is in flight.
    prep_scheduled: bool,
    /// Budget reserved for the in-flight job while it is queued/preparing.
    prep_bytes: usize,
    /// Actual decoded bytes retained once `prepared` holds an image.
    prepared_bytes: usize,
    /// Observed decoded size for a result that did not fit the pending budget;
    /// prevents immediate re-submission until room exists.
    deferred_hint: usize,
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
    pending_prepared_bytes: usize,
    pending_prep_scheduled_bytes: usize,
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
            pending_prepared_bytes: 0,
            pending_prep_scheduled_bytes: 0,
        }
    }

    fn remove_pending(&mut self, sequence_id: u64) -> Option<PendingRequest> {
        let pending = self.pending.remove(&sequence_id)?;
        if pending.prep_scheduled {
            self.pending_prep_scheduled_bytes = self
                .pending_prep_scheduled_bytes
                .saturating_sub(pending.prep_bytes);
        }
        self.pending_prepared_bytes = self
            .pending_prepared_bytes
            .saturating_sub(pending.prepared_bytes);
        Some(pending)
    }

    fn clear_pending(&mut self) -> Vec<PendingRequest> {
        let pending: Vec<PendingRequest> =
            std::mem::take(&mut self.pending).into_values().collect();
        self.pending_prepared_bytes = 0;
        self.pending_prep_scheduled_bytes = 0;
        pending
    }

    fn active_reserved_bytes(&self) -> usize {
        self.active
            .iter()
            .map(|t| t.reserved_bytes)
            .fold(0usize, usize::saturating_add)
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
    preloaded: RwLock<Bounded<PreparedMedia>>,
    poster_dir: PathBuf,
    player: Arc<dyn Player>,
    preparer: Arc<dyn Preparer>,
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
        let prep = PrepService::start(
            Arc::clone(&preparer),
            PREP_WORKERS,
            PREP_QUEUE_CAP,
            on_ready,
        );
        if let Some(hook) = player_hook {
            player.set_wake_hook(hook);
        }
        Ok(Self {
            assignments: Mutex::new(Assignments::load(dir)?),
            preloaded: RwLock::new(Bounded::new(PRELOADED_CAP, PRELOADED_BYTES_CAP)),
            poster_dir,
            player,
            preparer,
            backend,
            renderer: RwLock::new(renderer),
            graphics: RwLock::new(graphics),
            transition: Mutex::new(TransitionSettings::default()),
            sizes: Mutex::new(HashMap::new()),
            frame_cache: Mutex::new(Bounded::new(FRAME_CACHE_CAP, FRAME_CACHE_BYTES_CAP)),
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
                let pending = out.clear_pending();
                let active: Vec<ActiveTransition> = std::mem::take(&mut out.active);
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

fn direction_for(from: Option<i32>, to: i32) -> Direction {
    transition::direction_for(from, to)
}

/// Reserve the display frames a transition can hold while active: its own
/// destination snapshot plus render target(s). A blur transition also keeps a
/// full-size blurred old frame. Instant cuts share the cached destination.
pub(crate) fn active_frame_reservation(
    width: u32,
    height: u32,
    effect: Effect,
    instant: bool,
) -> usize {
    let frame = decode::checked_frame_bytes(width, height).unwrap_or(0);
    if instant {
        frame
    } else {
        let targets = if effect == Effect::Blur { 4 } else { 3 };
        frame.saturating_mul(targets)
    }
}

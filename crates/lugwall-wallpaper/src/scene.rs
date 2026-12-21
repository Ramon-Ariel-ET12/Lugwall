//! Public request, event and diagnostic types for the transition engine.
//!
//! Workspace request ordering determines each request's immutable source and
//! destination snapshots. Animation lifecycles are independent: concurrent
//! transitions progress from their own clocks and may complete or be evicted
//! without resetting another active transition.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::render::Frame;
use crate::transition::{Direction, Easing, Effect};

/// Lifecycle of a transition. `Failed` is terminal and reserved for
/// unrecoverable renderer/presentation failures and output removal/shutdown;
/// `Discarded` is terminal and records eviction by the concurrency guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionState {
    Created,
    Running,
    Completed,
    Discarded,
    Failed,
    Released,
}

/// Why a request was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    /// A Hyprland workspace event captured at ingestion.
    Workspace,
    /// Explicit `wallpaper.set`/`lugwall set`.
    Set,
    /// Ephemeral preview.
    Preview,
    /// Forced first paint on daemon startup.
    Startup,
    /// Forced Cut correction after the compositor's workspace animation.
    Reassert,
}

/// Immutable snapshot of a workspace event captured at ingestion.
#[derive(Debug, Clone)]
pub struct WorkspaceEvent {
    pub sequence_id: u64,
    pub output_id: String,
    pub workspace_id: i32,
    pub workspace: String,
    pub received_at: Instant,
}

/// A request to put `path` on `output_id`. The engine resolves no workspace
/// identity from global state later: the captured fields travel with the job.
#[derive(Debug, Clone)]
pub struct PaintRequest {
    pub sequence_id: u64,
    pub output_id: String,
    pub workspace: Option<String>,
    pub workspace_id: Option<i32>,
    pub path: String,
    pub effect: Effect,
    /// Explicit direction, or `None` to derive from the previous destination
    /// workspace at ordered activation time.
    pub direction: Option<Direction>,
    pub duration_ms: u64,
    pub easing: Easing,
    pub kind: RequestKind,
    /// Persist this path as the assignment for `(output, workspace)` once
    /// preparation succeeds and the transition is admitted.
    pub persist_assignment: bool,
    /// Original event timestamp when the request came from a workspace event.
    pub received_at: Option<Instant>,
}

/// What `set_wallpaper` / preparation produced for the application layer.
#[derive(Debug, Clone, Serialize)]
pub struct SetOutcome {
    pub monitor: String,
    pub workspace: String,
    pub path: PathBuf,
    pub animated: bool,
    /// Image the color engine should use (still path or poster path).
    pub palette_path: PathBuf,
}

/// State of one request result tracked for waiters and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestState {
    Prepared,
    Completed,
    Discarded,
    Failed,
}

/// Result attached to a request sequence. `Prepared` carries the media outcome
/// as soon as the request is admitted; `Completed`/`Discarded`/`Failed` refine
/// it once the transition reaches its terminal state.
#[derive(Debug, Clone, Serialize)]
pub struct RequestResult {
    pub sequence_id: u64,
    pub output_id: String,
    pub workspace: Option<String>,
    pub workspace_id: Option<i32>,
    pub path: String,
    pub state: RequestState,
    pub outcome: Option<SetOutcome>,
    pub error: Option<String>,
    pub kind: RequestKind,
}

/// Structured transition/request lifecycle event emitted by a step.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    RequestPrepared {
        sequence_id: u64,
        output_id: String,
        workspace: Option<String>,
        workspace_id: Option<i32>,
        path: String,
        animated: bool,
        palette_path: PathBuf,
        kind: RequestKind,
    },
    TransitionStarted {
        sequence_id: u64,
        output_id: String,
        source_workspace: Option<String>,
        destination_workspace: Option<String>,
        source_workspace_id: Option<i32>,
        destination_workspace_id: Option<i32>,
        source_path: String,
        destination_path: String,
        effect: Effect,
        easing: Easing,
        direction: Direction,
        duration_ms: u64,
        kind: RequestKind,
        admitted_at: Instant,
        received_at: Option<Instant>,
        prep_started_at: Option<Instant>,
        prep_finished_at: Option<Instant>,
        prep_duration: Option<std::time::Duration>,
    },
    TransitionCompleted {
        sequence_id: u64,
        output_id: String,
        source_workspace: Option<String>,
        destination_workspace: Option<String>,
        source_workspace_id: Option<i32>,
        destination_workspace_id: Option<i32>,
        source_path: String,
        destination_path: String,
        palette_path: PathBuf,
        animated: bool,
        kind: RequestKind,
        admitted_at: Instant,
        received_at: Option<Instant>,
        prep_started_at: Option<Instant>,
        prep_finished_at: Option<Instant>,
        prep_duration: Option<std::time::Duration>,
        started_at: Option<Instant>,
        completed_at: Instant,
        rendered_frames: u32,
        composited_frames: u32,
        occluded_frames: u32,
        presented_frames: u32,
        terminal_frame_rendered: bool,
        progress: f64,
    },
    TransitionFailed {
        sequence_id: u64,
        output_id: String,
        destination_workspace: Option<String>,
        destination_workspace_id: Option<i32>,
        destination_path: String,
        error: String,
    },
    /// The concurrency guard discarded the oldest active transition to make
    /// room for a newer prepared transition. Its resources were released.
    TransitionDiscarded {
        sequence_id: u64,
        output_id: String,
        destination_workspace: Option<String>,
        destination_workspace_id: Option<i32>,
        destination_path: String,
        reason: String,
    },
    TransitionReleased {
        sequence_id: u64,
        output_id: String,
    },
    RequestFailed {
        sequence_id: u64,
        output_id: String,
        workspace: Option<String>,
        workspace_id: Option<i32>,
        path: String,
        error: String,
        kind: RequestKind,
    },
    /// The newest completed destination for an output changed. Theme/palette
    /// work follows this event, never an older transition that finished late.
    WallpaperCommitted {
        sequence_id: u64,
        output_id: String,
        workspace: Option<String>,
        workspace_id: Option<i32>,
        path: String,
        palette_path: PathBuf,
        animated: bool,
        presented: bool,
        kind: RequestKind,
    },
}

/// Result of `Engine::step_presentations`.
#[derive(Debug, Default)]
pub struct StepReport {
    pub events: Vec<EngineEvent>,
    pub active_transitions: usize,
    pub pending_requests: usize,
}

/// Counters accumulated since engine creation.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EngineCounters {
    pub started_transitions: u64,
    pub completed_transitions: u64,
    pub discarded_transitions: u64,
    pub failed_transitions: u64,
    pub released_transitions: u64,
    pub prepared_requests: u64,
    pub failed_requests: u64,
    pub dropped_events: u64,
    pub stale_events: u64,
    pub unmapped_events: u64,
    pub overload_events: u64,
    pub max_concurrent_transitions: usize,
    pub max_pending_requests: usize,
    pub composited_frames: u64,
    pub occluded_frames: u64,
    pub presented_frames: u64,
    pub backpressure_retries: u64,
    pub gpu_fallbacks: u64,
    pub playback_frames_decoded: u64,
    pub playback_frames_dropped: u64,
    pub playback_frames_presented: u64,
    pub playback_errors: u64,
}

/// Diagnostic view of one live transition.
#[derive(Debug, Clone, Serialize)]
pub struct TransitionDiagnostics {
    pub sequence_id: u64,
    pub output_id: String,
    pub source_workspace: Option<String>,
    pub destination_workspace: Option<String>,
    pub source_workspace_id: Option<i32>,
    pub destination_workspace_id: Option<i32>,
    pub source_wallpaper: String,
    pub destination_wallpaper: String,
    #[serde(skip)]
    pub started_at: Option<Instant>,
    pub started_at_ms: u64,
    pub admitted_at_ms: u64,
    pub received_at_ms: u64,
    pub prep_started_at_ms: u64,
    pub prep_finished_at_ms: u64,
    pub prep_duration_ms: f64,
    pub event_to_first_visible_ms: f64,
    pub admission_to_first_submit_ms: f64,
    pub first_submit_to_present_ms: f64,
    pub visible_duration_ms: f64,
    pub duration_ms: u64,
    pub current_progress: f64,
    pub lifecycle_state: TransitionState,
    pub effect: String,
    pub easing: String,
    pub direction: String,
    pub rendered_frames: u32,
    pub composited_frames: u32,
    pub occluded_frames: u32,
    pub presented_frames: u32,
    pub terminal_frame_rendered: bool,
    pub last_frame_at_ms: u64,
    pub next_due_ms: u64,
    pub last_frame_interval_ms: f64,
    pub max_frame_interval_ms: f64,
    pub request_kind: RequestKind,
}

/// Per-output diagnostic view.
#[derive(Debug, Clone, Default, Serialize)]
pub struct OutputDiagnostics {
    pub output_id: String,
    pub active_transitions: Vec<TransitionDiagnostics>,
    pub pending_transitions: usize,
    pub last_received_sequence: u64,
    pub last_activated_sequence: u64,
    pub last_completed_sequence: u64,
    pub requested_workspace: Option<String>,
    pub presented_workspace: Option<String>,
    pub presented_wallpaper: Option<String>,
    pub presented_sequence: Option<u64>,
    pub incomplete: bool,
    pub frame_callback_ready: bool,
    pub presentation_backpressure: bool,
    pub playing_path: Option<String>,
    pub playback_paths: Vec<String>,
    pub playback_sessions: Vec<PlaybackSessionDiagnostics>,
    pub active_decoder_sessions: usize,
    /// Animated paths whose latest live frame is still owned by the engine
    /// (waiting for presentation or referenced by an active transition).
    pub live_frame_paths: Vec<String>,
    pub live_frame_bytes: usize,
    /// Wayland backend pool ownership for this output (zero for headless/test).
    pub live_shm_pool_bytes: u64,
    pub retired_shm_pool_bytes: u64,
    pub graveyard_shm_pool_bytes: u64,
    pub live_gpu_pool_bytes: u64,
    pub retired_gpu_pool_bytes: u64,
    pub graveyard_gpu_pool_bytes: u64,
    pub frame_callbacks_outstanding: usize,
    pub callback_timed_out: bool,
    pub playback_frames_decoded: u64,
    pub playback_frames_presented: u64,
    pub playback_frames_dropped: u64,
    pub playback_errors: Vec<String>,
    pub active_peak: usize,
    pub active_render_targets: usize,
    pub active_frame_bytes: usize,
    pub pending_prepared_bytes: usize,
    pub pending_prep_reserved_bytes: usize,
    pub playback_pending_frames: usize,
    pub playback_pending_bytes: usize,
}

/// Diagnostic view of one native playback session/path.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PlaybackSessionDiagnostics {
    pub path: String,
    pub started: bool,
    pub decoder_running: bool,
    pub frames_decoded: u64,
    pub frames_presented: u64,
    pub frames_dropped: u64,
    pub pending_frames: usize,
    pub pending_bytes: usize,
    pub last_frame_pts_us: Option<i64>,
    pub origin_ms: u64,
    pub next_due_ms: u64,
    pub error: Option<String>,
}

/// Complete engine runtime diagnostics.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EngineDiagnostics {
    pub outputs: BTreeMap<String, OutputDiagnostics>,
    pub counters: EngineCounters,
    pub prep_in_flight: usize,
}

/// Immutable snapshot of a wallpaper's identity and pixels. Frames are
/// reference-counted and never mutated after a transition receives them.
#[derive(Clone)]
pub(crate) struct WallpaperSnapshot {
    pub path: String,
    pub workspace: Option<String>,
    pub workspace_id: Option<i32>,
    pub animated: bool,
    pub palette_path: PathBuf,
    /// Pixels are only retained while a transition is active. Metadata
    /// snapshots stored after presentation leave this empty; the source is
    /// decoded lazily when a later non-instant transition needs it, so an idle
    /// static daemon keeps no full-resolution frame in memory.
    pub frame: Option<std::sync::Arc<Frame>>,
}

impl WallpaperSnapshot {
    /// Copy the identity/metadata without retaining any pixel buffer.
    pub fn metadata(&self) -> Self {
        Self {
            path: self.path.clone(),
            workspace: self.workspace.clone(),
            workspace_id: self.workspace_id,
            animated: self.animated,
            palette_path: self.palette_path.clone(),
            frame: None,
        }
    }
}

impl std::fmt::Debug for WallpaperSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WallpaperSnapshot")
            .field("path", &self.path)
            .field("workspace", &self.workspace)
            .field("animated", &self.animated)
            .field("has_frame", &self.frame.is_some())
            .finish()
    }
}

/// Private render state for one active transition.
pub(crate) struct ActiveTransition {
    pub sequence_id: u64,
    pub output_id: String,
    pub source: WallpaperSnapshot,
    pub destination: WallpaperSnapshot,
    pub effect: Effect,
    pub direction: Direction,
    pub easing: Easing,
    pub duration: std::time::Duration,
    /// When the transition resources were admitted/built.
    pub admitted_at: Instant,
    /// Visible animation clock. `None` until the first frame is successfully
    /// presented (or, for a layer that is already occluded by a newer opaque
    /// transition, when its first rendered frame becomes occluded). Never set
    /// from queueing, preparation or construction time.
    pub started_at: Option<Instant>,
    pub received_at: Option<Instant>,
    pub prep_started_at: Option<Instant>,
    pub prep_finished_at: Option<Instant>,
    pub prep_duration: Option<std::time::Duration>,
    pub first_submit_at: Option<Instant>,
    pub first_presented_at: Option<Instant>,
    pub state: TransitionState,
    pub width: u32,
    pub height: u32,
    /// Renderer job, present until the transition reaches completion or fails.
    pub render: Option<Box<dyn crate::render::FrameTransition>>,
    /// Latest rendered frame owned by this transition.
    pub front: Option<std::sync::Arc<Frame>>,
    /// Reusable scratch frame for rendering the next sample.
    pub scratch: Option<Frame>,
    /// Previous front kept alive until its presentation reference drops, so it
    /// can become the next scratch target without allocating every frame.
    pub recycle: Option<std::sync::Arc<Frame>>,
    pub next_due: Instant,
    /// True once the progress-1.0 (or instant Cut) frame was generated. This
    /// is distinct from lifecycle completion: a top transition still has to
    /// present it, while an occluded transition can release after rendering.
    pub terminal_frame_rendered: bool,
    /// True when the current `front` frame reached the backend.
    pub front_presented: bool,
    pub rendered_frames: u32,
    pub composited_frames: u32,
    pub occluded_frames: u32,
    pub presented_frames: u32,
    pub last_frame_at: Option<Instant>,
    pub last_presented_at: Option<Instant>,
    pub last_frame_interval: Option<std::time::Duration>,
    pub max_frame_interval: Option<std::time::Duration>,
    pub last_reported_progress: f64,
    pub request_kind: RequestKind,
    /// Bytes reserved against the output's active-transition frame budget while
    /// this transition is alive (destination plus render/blur targets).
    pub reserved_bytes: usize,
}

impl ActiveTransition {
    pub fn raw_progress(&self, now: Instant) -> f64 {
        if self.duration.is_zero() {
            return 1.0;
        }
        let Some(started_at) = self.started_at else {
            return 0.0;
        };
        let elapsed = now.saturating_duration_since(started_at);
        (elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(0.0, 1.0)
    }

    pub fn next_sample_deadline(&self, now: Instant) -> Instant {
        let duration = self.duration;
        if duration.is_zero() {
            return now;
        }
        let Some(started_at) = self.started_at else {
            return now;
        };
        let elapsed = now.saturating_duration_since(started_at);
        if elapsed >= duration {
            return started_at + duration;
        }
        let period = crate::transition::frame_period();
        let next_slot = (elapsed.as_nanos() / period.as_nanos().max(1)) as u64 + 1;
        let due = started_at + period * (next_slot as u32).min(100_000);
        due.min(started_at + duration)
    }

    /// Pure time-based progress; lifecycle transitions are applied by the
    /// engine when the clock reaches a boundary.
    pub fn progress_at(&self, now: Instant) -> f64 {
        self.raw_progress(now)
    }

    /// Record one successfully presented frame for frame-interval diagnostics.
    pub fn note_presented(&mut self, now: Instant) {
        if let Some(previous) = self.last_presented_at {
            let interval = now.saturating_duration_since(previous);
            self.last_frame_interval = Some(interval);
            self.max_frame_interval = Some(match self.max_frame_interval {
                Some(existing) => existing.max(interval),
                None => interval,
            });
        }
        self.last_presented_at = Some(now);
        self.presented_frames = self.presented_frames.saturating_add(1);
    }

    pub fn diagnostics(&self, now: Instant, epoch: Instant) -> TransitionDiagnostics {
        let rel_ms = |at: Instant| at.saturating_duration_since(epoch).as_millis() as u64;
        let started_ms = self.started_at.map(rel_ms).unwrap_or(0);
        let prep_duration_ms = self
            .prep_duration
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let event_to_first_visible_ms = match (self.received_at, self.first_presented_at) {
            (Some(received), Some(presented)) => {
                presented.saturating_duration_since(received).as_secs_f64() * 1000.0
            }
            _ => 0.0,
        };
        let admission_to_first_submit_ms = self
            .first_submit_at
            .map(|at| at.saturating_duration_since(self.admitted_at).as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        let first_submit_to_present_ms = match (self.first_submit_at, self.first_presented_at) {
            (Some(submit), Some(presented)) => {
                presented.saturating_duration_since(submit).as_secs_f64() * 1000.0
            }
            _ => 0.0,
        };
        let visible_duration_ms = self
            .started_at
            .map(|start| now.saturating_duration_since(start).as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        TransitionDiagnostics {
            sequence_id: self.sequence_id,
            output_id: self.output_id.clone(),
            source_workspace: self.source.workspace.clone(),
            destination_workspace: self.destination.workspace.clone(),
            source_workspace_id: self.source.workspace_id,
            destination_workspace_id: self.destination.workspace_id,
            source_wallpaper: self.source.path.clone(),
            destination_wallpaper: self.destination.path.clone(),
            started_at: self.started_at,
            started_at_ms: started_ms,
            admitted_at_ms: rel_ms(self.admitted_at),
            received_at_ms: self.received_at.map(rel_ms).unwrap_or(0),
            prep_started_at_ms: self.prep_started_at.map(rel_ms).unwrap_or(0),
            prep_finished_at_ms: self.prep_finished_at.map(rel_ms).unwrap_or(0),
            prep_duration_ms,
            event_to_first_visible_ms,
            admission_to_first_submit_ms,
            first_submit_to_present_ms,
            visible_duration_ms,
            duration_ms: self.duration.as_millis() as u64,
            current_progress: self.progress_at(now),
            lifecycle_state: self.state,
            effect: self.effect.name().into(),
            easing: self.easing.name().into(),
            direction: match self.direction {
                Direction::Forward => "forward",
                Direction::Backward => "backward",
                Direction::Flat => "flat",
            }
            .into(),
            rendered_frames: self.rendered_frames,
            composited_frames: self.composited_frames,
            occluded_frames: self.occluded_frames,
            presented_frames: self.presented_frames,
            terminal_frame_rendered: self.terminal_frame_rendered,
            last_frame_at_ms: self
                .last_frame_at
                .map(|at| at.saturating_duration_since(epoch).as_millis() as u64)
                .unwrap_or(0),
            next_due_ms: self.next_due.saturating_duration_since(epoch).as_millis() as u64,
            last_frame_interval_ms: self
                .last_frame_interval
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0),
            max_frame_interval_ms: self
                .max_frame_interval
                .map(|d| d.as_secs_f64() * 1000.0)
                .unwrap_or(0.0),
            request_kind: self.request_kind,
        }
    }
}

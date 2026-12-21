//! Live layer-shell backend (feature `live`).
//!
//! Layer-shell surfaces are created on the paint thread (`wl_compositor` /
//! `zwlr_layer_shell_v1`), with connector names from `zxdg_output_v1` and
//! sizes from `wl_output`. Two presentation paths share one surface:
//!
//! * **wl_shm** fallback: triple-buffered ARGB8888 memfd pools written with
//!   `pwrite`; a `wl_buffer.release` marks its slot reusable.
//! * **DMA-BUF** (feature `gpu`): the GPU renderer's texture is copied into
//!   triple-buffered linear/tiled DRM-format-modifier buffers exported by
//!   `lugwall-gpu` and imported through `zwp_linux_dmabuf_v1`. When the
//!   compositor advertises `wp_linux_drm_syncobj_manager_v1` and a DRM syncobj
//!   timeline can be opened, each commit uses explicit acquire/release timeline
//!   points (separate acquire timeline and per-slot release timelines, as the
//!   protocol requires); otherwise implicit DMA-BUF synchronization with
//!   `wl_buffer.release` is used.
//!
//! Frame pacing is the caller's job (wall-clock deadlines); this module only
//! guarantees it never overwrites a buffer the compositor is still sampling.
//! `draw`/`draw_gpu` pick a free slot, waiting up to `SLOT_WAIT` (3 ms) before
//! returning an error so the caller can fall back instead of reusing an
//! in-flight buffer.

use std::collections::HashMap;
use std::os::unix::io::{AsFd, AsRawFd};
#[cfg(feature = "gpu")]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "gpu")]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wayland_client::{
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool,
        wl_surface,
    },
    Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
#[cfg(feature = "gpu")]
use wayland_protocols::wp::linux_drm_syncobj::v1::client::{
    wp_linux_drm_syncobj_manager_v1, wp_linux_drm_syncobj_surface_v1,
    wp_linux_drm_syncobj_timeline_v1,
};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

use crate::SurfaceBackend;

struct Output {
    /// Stable identity across registry churn (used by buffer-release tags, which
    /// must not follow a Vec index after an output is removed).
    id: u64,
    /// Monotonic buffer-generation epoch per output. Never reset by surface
    /// destruction/Closed, so graveyard and live pools can never collide.
    next_generation: u64,
    /// Registry name, so `global_remove` can find this output.
    global_name: u32,
    wl: wl_output::WlOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    name: Option<String>,
    width: u32,
    height: u32,
    surface: Option<wl_surface::WlSurface>,
    layer: Option<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1>,
    configured: bool,
    /// Output-owned frame callback sequence: every commit asks for one
    /// `wl_surface.frame` callback; `frame_ready` opens only after it fires or
    /// the bounded fallback elapses. Transitions never own this state.
    callback_seq: u64,
    callback_pending: bool,
    callback_done: bool,
    callback_pending_since: Option<Instant>,
    /// A callback timed out and fallback pacing is active. No new callback is
    /// armed until the outstanding one finally arrives, bounding server-side
    /// callback objects to one per output.
    callback_timed_out: bool,
    /// Persistent triple-buffered SHM backing store (`SLOTS = 3`). Creating a
    /// pool and buffer per animation frame is both slow (~2.5 s for a 21-frame
    /// slide) and incorrect: a buffer destroyed right after commit may be
    /// dropped by the compositor, so its frame callback never arrives.
    shm: Option<ShmSlots>,
    /// Previous-size pools kept alive until the compositor releases them.
    retired_shm: Vec<ShmSlots>,
    #[cfg(feature = "gpu")]
    gpu_slots: Option<GpuSlots>,
    #[cfg(feature = "gpu")]
    retired_gpu: Vec<GpuSlots>,
    #[cfg(feature = "gpu")]
    gpu_disabled: bool,
    #[cfg(feature = "gpu")]
    sync: Option<ExplicitSync>,
    closed: bool,
}

/// Frame slots inside one shared-memory pool, reused across every animation.
const SLOTS: usize = 3;

/// If a compositor never delivers the output's frame callback (wedged display,
/// minimized output, protocol edge), pacing falls back after this bound instead
/// of freezing every active transition forever.
const FRAME_CALLBACK_FALLBACK: Duration = Duration::from_millis(50);

/// `wl_callback` user data: which output/generation a frame callback belongs to.
#[derive(Clone, Copy, Debug)]
struct FrameCallbackTag {
    output_id: u64,
    seq: u64,
}

struct ShmSlots {
    file: std::fs::File,
    pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; SLOTS],
    /// Slot is sampling-capable again (compositor sent `release`).
    released: [bool; SLOTS],
    next: usize,
    width: u32,
    height: u32,
    /// Bumped on every pool rebuild so late releases cannot free a new slot.
    generation: u64,
}

/// `wl_buffer` user data: which output/slot a release belongs to.
#[derive(Clone, Copy, Debug)]
struct SlotTag {
    /// [`Output::id`], not a Vec index: removing a global must not redirect a
    /// late release to whichever output now occupies that index.
    output_id: u64,
    slot: usize,
    generation: u64,
    gpu: bool,
}

fn destroy_shm_slots(old: ShmSlots) {
    for buffer in old.buffers {
        buffer.destroy();
    }
    old.pool.destroy();
}

#[cfg(feature = "gpu")]
fn destroy_gpu_slots(mut old: GpuSlots) {
    for slot in old.slots.drain(..) {
        slot.buffer.destroy();
    }
}

#[cfg(feature = "gpu")]
fn gpu_slots_free(old: &GpuSlots) -> bool {
    match &old.sync {
        Some(shared) => old.slots.iter().enumerate().all(|(slot_idx, slot)| {
            match shared.release.get(slot_idx) {
                Some(timeline) => slot_reusable(slot.released, slot.release_point, true, |p| {
                    shared
                        .drm
                        .signaled(timeline.handle, p)
                        .map_err(|e| format!("drm syncobj wait: {e}"))
                })
                .unwrap_or(false),
                None => false,
            }
        }),
        None => old.slots.iter().all(|slot| {
            slot_reusable(slot.released, slot.release_point, false, |_| Ok(false)).unwrap_or(false)
        }),
    }
}

#[cfg(feature = "gpu")]
fn slot_reusable(
    released: bool,
    release_point: Option<u64>,
    explicit: bool,
    signaled: impl FnOnce(u64) -> Result<bool, String>,
) -> Result<bool, String> {
    if explicit {
        // While a wp_linux_drm_syncobj_surface_v1 is attached, wl_buffer.release
        // delivery is undefined; only the slot's release timeline point matters.
        match release_point {
            None => Ok(true),
            Some(point) => signaled(point),
        }
    } else {
        let _ = signaled;
        Ok(released)
    }
}

fn free_shm_slot(released: &[bool; SLOTS], next: usize) -> Option<usize> {
    (0..SLOTS)
        .map(|offset| (next + offset) % SLOTS)
        .find(|&slot| released[slot])
}

fn checked_i32(value: usize, what: &str) -> Result<i32, String> {
    i32::try_from(value).map_err(|_| format!("{what} {value} does not fit in a Wayland i32"))
}

fn surface_damage(surface: &wl_surface::WlSurface, x: i32, y: i32, width: i32, height: i32) {
    if surface.version() >= 4 {
        surface.damage_buffer(x, y, width, height);
    } else {
        surface.damage(x, y, width, height);
    }
}

#[derive(Clone, Debug, Default)]
struct DmabufTranche {
    device: Option<u64>,
    /// Format + modifier pairs in compositor preference order.
    formats: Vec<(u32, u64)>,
}

fn dmabuf_modifiers_for_devices(
    state: &State,
    format: u32,
    device_filter: Option<&[u64]>,
) -> Vec<u64> {
    // `create_immed` is only available from v2; advertising DMA-BUF for a v1
    // compositor would select GPU only to fail slot creation on first paint.
    if state.dmabuf_version < 2 {
        return Vec::new();
    }
    let mut result: Vec<u64> = Vec::new();
    let push_modifier = |result: &mut Vec<u64>, modifier: u64| {
        // DRM_FORMAT_MOD_INVALID means implicit/linear allocation, not an
        // explicit modifier token.
        let modifier = if modifier == u64::MAX { 0 } else { modifier };
        if !result.contains(&modifier) {
            result.push(modifier);
        }
    };
    let collect = |filter: Option<&[u64]>, result: &mut Vec<u64>| {
        for tranche in &state.feedback_tranches {
            if let (Some(filter), Some(device)) = (filter, tranche.device) {
                if !filter.is_empty() && !filter.contains(&device) {
                    continue;
                }
            }
            for (fmt, modifier) in &tranche.formats {
                if *fmt == format {
                    push_modifier(result, *modifier);
                }
            }
        }
    };
    collect(device_filter, &mut result);
    if result.is_empty() && device_filter.is_some_and(|filter| !filter.is_empty()) {
        // The compositor may advertise only a device-less or main-device
        // tranche; fall back to the unrestricted order rather than losing all
        // DMA-BUF support.
        collect(None, &mut result);
    }
    if let Some(legacy) = state.dmabuf_formats.get(&format) {
        if legacy.is_empty() {
            // A v2/v3 compositor advertising only the format supports the
            // implicit modifier; try linear tiling if the GPU exports it.
            push_modifier(&mut result, 0);
        } else {
            for modifier in legacy {
                push_modifier(&mut result, *modifier);
            }
        }
    }
    result
}

fn dmabuf_modifiers_for(state: &State, format: u32) -> Vec<u64> {
    dmabuf_modifiers_for_devices(state, format, None)
}

/// One DMA-BUF buffer slot attached to a wl_buffer.
#[cfg(feature = "gpu")]
struct GpuSlot {
    dmabuf: lugwall_gpu::DmaBufTexture,
    buffer: wl_buffer::WlBuffer,
    released: bool,
    release_point: Option<u64>,
}

/// Persistent triple-buffered DMA-BUF store, analogous to [`ShmSlots`].
///
/// Each generation pins the explicit-sync timeline session it was committed
/// with. When a resize or surface reset retires these slots, their release
/// points stay attached to this session's release timelines; they are never
/// compared against a freshly created session that restarts its points at 1.
#[cfg(feature = "gpu")]
struct GpuSlots {
    slots: Vec<GpuSlot>,
    next: usize,
    width: u32,
    height: u32,
    generation: u64,
    sync: Option<Arc<SyncShared>>,
}

/// Negotiated GPU presentation state on this connection.
#[cfg(feature = "gpu")]
struct GpuIntegration {
    gpu: lugwall_gpu::Gpu,
    modifier: u64,
    explicit: bool,
    drm: Option<std::sync::Arc<DrmDevice>>,
}

/// Minimal DRM syncobj interface used for explicit Wayland synchronization
/// (`linux-drm-syncobj-v1`). Only the four ioctls needed are implemented.
#[cfg(feature = "gpu")]
use drm_syncobj::Device as DrmDevice;

#[cfg(feature = "gpu")]
struct SyncTimeline {
    handle: u32,
    proxy: wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
    next_point: AtomicU64,
}

/// Timeline session shared by the current surface sync and every retired slot
/// committed under it. The refcount keeps release timelines alive until the
/// last buffer referencing them has been released or reaped.
#[cfg(feature = "gpu")]
struct SyncShared {
    drm: Arc<DrmDevice>,
    /// Timeline for acquire points; never doubles as a release timeline.
    acquire: SyncTimeline,
    /// One separate release timeline per buffer slot: signaling a point on one
    /// slot's timeline can never release another slot (protocol requirement).
    release: Vec<SyncTimeline>,
}

#[cfg(feature = "gpu")]
impl Drop for SyncShared {
    fn drop(&mut self) {
        self.acquire.proxy.destroy();
        let _ = self.drm.destroy(self.acquire.handle);
        for timeline in &self.release {
            timeline.proxy.destroy();
            let _ = self.drm.destroy(timeline.handle);
        }
    }
}

#[cfg(feature = "gpu")]
struct ExplicitSync {
    surface_sync: wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
    shared: Arc<SyncShared>,
}

#[cfg(feature = "gpu")]
impl Drop for ExplicitSync {
    fn drop(&mut self) {
        self.surface_sync.destroy();
    }
}

struct State {
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    layer_shell: Option<zwlr_layer_shell_v1::ZwlrLayerShellV1>,
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    dmabuf_version: u32,
    /// Legacy advertised DRM format modifiers per DRM fourcc (v1–v3).
    dmabuf_formats: HashMap<u32, Vec<u64>>,
    /// Default DMA-BUF feedback object (v4+) and its parsed state.
    dmabuf_feedback: Option<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1>,
    feedback_table: Vec<(u32, u64)>,
    feedback_main_device: Option<u64>,
    feedback_tranches: Vec<DmabufTranche>,
    feedback_staging_main: Option<u64>,
    feedback_staging_tranches: Vec<DmabufTranche>,
    feedback_current: Option<DmabufTranche>,
    feedback_done: bool,
    roundtrip_done: bool,
    /// Formats advertised by wl_shm (ARGB8888 is required for our pools).
    shm_formats: Vec<u32>,
    #[cfg(feature = "gpu")]
    syncobj_mgr: Option<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1>,
    /// Set by a `zwp_linux_buffer_params_v1::failed` event during slot import.
    #[cfg(feature = "gpu")]
    gpu_import_failed: bool,
    outputs: Vec<Output>,
    next_output_id: u64,
    /// Detached buffer generations kept alive until the compositor releases
    /// them (global removal / layer-surface Closed). Dropping a wl_buffer does
    /// not prove the compositor stopped sampling its backing storage.
    graveyard_shm: Vec<(u64, ShmSlots)>,
    #[cfg(feature = "gpu")]
    graveyard_gpu: Vec<(u64, GpuSlots)>,
}

pub struct WaylandBackend {
    inner: Mutex<Live>,
}

struct Live {
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    ready: bool,
    #[cfg(feature = "gpu")]
    gpu: Option<GpuIntegration>,
}

impl WaylandBackend {
    pub fn connect() -> Result<Self, String> {
        let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
        let mut queue: wayland_client::EventQueue<State> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = State {
            compositor: None,
            shm: None,
            layer_shell: None,
            xdg_mgr: None,
            dmabuf: None,
            dmabuf_version: 0,
            dmabuf_formats: HashMap::new(),
            dmabuf_feedback: None,
            feedback_table: Vec::new(),
            feedback_main_device: None,
            feedback_tranches: Vec::new(),
            feedback_staging_main: None,
            feedback_staging_tranches: Vec::new(),
            feedback_current: None,
            feedback_done: false,
            roundtrip_done: false,
            shm_formats: Vec::new(),
            #[cfg(feature = "gpu")]
            syncobj_mgr: None,
            #[cfg(feature = "gpu")]
            gpu_import_failed: false,
            outputs: Vec::new(),
            next_output_id: 1,
            graveyard_shm: Vec::new(),
            #[cfg(feature = "gpu")]
            graveyard_gpu: Vec::new(),
        };
        let display = conn.display();
        display.get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("registry roundtrip: {e}"))?;
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("registry roundtrip: {e}"))?;
        if state.compositor.is_none() {
            return Err("compositor lacks wl_compositor".into());
        }
        if state.shm.is_none() {
            return Err("compositor lacks wl_shm".into());
        }
        if state.layer_shell.is_none() {
            return Err("compositor lacks zwlr_layer_shell_v1".into());
        }
        // Attach xdg-output objects so connector names arrive.
        if let Some(mgr) = state.xdg_mgr.clone() {
            for out in &mut state.outputs {
                if out.xdg.is_none() {
                    out.xdg = Some(mgr.get_xdg_output(&out.wl, &qh, ()));
                }
            }
            queue
                .roundtrip(&mut state)
                .map_err(|e| format!("xdg-output roundtrip: {e}"))?;
        }
        // One extra roundtrip so dmabuf format/modifier events advertised on
        // bind are collected before capability queries.
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("dmabuf roundtrip: {e}"))?;
        Ok(Self {
            inner: Mutex::new(Live {
                conn,
                queue,
                qh,
                state,
                ready: true,
                #[cfg(feature = "gpu")]
                gpu: None,
            }),
        })
    }
}

impl WaylandBackend {
    /// DRM format modifiers the compositor accepts for `format`, ordered by
    /// preference (feedback tranches first, then legacy format/modifier events).
    pub fn dmabuf_modifiers(&self, format: u32) -> Vec<u64> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        dmabuf_modifiers_for(&live.state, format)
    }

    /// Preferred DRM device identifiers (`dev_t`) advertised by the compositor
    /// (main device first, then feedback tranches).
    pub fn dmabuf_preferred_devices(&self) -> Vec<u64> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        let state = &live.state;
        let mut devices = Vec::new();
        if let Some(main) = state.feedback_main_device.or(state.feedback_staging_main) {
            devices.push(main);
        }
        for tranche in state
            .feedback_tranches
            .iter()
            .chain(state.feedback_staging_tranches.iter())
        {
            if let Some(device) = tranche.device {
                if !devices.contains(&device) {
                    devices.push(device);
                }
            }
        }
        devices
    }

    /// Compositor modifier order filtered to tranches targeting one of
    /// `gpu_devices` (empty/device-less entries stay eligible).
    pub fn dmabuf_modifiers_for_gpu(&self, format: u32, gpu_devices: &[u64]) -> Vec<u64> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        dmabuf_modifiers_for_devices(&live.state, format, Some(gpu_devices))
    }

    /// True when the compositor advertises explicit synchronization
    /// (`linux-drm-syncobj-v1`). Actual use also needs a GPU sync file.
    pub fn explicit_sync_supported(&self) -> bool {
        #[cfg(feature = "gpu")]
        {
            let live = crate::locks::lock(&self.inner);
            live.state.dmabuf.is_some() && live.explicit_sync_available()
        }
        #[cfg(not(feature = "gpu"))]
        {
            false
        }
    }

    /// Attach a GPU context for direct DMA-BUF presentation.
    ///
    /// The compositor must accept `modifier` for ARGB8888; otherwise this
    /// returns an error and the caller falls back to the CPU path.
    #[cfg(feature = "gpu")]
    pub fn attach_gpu(
        &self,
        gpu: lugwall_gpu::Gpu,
        modifier: u64,
        want_explicit: bool,
    ) -> Result<(), String> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        if live.state.dmabuf.is_none() {
            return Err("compositor lacks zwp_linux_dmabuf_v1".into());
        }
        let supported =
            dmabuf_modifiers_for(&live.state, lugwall_gpu::DRM_FORMAT_ARGB8888).contains(&modifier);
        if !supported {
            return Err(format!(
                "compositor does not accept DRM format modifier {modifier:#x} for ARGB8888"
            ));
        }
        let mut explicit = false;
        let mut drm = None;
        if want_explicit && live.state.syncobj_mgr.is_some() {
            // Only open the render node that the Vulkan physical device reports
            // via VK_EXT_physical_device_drm. Guessing another /dev/dri/renderD*
            // can bind explicit-sync timelines to a different GPU and trigger a
            // fatal `invalid_timeline` Wayland protocol error on multi-GPU systems.
            let preferred = gpu.info().render_node.clone();
            match preferred {
                Some(path) => match open_drm_device(Some(&path)) {
                    Ok(device) => {
                        drm = Some(std::sync::Arc::new(device));
                        explicit = true;
                    }
                    Err(e) => {
                        eprintln!(
                            "lugwall: explicit sync unavailable for {} ({e}); using implicit DMA-BUF synchronization",
                            path.display()
                        );
                    }
                },
                None => eprintln!(
                    "lugwall: explicit sync unavailable (GPU has no DRM render-node identity); using implicit DMA-BUF synchronization"
                ),
            }
        }
        live.gpu = Some(GpuIntegration {
            gpu,
            modifier,
            explicit,
            drm,
        });
        Ok(())
    }

    /// True when GPU frames are presented through DMA-BUF on this backend.
    #[cfg(feature = "gpu")]
    pub fn gpu_presentation_active(&self) -> bool {
        let live = crate::locks::lock(&self.inner);
        live.gpu.is_some()
    }

    pub fn explicit_sync_active(&self) -> bool {
        #[cfg(feature = "gpu")]
        {
            let live = crate::locks::lock(&self.inner);
            live.explicit_sync_active()
        }
        #[cfg(not(feature = "gpu"))]
        {
            false
        }
    }
}

impl SurfaceBackend for WaylandBackend {
    fn name(&self) -> &'static str {
        "wayland"
    }

    fn available(&self) -> bool {
        crate::locks::lock(&self.inner).ready
    }

    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        let mut live = crate::locks::lock(&self.inner);
        // Read whatever the compositor queued. Registry events (a monitor was
        // plugged in or removed) only arrive over the socket; without this pump
        // a newly added output stayed invisible until some unrelated frame
        // release happened to be read, and a removed one stayed in the list.
        live.pump();
        // CPU byte frames use wl_shm; dropping any GPU/explicit-sync state
        // first prevents a stale surface-sync object from being attached to an
        // SHM commit.
        #[cfg(feature = "gpu")]
        live.detach_gpu();
        let _ = live.show_frame(monitor, frame, width, height);
    }

    fn present_frame(
        &self,
        monitor: &str,
        frame: &crate::render::Frame,
        width: u32,
        height: u32,
    ) -> Result<(), crate::render::RenderError> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        match frame {
            crate::render::Frame::Cpu(bytes) => {
                // CPU frames use wl_shm: detach any GPU sync surface first so
                // a lifetime syncobj object never remains attached to an SHM
                // commit (protocol error: unsupported buffer / missing points).
                live.detach_gpu();
                live.show_frame(monitor, bytes, width, height)
                    .map_err(map_present_error)
            }
            #[cfg(feature = "gpu")]
            crate::render::Frame::Gpu(texture) => {
                if live.gpu.is_some() && !live.output_gpu_disabled(monitor) {
                    match live.present_gpu(monitor, texture, width, height) {
                        Ok(()) => return Ok(()),
                        Err(e) if is_transient_slot_error(&e) => {
                            debug_log(&format!(
                                "presentation backpressure on '{monitor}': {e}; dropping frame"
                            ));
                            return Err(crate::render::RenderError::Backpressure(e));
                        }
                        Err(e) if e.to_ascii_lowercase().contains("device lost") => {
                            return Err(crate::render::RenderError::Gpu(e));
                        }
                        Err(e) => {
                            eprintln!(
                                "lugwall: DMA-BUF presentation failed on '{monitor}' ({e}); falling back to wl_shm readback"
                            );
                            live.disable_gpu_output(monitor);
                        }
                    }
                }
                match texture.readback() {
                    Ok(bytes) => live
                        .show_frame(monitor, &bytes, width, height)
                        .map_err(map_present_error),
                    Err(e) => {
                        let msg = format!("GPU frame readback for presentation failed: {e}");
                        if msg.to_ascii_lowercase().contains("device lost") {
                            Err(crate::render::RenderError::Gpu(msg))
                        } else {
                            Err(crate::render::RenderError::Present(msg))
                        }
                    }
                }
            }
        }
    }

    fn detach_gpu(&self) {
        #[cfg(feature = "gpu")]
        {
            let mut live = crate::locks::lock(&self.inner);
            live.detach_gpu();
        }
    }

    fn frame_ready(&self, monitor: &str) -> bool {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        live.frame_ready(monitor)
    }

    fn output_pool_stats(&self, monitor: &str) -> crate::PoolStats {
        let live = crate::locks::lock(&self.inner);
        let Some(output) = live
            .state
            .outputs
            .iter()
            .find(|output| output.name.as_deref() == Some(monitor))
        else {
            return crate::PoolStats::default();
        };
        let shm_pool_bytes =
            |pool: &ShmSlots| u64::from(pool.width) * u64::from(pool.height) * 4 * SLOTS as u64;
        let live_shm_bytes = output.shm.as_ref().map(shm_pool_bytes).unwrap_or(0);
        let retired_shm_bytes: u64 = output.retired_shm.iter().map(shm_pool_bytes).sum();
        let graveyard_shm_bytes: u64 = live
            .state
            .graveyard_shm
            .iter()
            .filter(|(id, _)| *id == output.id)
            .map(|(_, pool)| shm_pool_bytes(pool))
            .sum();
        #[cfg(feature = "gpu")]
        let gpu_pool_bytes =
            |slots: &GpuSlots| u64::from(slots.width) * u64::from(slots.height) * 4 * SLOTS as u64;
        #[cfg(feature = "gpu")]
        let live_gpu_bytes = output.gpu_slots.as_ref().map(gpu_pool_bytes).unwrap_or(0);
        #[cfg(feature = "gpu")]
        let retired_gpu_bytes: u64 = output.retired_gpu.iter().map(gpu_pool_bytes).sum();
        #[cfg(feature = "gpu")]
        let graveyard_gpu_bytes: u64 = live
            .state
            .graveyard_gpu
            .iter()
            .filter(|(id, _)| *id == output.id)
            .map(|(_, slots)| gpu_pool_bytes(slots))
            .sum();
        #[cfg(not(feature = "gpu"))]
        let (live_gpu_bytes, retired_gpu_bytes, graveyard_gpu_bytes) = (0, 0, 0);
        crate::PoolStats {
            live_shm_bytes,
            retired_shm_bytes,
            graveyard_shm_bytes,
            live_gpu_bytes,
            retired_gpu_bytes,
            graveyard_gpu_bytes,
            frame_callbacks_outstanding: usize::from(output.callback_pending),
            callback_timed_out: output.callback_timed_out,
        }
    }
}

fn debug_log(msg: &str) {
    if std::env::var("LUGWALL_DEBUG")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        eprintln!("lugwall: {msg}");
    }
}

fn is_transient_slot_error(error: &str) -> bool {
    error.contains("no free GPU buffer slot")
        || error.contains("no free SHM buffer slot")
        || error.contains("still in use")
        || error.contains("drm syncobj wait")
}

fn map_present_error(error: String) -> crate::render::RenderError {
    if is_transient_slot_error(&error) {
        crate::render::RenderError::Backpressure(error)
    } else {
        crate::render::RenderError::Present(error)
    }
}

/// At most this many bytes of retired/graveyard buffer generations are kept
/// waiting for compositor release. Normal release recycles far below this;
/// refusing a resize beyond the cap prevents a compositor that withholds
/// release from growing memory without bound.
const MAX_RETIRED_POOL_BYTES: u64 = 256 * 1024 * 1024;

mod gpu;
mod present;
mod protocol;
mod slots;
mod sync;
#[cfg(test)]
mod tests;

#[cfg(feature = "gpu")]
use sync::{create_explicit_sync, drm_syncobj, open_drm_device};

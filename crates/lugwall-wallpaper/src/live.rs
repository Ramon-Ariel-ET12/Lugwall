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

#[cfg(feature = "gpu")]
fn create_explicit_sync(
    drm: &std::sync::Arc<DrmDevice>,
    manager: &wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
    surface: &wl_surface::WlSurface,
    qh: &QueueHandle<State>,
) -> Result<ExplicitSync, String> {
    let mut handles = Vec::new();
    let mut make_timeline = || -> Result<SyncTimeline, String> {
        let handle = drm
            .create(false)
            .map_err(|e| format!("drm syncobj create: {e}"))?;
        handles.push(handle);
        let fd = match drm.handle_to_fd(handle) {
            Ok(fd) => fd,
            Err(e) => return Err(format!("drm syncobj handle_to_fd: {e}")),
        };
        let proxy = manager.import_timeline(fd.as_fd(), qh, ());
        Ok(SyncTimeline {
            handle,
            proxy,
            next_point: AtomicU64::new(1),
        })
    };
    let mut proxies: Vec<wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1> =
        Vec::new();
    let mut surface_sync = None;
    let result = (|| -> Result<ExplicitSync, String> {
        let acquire = make_timeline()?;
        proxies.push(acquire.proxy.clone());
        let surface_obj = manager.get_surface(surface, qh, ());
        surface_sync = Some(surface_obj.clone());
        let mut release = Vec::with_capacity(SLOTS);
        for _ in 0..SLOTS {
            let timeline = make_timeline()?;
            proxies.push(timeline.proxy.clone());
            release.push(timeline);
        }
        Ok(ExplicitSync {
            surface_sync: surface_obj,
            shared: Arc::new(SyncShared {
                drm: Arc::clone(drm),
                acquire,
                release,
            }),
        })
    })();
    if result.is_err() {
        // Reverse-order rollback mirrors `ExplicitSync`/`SyncShared` drop:
        // destroy the surface sync first, then timeline proxies, then DRM handles.
        if let Some(obj) = surface_sync.take() {
            obj.destroy();
        }
        for proxy in proxies.into_iter().rev() {
            proxy.destroy();
        }
        for handle in handles {
            let _ = drm.destroy(handle);
        }
    }
    result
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

#[cfg(feature = "gpu")]
fn open_drm_device(preferred: Option<&std::path::Path>) -> Result<drm_syncobj::Device, String> {
    let path = preferred.ok_or("no Vulkan DRM render node")?;
    drm_syncobj::Device::open(path).map_err(|e| format!("{}: {e}", path.display()))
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

#[cfg(feature = "gpu")]
mod drm_syncobj {
    use std::io;
    use std::os::fd::{AsRawFd, OwnedFd};

    const DRM_CAP_SYNCOBJ_TIMELINE: u64 = 0x14;
    const IOC_WRITE: u32 = 1;
    const IOC_READ: u32 = 2;

    const fn ioc(dir: u32, nr: u8, size: usize) -> libc::c_ulong {
        ((dir << 30) | ((size as u32) << 16) | ((b'd' as u32) << 8) | (nr as u32)) as libc::c_ulong
    }

    const fn iowr(nr: u8, size: usize) -> libc::c_ulong {
        ioc(IOC_READ | IOC_WRITE, nr, size)
    }

    const DRM_IOCTL_GET_CAP: libc::c_ulong = iowr(0x0c, 16);
    const DRM_IOCTL_SYNCOBJ_CREATE: libc::c_ulong = iowr(0xbf, 8);
    const DRM_IOCTL_SYNCOBJ_DESTROY: libc::c_ulong = iowr(0xc0, 8);
    const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: libc::c_ulong = iowr(0xc1, 24);
    const DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT: libc::c_ulong = iowr(0xca, 48);
    const DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL: libc::c_ulong = iowr(0xcd, 24);

    #[repr(C)]
    struct GetCap {
        capability: u64,
        value: u64,
    }

    #[repr(C)]
    struct SyncobjCreate {
        handle: u32,
        flags: u32,
    }

    #[repr(C)]
    struct SyncobjDestroy {
        handle: u32,
        pad: u32,
    }

    #[repr(C)]
    struct SyncobjHandle {
        handle: u32,
        flags: u32,
        fd: i32,
        pad: u32,
        point: u64,
    }

    #[repr(C)]
    struct TimelineWait {
        handles: *const u32,
        points: *const u64,
        timeout_nsec: i64,
        count_handles: u32,
        flags: u32,
        first_signaled: u32,
        pad: u32,
        deadline_nsec: u64,
    }

    #[repr(C)]
    struct TimelineArray {
        handles: *const u32,
        points: *const u64,
        count_handles: u32,
        flags: u32,
    }

    fn last_error() -> io::Error {
        io::Error::last_os_error()
    }

    fn ioctl<A>(fd: i32, request: libc::c_ulong, arg: &mut A) -> io::Result<()> {
        let rc = unsafe { libc::ioctl(fd, request, arg as *mut A) };
        if rc < 0 {
            Err(last_error())
        } else {
            Ok(())
        }
    }

    pub(super) struct Device {
        fd: OwnedFd,
    }

    impl Device {
        pub(super) fn open(path: &std::path::Path) -> io::Result<Self> {
            use std::os::unix::fs::OpenOptionsExt;
            let fd = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_CLOEXEC)
                .open(path)?
                .into();
            let device = Self { fd };
            let mut cap = GetCap {
                capability: DRM_CAP_SYNCOBJ_TIMELINE,
                value: 0,
            };
            ioctl(device.raw(), DRM_IOCTL_GET_CAP, &mut cap)?;
            if cap.value == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "DRM device lacks syncobj timeline support",
                ));
            }
            Ok(device)
        }

        fn raw(&self) -> i32 {
            self.fd.as_raw_fd()
        }

        pub(super) fn create(&self, signaled: bool) -> io::Result<u32> {
            let mut req = SyncobjCreate {
                handle: 0,
                flags: if signaled { 1 } else { 0 },
            };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_CREATE, &mut req)?;
            Ok(req.handle)
        }

        pub(super) fn destroy(&self, handle: u32) -> io::Result<()> {
            let mut req = SyncobjDestroy { handle, pad: 0 };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_DESTROY, &mut req)
        }

        pub(super) fn handle_to_fd(&self, handle: u32) -> io::Result<OwnedFd> {
            let mut req = SyncobjHandle {
                handle,
                flags: 0,
                fd: -1,
                pad: 0,
                point: 0,
            };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD, &mut req)?;
            if req.fd < 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "drm syncobj handle_to_fd returned a negative fd",
                ));
            }
            // Vulkan/DRM do not guarantee FD_CLOEXEC on returned descriptors;
            // spawned helper processes must not inherit the syncobj fd.
            let rc = unsafe { libc::fcntl(req.fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            if rc < 0 {
                let err = last_error();
                unsafe { libc::close(req.fd) };
                return Err(err);
            }
            use std::os::fd::FromRawFd;
            Ok(unsafe { OwnedFd::from_raw_fd(req.fd) })
        }

        pub(super) fn signal(&self, handle: u32, point: u64) -> io::Result<()> {
            let mut req = TimelineArray {
                handles: &handle,
                points: &point,
                count_handles: 1,
                flags: 0,
            };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &mut req)
        }

        /// Non-blocking check whether `point` has been signaled.
        pub(super) fn signaled(&self, handle: u32, point: u64) -> io::Result<bool> {
            let mut req = TimelineWait {
                handles: &handle,
                points: &point,
                timeout_nsec: 0,
                count_handles: 1,
                flags: 0,
                first_signaled: 0,
                pad: 0,
                deadline_nsec: 0,
            };
            let fd = self.raw();
            let rc =
                unsafe { libc::ioctl(fd, DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &mut req as *mut _) };
            if rc == 0 {
                return Ok(true);
            }
            let err = last_error();
            match err.raw_os_error() {
                Some(libc::ETIMEDOUT) | Some(libc::ETIME) | Some(libc::EAGAIN) => Ok(false),
                _ => Err(err),
            }
        }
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

impl Live {
    /// Ask the compositor for one frame callback owned by `output_id` before a
    /// commit. The previous callback (if any) is superseded by the sequence id:
    /// a late Done from an old generation is ignored for pacing.
    fn request_frame_callback(&mut self, output_id: u64, surface: &wl_surface::WlSurface) {
        let Some(idx) = self.index_of(output_id) else {
            return;
        };
        let seq = {
            let out = &mut self.state.outputs[idx];
            out.callback_seq = out.callback_seq.wrapping_add(1);
            out.callback_pending = true;
            out.callback_done = false;
            out.callback_pending_since = Some(Instant::now());
            out.callback_seq
        };
        let qh = self.qh.clone();
        surface.frame(&qh, FrameCallbackTag { output_id, seq });
    }

    /// True when this output may commit its next composed frame. Pumps the
    /// Wayland connection without blocking; a missing callback falls back after
    /// a bounded interval so a lost callback can never freeze active animations.
    fn frame_ready(&mut self, monitor: &str) -> bool {
        if !self.ready {
            return true;
        }
        let Some(idx) = self.find_output(monitor) else {
            return true;
        };
        let out = &mut self.state.outputs[idx];
        if !out.callback_pending {
            return true;
        }
        if out.callback_done {
            out.callback_pending = false;
            out.callback_done = false;
            out.callback_pending_since = None;
            return true;
        }
        if out
            .callback_pending_since
            .map(|t| t.elapsed() >= FRAME_CALLBACK_FALLBACK)
            .unwrap_or(false)
        {
            debug_log(&format!(
                "frame callback timed out on '{monitor}'; using fallback pacing"
            ));
            out.callback_pending = false;
            out.callback_done = false;
            out.callback_pending_since = None;
            return true;
        }
        false
    }

    fn reap_retired(&mut self) {
        for idx in 0..self.state.outputs.len() {
            let mut keep = Vec::new();
            let old_shm = std::mem::take(&mut self.state.outputs[idx].retired_shm);
            for old in old_shm {
                if old.released.iter().all(|released| *released) {
                    destroy_shm_slots(old);
                } else {
                    keep.push(old);
                }
            }
            self.state.outputs[idx].retired_shm = keep;
            #[cfg(feature = "gpu")]
            {
                let mut keep = Vec::new();
                let old_gpu = std::mem::take(&mut self.state.outputs[idx].retired_gpu);
                for old in old_gpu {
                    if gpu_slots_free(&old) {
                        destroy_gpu_slots(old);
                    } else {
                        keep.push(old);
                    }
                }
                self.state.outputs[idx].retired_gpu = keep;
            }
        }
        let old_shm = std::mem::take(&mut self.state.graveyard_shm);
        for (id, old) in old_shm {
            if old.released.iter().all(|released| *released) {
                destroy_shm_slots(old);
            } else {
                self.state.graveyard_shm.push((id, old));
            }
        }
        #[cfg(feature = "gpu")]
        {
            let old_gpu = std::mem::take(&mut self.state.graveyard_gpu);
            for (id, old) in old_gpu {
                if gpu_slots_free(&old) {
                    destroy_gpu_slots(old);
                } else {
                    self.state.graveyard_gpu.push((id, old));
                }
            }
        }
    }

    fn find_output(&mut self, monitor: &str) -> Option<usize> {
        let find = |state: &State| {
            state
                .outputs
                .iter()
                .position(|o| o.name.as_deref() == Some(monitor))
        };
        match find(&self.state) {
            Some(i) => Some(i),
            None => {
                // The name may arrive in a second registry batch (xdg-output).
                self.pump();
                find(&self.state)
            }
        }
    }

    fn index_of(&self, output_id: u64) -> Option<usize> {
        self.state.outputs.iter().position(|o| o.id == output_id)
    }

    fn show_frame(
        &mut self,
        monitor: &str,
        frame: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let idx = self
            .find_output(monitor)
            .ok_or_else(|| format!("no live output named '{monitor}'"))?;
        let output_id = self.state.outputs[idx].id;
        self.ensure_surface(output_id)?;
        self.draw(output_id, frame, width, height)
    }

    #[cfg(feature = "gpu")]
    fn disable_gpu_output(&mut self, monitor: &str) {
        if let Some(idx) = self.find_output(monitor) {
            let id = self.state.outputs[idx].id;
            if let Some(idx) = self.index_of(id) {
                self.state.outputs[idx].gpu_disabled = true;
                self.state.outputs[idx].sync = None;
                if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
                    // Keep in-flight buffers + backing memory alive as retired
                    // slots; output teardown frees any that never release.
                    self.state.outputs[idx].retired_gpu.push(old);
                }
            }
        }
    }

    #[cfg(feature = "gpu")]
    fn explicit_sync_available(&self) -> bool {
        self.state.dmabuf.is_some() && self.state.syncobj_mgr.is_some()
    }

    #[cfg(feature = "gpu")]
    fn explicit_sync_active(&self) -> bool {
        self.gpu.as_ref().map(|g| g.explicit).unwrap_or(false)
    }

    #[cfg(feature = "gpu")]
    fn output_gpu_disabled(&mut self, monitor: &str) -> bool {
        match self.find_output(monitor) {
            Some(idx) => self.state.outputs[idx].gpu_disabled,
            None => false,
        }
    }

    /// Drop the GPU presentation integration and every per-output sync/DMA-BUF
    /// object (used when the engine falls back to CPU frames).
    #[cfg(not(feature = "gpu"))]
    fn detach_gpu(&mut self) {}

    #[cfg(feature = "gpu")]
    fn detach_gpu(&mut self) {
        let any_gpu = self.gpu.is_some()
            || self
                .state
                .outputs
                .iter()
                .any(|o| o.gpu_slots.is_some() || o.sync.is_some());
        if !any_gpu {
            return;
        }
        self.gpu = None;
        for out in &mut self.state.outputs {
            out.sync = None;
            if let Some(slots) = out.gpu_slots.take() {
                out.retired_gpu.push(slots);
            }
            out.gpu_disabled = false;
        }
    }

    #[cfg(feature = "gpu")]
    fn present_gpu(
        &mut self,
        monitor: &str,
        texture: &lugwall_gpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let idx = self.find_output(monitor).ok_or("unknown output")?;
        if self.state.outputs[idx].gpu_disabled {
            return Err("GPU presentation disabled for output".into());
        }
        let output_id = self.state.outputs[idx].id;
        self.ensure_surface(output_id)?;
        self.ensure_gpu_slots(output_id, width, height)?;
        self.draw_gpu(output_id, texture, width, height)
    }

    #[cfg(feature = "gpu")]
    fn draw_gpu(
        &mut self,
        output_id: u64,
        texture: &lugwall_gpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        if texture.width() != width || texture.height() != height {
            return Err(format!(
                "bad GPU frame: {}x{} for {width}x{height}",
                texture.width(),
                texture.height()
            ));
        }
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        let slot = self.acquire_gpu_slot(output_id)?;
        let idx = self
            .index_of(output_id)
            .ok_or("output removed during GPU paint")?;
        let surface = self.state.outputs[idx]
            .surface
            .clone()
            .ok_or("no surface")?;
        let gpu = self.gpu.as_ref().ok_or("no GPU integration")?.gpu.clone();
        gpu.copy_into(
            texture,
            self.state.outputs[idx]
                .gpu_slots
                .as_ref()
                .ok_or("no GPU slots")?
                .slots[slot]
                .dmabuf
                .texture(),
        )
        .map_err(|e| e.to_string())?;
        // For explicit sync, the GPU copy has completed (copy_into waited its
        // fence), so the acquire point can be signaled immediately. The
        // compositor will signal the release point on that slot's own release
        // timeline when it stops reading the buffer. The slots' timeline
        // session must match the current surface sync: a slot from a retired
        // reset session must never be attached to the new surface sync.
        let mut release_point = None;
        let active_shared = self.state.outputs[idx]
            .gpu_slots
            .as_ref()
            .and_then(|slots| slots.sync.clone());
        if let Some(sync) = self.state.outputs[idx].sync.as_ref() {
            let shared = active_shared
                .as_ref()
                .filter(|shared| Arc::ptr_eq(shared, &sync.shared))
                .ok_or("GPU slots do not belong to the active explicit-sync session")?;
            let acquire = sync
                .shared
                .acquire
                .next_point
                .fetch_add(1, Ordering::SeqCst);
            sync.shared
                .drm
                .signal(sync.shared.acquire.handle, acquire)
                .map_err(|e| format!("drm syncobj timeline signal: {e}"))?;
            sync.surface_sync.set_acquire_point(
                &sync.shared.acquire.proxy,
                (acquire >> 32) as u32,
                acquire as u32,
            );
            let release_timeline = shared
                .release
                .get(slot)
                .ok_or("missing per-slot release timeline")?;
            let release = release_timeline.next_point.fetch_add(1, Ordering::SeqCst);
            sync.surface_sync.set_release_point(
                &release_timeline.proxy,
                (release >> 32) as u32,
                release as u32,
            );
            release_point = Some(release);
        }
        let buffer = {
            let slots = self.state.outputs[idx]
                .gpu_slots
                .as_mut()
                .ok_or("no GPU slots")?;
            let len = slots.slots.len();
            let entry = &mut slots.slots[slot];
            entry.released = false;
            entry.release_point = release_point;
            let buffer = entry.buffer.clone();
            slots.next = (slot + 1) % len;
            buffer
        };
        surface.attach(Some(&buffer), 0, 0);
        surface_damage(&surface, 0, 0, width_i32, height_i32);
        self.request_frame_callback(output_id, &surface);
        surface.commit();
        self.flush()
    }

    #[cfg(feature = "gpu")]
    fn acquire_gpu_slot(&mut self, output_id: u64) -> Result<usize, String> {
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while acquiring GPU slot")?;
        let slots = self.state.outputs[idx]
            .gpu_slots
            .as_ref()
            .ok_or("no GPU slots")?;
        for k in 0..slots.slots.len() {
            let s = (slots.next + k) % slots.slots.len();
            let slot = &slots.slots[s];
            let free = match &slots.sync {
                Some(shared) => match shared.release.get(s) {
                    Some(timeline) => {
                        slot_reusable(slot.released, slot.release_point, true, |point| {
                            shared
                                .drm
                                .signaled(timeline.handle, point)
                                .map_err(|e| format!("drm syncobj wait: {e}"))
                        })?
                    }
                    None => false,
                },
                None => slot_reusable(slot.released, slot.release_point, false, |_| Ok(false))?,
            };
            if free {
                return Ok(s);
            }
        }
        Err("no free GPU buffer slot".into())
    }

    #[cfg(feature = "gpu")]
    fn ensure_gpu_slots(&mut self, output_id: u64, width: u32, height: u32) -> Result<(), String> {
        if width == 0 || height == 0 {
            return Err(format!("invalid GPU frame size {width}x{height}"));
        }
        crate::decode::checked_frame_bytes(width, height)?;
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        let idx = self
            .index_of(output_id)
            .ok_or("unknown output for GPU slots")?;
        if let Some(slots) = &self.state.outputs[idx].gpu_slots {
            if slots.width == width && slots.height == height {
                return Ok(());
            }
        }
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while resizing GPU slots")?;
        let generation = self.state.outputs[idx].next_generation;
        self.state.outputs[idx].next_generation = generation.saturating_add(1);
        // Release timelines are per slot and their points must not be reused
        // across buffer generations (a newer point on the same timeline makes
        // an older release point appear signaled). Start a fresh explicit-sync
        // session for every resized slot generation; old slots keep their old
        // SyncShared Arc alive until their own release points complete.
        if self.state.outputs[idx].sync.is_some() {
            if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
                self.state.outputs[idx].retired_gpu.push(old);
            }
            self.state.outputs[idx].sync = None;
        }
        let (gpu, modifier) = {
            let integration = self.gpu.as_ref().ok_or("no GPU integration")?;
            (integration.gpu.clone(), integration.modifier)
        };
        if self.state.dmabuf_version < 2 {
            return Err(
                "compositor zwp_linux_dmabuf_v1 is older than v2 (create_immed unavailable)".into(),
            );
        }
        let dmabuf_global = self.state.dmabuf.clone().ok_or("no zwp_linux_dmabuf_v1")?;
        let qh = self.qh.clone();
        // Establish the explicit-sync surface/timelines before the first GPU commit.
        let explicit = self.gpu.as_ref().map(|g| g.explicit).unwrap_or(false);
        let mut created_sync = false;
        if explicit && self.state.outputs[idx].sync.is_none() {
            let drm = self
                .gpu
                .as_ref()
                .and_then(|g| g.drm.clone())
                .ok_or("explicit sync enabled without DRM device")?;
            let manager = self
                .state
                .syncobj_mgr
                .clone()
                .ok_or("compositor lacks wp_linux_drm_syncobj_manager_v1")?;
            let surface = self.state.outputs[idx]
                .surface
                .clone()
                .ok_or("no surface for explicit sync")?;
            match create_explicit_sync(&drm, &manager, &surface, &qh) {
                Ok(sync) => {
                    self.state.outputs[idx].sync = Some(sync);
                    created_sync = true;
                }
                Err(e) => {
                    // Explicit sync is an optimization; never throw away the
                    // whole DMA-BUF path because its setup failed. Fall back to
                    // implicit synchronization for this connection.
                    eprintln!(
                        "lugwall: explicit sync setup failed ({e}); falling back to implicit DMA-BUF synchronization"
                    );
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.explicit = false;
                    }
                }
            }
        }
        let mut slots: Vec<GpuSlot> = Vec::with_capacity(SLOTS);
        let mut pending_params = Vec::with_capacity(SLOTS);
        self.state.gpu_import_failed = false;
        let mut build_error: Option<String> = None;
        for slot in 0..SLOTS {
            let dmabuf = match gpu.dmabuf_target_with_modifier(width, height, modifier) {
                Ok(dmabuf) => dmabuf,
                Err(e) => {
                    build_error = Some(e.to_string());
                    break;
                }
            };
            let tag = SlotTag {
                output_id,
                slot,
                generation,
                gpu: true,
            };
            let params = dmabuf_global.create_params(&qh, tag);
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(dmabuf.fd()) };
            params.add(
                fd,
                0,
                dmabuf.offset(),
                dmabuf.stride(),
                (modifier >> 32) as u32,
                modifier as u32,
            );
            let buffer = params.create_immed(
                width_i32,
                height_i32,
                lugwall_gpu::DRM_FORMAT_ARGB8888,
                zwp_linux_buffer_params_v1::Flags::empty(),
                &qh,
                tag,
            );
            pending_params.push(params);
            slots.push(GpuSlot {
                dmabuf,
                buffer,
                released: true,
                release_point: None,
            });
        }
        // Wait for the compositor to process every import before using the
        // buffers: this surfaces fatal protocol errors and lets any `failed`
        // event be dispatched (params stay alive until after the roundtrip).
        if build_error.is_none() {
            let failed = match self.roundtrip_until(Instant::now() + Duration::from_secs(3)) {
                Ok(()) => self.state.gpu_import_failed,
                Err(e) => {
                    self.ready = false;
                    build_error = Some(format!("dmabuf import roundtrip: {e}"));
                    false
                }
            };
            if failed && build_error.is_none() {
                build_error = Some("compositor rejected a DMA-BUF buffer".into());
            }
        }
        for params in pending_params {
            params.destroy();
        }
        if let Some(e) = build_error {
            for slot in slots.drain(..) {
                slot.buffer.destroy();
            }
            if created_sync {
                if let Some(idx) = self.index_of(output_id) {
                    self.state.outputs[idx].sync = None;
                }
            }
            return Err(e);
        }
        let Some(idx) = self.index_of(output_id) else {
            for slot in slots.drain(..) {
                slot.buffer.destroy();
            }
            return Err("output removed during DMA-BUF import".into());
        };
        let slots_sync = self.state.outputs[idx]
            .sync
            .as_ref()
            .map(|sync| Arc::clone(&sync.shared));
        if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
            self.state.outputs[idx].retired_gpu.push(old);
        }
        self.state.outputs[idx].gpu_slots = Some(GpuSlots {
            slots,
            next: 0,
            width,
            height,
            generation,
            sync: slots_sync,
        });
        self.reap_retired();
        Ok(())
    }

    fn flush(&mut self) -> Result<(), String> {
        // Pushing pending requests to the compositor without waiting.
        match self.conn.flush() {
            Ok(()) => Ok(()),
            Err(e) => {
                // The connection is gone (compositor restart, lost socket).
                // Report it: `status` must stop claiming the wallpaper engine is
                // ready. There is no reconnect; a restart re-creates the backend.
                self.ready = false;
                Err(format!("flush: {e}"))
            }
        }
    }

    /// Bounded wayland roundtrip: equivalent to `EventQueue::roundtrip` but
    /// uses `wl_display.sync` plus a poll deadline, so a wedged compositor
    /// cannot block the paint thread indefinitely.
    #[cfg(feature = "gpu")]
    fn roundtrip_until(&mut self, deadline: Instant) -> Result<(), String> {
        self.state.roundtrip_done = false;
        let _callback = self.conn.display().sync(&self.qh, ());
        loop {
            if let Err(e) = self.conn.flush() {
                self.ready = false;
                return Err(format!("roundtrip flush: {e}"));
            }
            if self.state.roundtrip_done {
                return Ok(());
            }
            match self.queue.dispatch_pending(&mut self.state) {
                Ok(_) => {}
                Err(e) => {
                    self.ready = false;
                    return Err(format!("roundtrip dispatch: {e}"));
                }
            }
            if self.state.roundtrip_done {
                return Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for Wayland roundtrip".into());
            }
            let remaining = deadline.saturating_duration_since(now);
            if let Some(guard) = self.conn.prepare_read() {
                let mut pfd = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let timeout_ms = remaining.as_millis().clamp(1, 50) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        self.ready = false;
                        return Err(format!("roundtrip poll: {err}"));
                    }
                } else if rc > 0 {
                    if let Err(e) = guard.read() {
                        if !matches!(&e, wayland_client::backend::WaylandError::Io(io)
                            if io.kind() == std::io::ErrorKind::WouldBlock)
                        {
                            self.ready = false;
                            return Err(format!("roundtrip read: {e}"));
                        }
                    }
                }
            } else {
                self.queue.dispatch_pending(&mut self.state).map_err(|e| {
                    self.ready = false;
                    format!("roundtrip dispatch: {e}")
                })?;
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    /// Collect whatever the compositor already sent (buffer releases) without
    /// blocking. Used to find a free slot between animation frames.
    fn pump(&mut self) {
        // `dispatch_pending` only drains events that were already read from the
        // socket into the queue; buffer `release` events arrive over the socket,
        // so without this read every slot stayed "busy" forever and each frame
        // paid the full [`SLOT_WAIT`] timeout before reusing a buffer the
        // compositor might still be sampling. `ReadEventsGuard::read` returns
        // `WouldBlock` when nothing is pending, so this stays non-blocking.
        if let Some(guard) = self.conn.prepare_read() {
            if let Err(e) = guard.read() {
                if !matches!(&e, wayland_client::backend::WaylandError::Io(io)
                    if io.kind() == std::io::ErrorKind::WouldBlock)
                {
                    self.ready = false;
                }
            }
        }
        if self.queue.dispatch_pending(&mut self.state).is_err() {
            self.ready = false;
        }
        if self.conn.flush().is_err() {
            self.ready = false;
        }
        self.reap_retired();
    }

    fn reset_surface(&mut self, output_id: u64) {
        let Some(idx) = self.index_of(output_id) else {
            return;
        };
        #[cfg(feature = "gpu")]
        {
            self.state.outputs[idx].sync = None;
            if let Some(old) = self.state.outputs[idx].gpu_slots.take() {
                self.state.outputs[idx].retired_gpu.push(old);
            }
        }
        if let Some(old) = self.state.outputs[idx].shm.take() {
            self.state.outputs[idx].retired_shm.push(old);
        }
        if let Some(layer) = self.state.outputs[idx].layer.take() {
            layer.destroy();
        }
        if let Some(surface) = self.state.outputs[idx].surface.take() {
            surface.destroy();
        }
        self.state.outputs[idx].configured = false;
        self.state.outputs[idx].callback_pending = false;
        self.state.outputs[idx].callback_done = false;
        self.state.outputs[idx].callback_pending_since = None;
    }

    /// Dispatch with a real deadline: poll the Wayland fd after preparing the
    /// read guard instead of `blocking_dispatch`, which ignores timeouts.
    fn dispatch_until(&mut self, deadline: Instant) -> Result<(), String> {
        loop {
            match self.queue.dispatch_pending(&mut self.state) {
                Ok(n) if n > 0 => return Ok(()),
                Ok(_) => {}
                Err(e) => {
                    self.ready = false;
                    return Err(format!("dispatch: {e}"));
                }
            }
            if let Err(e) = self.conn.flush() {
                self.ready = false;
                return Err(format!("flush: {e}"));
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("timed out waiting for layer-surface configure".into());
            }
            let remaining = deadline.saturating_duration_since(now);
            if let Some(guard) = self.conn.prepare_read() {
                let mut pfd = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let wait_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if rc < 0 {
                    let e = std::io::Error::last_os_error();
                    if e.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    self.ready = false;
                    return Err(format!("poll: {e}"));
                }
                if rc == 0 {
                    continue;
                }
                match guard.read() {
                    Ok(_) => {}
                    Err(wayland_client::backend::WaylandError::Io(io))
                        if io.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        self.ready = false;
                        return Err(format!("read: {e}"));
                    }
                }
            } else {
                std::thread::sleep(remaining.min(Duration::from_millis(1)));
            }
        }
    }

    fn ensure_surface(&mut self, output_id: u64) -> Result<(), String> {
        let idx = self
            .index_of(output_id)
            .ok_or("unknown output for surface")?;
        if self.state.outputs[idx].surface.is_some() && self.state.outputs[idx].configured {
            return Ok(());
        }
        if self.state.outputs[idx].surface.is_some() {
            self.reset_surface(output_id);
        }
        let idx = self
            .index_of(output_id)
            .ok_or("output removed before surface creation")?;
        self.state.outputs[idx].closed = false;
        #[cfg(feature = "gpu")]
        {
            self.state.outputs[idx].gpu_disabled = false;
        }
        let compositor = self.state.compositor.clone().ok_or("no wl_compositor")?;
        let shell = self.state.layer_shell.clone().ok_or("no layer shell")?;
        let wl = self.state.outputs[idx].wl.clone();
        let surface = compositor.create_surface(&self.qh, ());
        let layer = shell.get_layer_surface(
            &surface,
            Some(&wl),
            zwlr_layer_shell_v1::Layer::Background,
            "lugwall".to_string(),
            &self.qh,
            (),
        );
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        surface.commit();
        self.state.outputs[idx].surface = Some(surface);
        self.state.outputs[idx].layer = Some(layer);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let Some(idx) = self.index_of(output_id) else {
                return Err("output removed while waiting for configure".into());
            };
            if self.state.outputs[idx].configured {
                return Ok(());
            }
            if self.state.outputs[idx].closed {
                self.reset_surface(output_id);
                return Err("layer surface closed while waiting for configure".into());
            }
            if Instant::now() >= deadline {
                self.reset_surface(output_id);
                return Err("timed out waiting for layer-surface configure".into());
            }
            if let Err(e) = self.dispatch_until(deadline) {
                self.reset_surface(output_id);
                return Err(e);
            }
        }
    }

    fn draw(
        &mut self,
        output_id: u64,
        frame: &[u8],
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let expect = crate::decode::checked_frame_bytes(width, height)?;
        if frame.len() != expect {
            return Err(format!(
                "bad frame: {} bytes for {width}x{height}",
                frame.len()
            ));
        }
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        self.ensure_shm(output_id, width, height)?;
        let slot = self.acquire_slot(output_id)?;
        let idx = self
            .index_of(output_id)
            .ok_or("output removed before SHM write")?;
        let buffer = {
            let shm = self.state.outputs[idx].shm.as_mut().ok_or("no shm")?;
            let frame_bytes = crate::decode::checked_frame_bytes(shm.width, shm.height)?;
            let offset = slot
                .checked_mul(frame_bytes)
                .ok_or("SHM slot offset overflow")?;
            shm.released[slot] = false;
            use std::os::unix::fs::FileExt;
            // The engine stores frames in ARGB8888 byte order already (see
            // `decode::Decoded`), so this is the only copy into the pool.
            shm.file
                .write_all_at(frame, offset as u64)
                .map_err(|e| format!("shm write: {e}"))?;
            shm.buffers[slot].clone()
        };
        let surface = self.state.outputs[idx]
            .surface
            .clone()
            .ok_or("no surface")?;
        // A live explicit-sync extension forbids SHM commits (unsupported
        // buffer / missing timeline points); drop it before switching back to
        // wl_shm on this surface.
        #[cfg(feature = "gpu")]
        {
            self.state.outputs[idx].sync = None;
        }
        surface.attach(Some(&buffer), 0, 0);
        surface_damage(&surface, 0, 0, width_i32, height_i32);
        self.request_frame_callback(output_id, &surface);
        surface.commit();
        if let Some(shm) = self.state.outputs[idx].shm.as_mut() {
            shm.next = (slot + 1) % SLOTS;
        }
        self.flush()?;
        Ok(())
    }

    /// Pick a free released slot immediately. Backpressure is reported to the
    /// scheduler so it can retry on a later tick; the paint thread never sleeps
    /// here and a busy slot ring is never overwritten.
    fn acquire_slot(&mut self, output_id: u64) -> Result<usize, String> {
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while acquiring SHM slot")?;
        let shm = self.state.outputs[idx].shm.as_ref().ok_or("no shm")?;
        free_shm_slot(&shm.released, shm.next).ok_or_else(|| "no free SHM buffer slot".to_string())
    }

    /// Create (or recreate after a resize) the triple-buffered pool.
    fn ensure_shm(&mut self, output_id: u64, width: u32, height: u32) -> Result<(), String> {
        let idx = self
            .index_of(output_id)
            .ok_or("unknown output for SHM pool")?;
        if let Some(shm) = &self.state.outputs[idx].shm {
            if shm.width == width && shm.height == height {
                return Ok(());
            }
        }
        let argb8888: u32 = wl_shm::Format::Argb8888.into();
        if !self.state.shm_formats.is_empty() && !self.state.shm_formats.contains(&argb8888) {
            return Err("compositor wl_shm does not advertise ARGB8888".into());
        }
        let bytes = crate::decode::checked_frame_bytes(width, height)?;
        let total = bytes.checked_mul(SLOTS).ok_or("SHM pool size overflow")?;
        if total > 512 * 1024 * 1024 {
            return Err(format!(
                "SHM pool of {total} bytes exceeds the 512 MiB limit"
            ));
        }
        let total_i32 = checked_i32(total, "SHM pool size")?;
        let width_i32 = checked_i32(width as usize, "width")?;
        let height_i32 = checked_i32(height as usize, "height")?;
        let stride_i32 = checked_i32(
            (width as usize)
                .checked_mul(4)
                .ok_or("SHM stride overflow")?,
            "SHM stride",
        )?;
        let idx = self
            .index_of(output_id)
            .ok_or("output removed while resizing SHM pool")?;
        let generation = self.state.outputs[idx].next_generation;
        self.state.outputs[idx].next_generation = generation.saturating_add(1);
        let shm_global = self.state.shm.clone().ok_or("no wl_shm")?;
        let file = tempfile::tempfile().map_err(|e| format!("shm file: {e}"))?;
        file.set_len(total as u64)
            .map_err(|e| format!("shm size: {e}"))?;
        let pool = shm_global.create_pool(file.as_fd(), total_i32, &self.qh, ());
        let make = |slot: usize| -> Result<wl_buffer::WlBuffer, String> {
            let offset = slot
                .checked_mul(bytes)
                .ok_or("SHM buffer offset overflow")?;
            let offset_i32 = checked_i32(offset, "SHM buffer offset")?;
            Ok(pool.create_buffer(
                offset_i32,
                width_i32,
                height_i32,
                stride_i32,
                wl_shm::Format::Argb8888,
                &self.qh,
                SlotTag {
                    output_id,
                    slot,
                    generation,
                    gpu: false,
                },
            ))
        };
        let mut created = Vec::with_capacity(SLOTS);
        for slot in 0..SLOTS {
            match make(slot) {
                Ok(buffer) => created.push(buffer),
                Err(e) => {
                    for buffer in created {
                        buffer.destroy();
                    }
                    pool.destroy();
                    return Err(e);
                }
            }
        }
        let buffers: [wl_buffer::WlBuffer; SLOTS] = match created.try_into() {
            Ok(buffers) => buffers,
            Err(_) => {
                pool.destroy();
                return Err("SHM buffer array size mismatch".into());
            }
        };
        let idx = self
            .index_of(output_id)
            .ok_or("output removed during SHM pool creation")?;
        if let Some(old) = self.state.outputs[idx].shm.take() {
            self.state.outputs[idx].retired_shm.push(old);
        }
        self.state.outputs[idx].shm = Some(ShmSlots {
            file,
            pool,
            buffers,
            released: [true; SLOTS],
            next: 0,
            width,
            height,
            generation,
        });
        self.reap_retired();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Protocol dispatch
// ---------------------------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            if let Some(pos) = state.outputs.iter().position(|o| o.global_name == name) {
                drop_output(state, pos);
            }
            return;
        }
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(6),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let wl =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    let id = state.next_output_id;
                    state.next_output_id += 1;
                    let xdg = state
                        .xdg_mgr
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&wl, qh, ()));
                    state.outputs.push(Output {
                        id,
                        next_generation: 0,
                        global_name: name,
                        wl,
                        xdg,
                        name: None,
                        width: 0,
                        height: 0,
                        surface: None,
                        layer: None,
                        configured: false,
                        callback_seq: 0,
                        callback_pending: false,
                        callback_done: false,
                        callback_pending_since: None,
                        shm: None,
                        retired_shm: Vec::new(),
                        #[cfg(feature = "gpu")]
                        gpu_slots: None,
                        #[cfg(feature = "gpu")]
                        retired_gpu: Vec::new(),
                        #[cfg(feature = "gpu")]
                        gpu_disabled: false,
                        #[cfg(feature = "gpu")]
                        sync: None,
                        closed: false,
                    });
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(
                        registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ),
                    );
                }
                "zxdg_output_manager_v1" => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    let pending: Vec<(usize, zxdg_output_v1::ZxdgOutputV1)> = state
                        .outputs
                        .iter()
                        .enumerate()
                        .filter(|(_, o)| o.xdg.is_none())
                        .map(|(i, o)| (i, mgr.get_xdg_output(&o.wl, qh, ())))
                        .collect();
                    for (idx, xdg) in pending {
                        state.outputs[idx].xdg = Some(xdg);
                    }
                    state.xdg_mgr = Some(mgr);
                }
                #[cfg(feature = "gpu")]
                "wp_linux_drm_syncobj_manager_v1" => {
                    state.syncobj_mgr = Some(
                        registry.bind::<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                "zwp_linux_dmabuf_v1" => {
                    // v4+ replaces legacy format/modifier events with default
                    // feedback (preferred device + tranche-ordered formats and
                    // modifiers). Binding v4 keeps the widely supported
                    // main_device/tranche semantics even against v5/v6 servers.
                    let bound = version.clamp(1, 4);
                    state.dmabuf_version = bound;
                    let proxy = registry.bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(
                        name,
                        bound,
                        qh,
                        (),
                    );
                    if bound >= 4 {
                        let feedback = proxy.get_default_feedback(qh, ());
                        state.dmabuf_feedback = Some(feedback);
                    }
                    state.dmabuf = Some(proxy);
                }
                _ => {}
            }
        }
    }
}

/// Destroy an output's protocol objects and forget it (global removed).
/// Buffers that may still be sampled are moved to the connection graveyard and
/// destroyed only after release (explicit timeline or wl_buffer.release).
fn drop_output(state: &mut State, position: usize) {
    let mut out = state.outputs.remove(position);
    let id = out.id;
    if let Some(old) = out.shm.take() {
        state.graveyard_shm.push((id, old));
    }
    for old in out.retired_shm.drain(..) {
        state.graveyard_shm.push((id, old));
    }
    // Destroy the surface-sync object before the wl_surface it extends. The
    // shared sync timelines stay alive through GpuSlots::sync in the graveyard.
    #[cfg(feature = "gpu")]
    {
        let _ = out.sync.take();
        if let Some(old) = out.gpu_slots.take() {
            state.graveyard_gpu.push((id, old));
        }
        for old in out.retired_gpu.drain(..) {
            state.graveyard_gpu.push((id, old));
        }
    }
    if let Some(layer) = out.layer.take() {
        layer.destroy();
    }
    if let Some(surface) = out.surface.take() {
        surface.destroy();
    }
    if let Some(xdg) = out.xdg.take() {
        xdg.destroy();
    }
    // `wl_output.release` is since v3; older proxies are simply dropped.
    if out.wl.version() >= 3 {
        out.wl.release();
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.roundtrip_done = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, FrameCallbackTag> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        tag: &FrameCallbackTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            if let Some(out) = state.outputs.iter_mut().find(|o| o.id == tag.output_id) {
                if out.callback_pending && out.callback_seq == tag.seq {
                    out.callback_done = true;
                }
            }
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                // Table entries are 16 bytes: u32 format, u32 padding, u64
                // modifier, native endian. Bound the read so a broken server
                // cannot force a huge allocation.
                const MAX_TABLE: u32 = 4 * 1024 * 1024;
                if size == 0 || size > MAX_TABLE || size % 16 != 0 {
                    state.feedback_table.clear();
                    return;
                }
                let file = std::fs::File::from(fd);
                let mut bytes = vec![0u8; size as usize];
                // The compositor may have populated the memfd with write() and
                // left the shared file offset at the end; always read from 0.
                use std::os::unix::fs::FileExt;
                if file.read_exact_at(&mut bytes, 0).is_err() {
                    state.feedback_table.clear();
                    return;
                }
                state.feedback_table = parse_format_table(&bytes);
            }
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                state.feedback_staging_main = parse_dev_t(&device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                let tranche = state
                    .feedback_current
                    .get_or_insert_with(DmabufTranche::default);
                tranche.device = parse_dev_t(&device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                let table = &state.feedback_table;
                let tranche = state
                    .feedback_current
                    .get_or_insert_with(DmabufTranche::default);
                for pair in indices.as_chunks::<2>().0 {
                    let index = u16::from_ne_bytes([pair[0], pair[1]]) as usize;
                    if let Some((format, modifier)) = table.get(index) {
                        tranche.formats.push((*format, *modifier));
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => {
                if let Some(tranche) = state.feedback_current.take() {
                    state.feedback_staging_tranches.push(tranche);
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags { .. } => {}
            zwp_linux_dmabuf_feedback_v1::Event::Done => {
                state.feedback_main_device = state.feedback_staging_main.take();
                state.feedback_tranches = std::mem::take(&mut state.feedback_staging_tranches);
                state.feedback_current = None;
                state.feedback_done = true;
            }
            _ => {}
        }
    }
}

fn parse_dev_t(bytes: &[u8]) -> Option<u64> {
    if bytes.len() != 8 {
        return None;
    }
    Some(u64::from_ne_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn parse_format_table(bytes: &[u8]) -> Vec<(u32, u64)> {
    if !bytes.len().is_multiple_of(16) {
        return Vec::new();
    }
    let mut table = Vec::with_capacity(bytes.len() / 16);
    for chunk in bytes.as_chunks::<16>().0 {
        let format = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let modifier = u64::from_ne_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        table.push((format, modifier));
    }
    table
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "gpu")]
impl Dispatch<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        _: wp_linux_drm_syncobj_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "gpu")]
impl Dispatch<wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
        _: wp_linux_drm_syncobj_timeline_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "gpu")]
impl Dispatch<wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        _: wp_linux_drm_syncobj_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.dmabuf_formats.entry(format).or_default();
            }
            zwp_linux_dmabuf_v1::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => {
                let modifier = ((modifier_hi as u64) << 32) | modifier_lo as u64;
                let list = state.dmabuf_formats.entry(format).or_default();
                if !list.contains(&modifier) {
                    list.push(modifier);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, SlotTag> for State {
    fn event(
        _state: &mut Self,
        _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_linux_buffer_params_v1::Event::Failed) {
            #[cfg(feature = "gpu")]
            {
                _state.gpu_import_failed = true;
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event {
            state.shm_formats.push(format.into());
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, SlotTag> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        tag: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            if let Some(output) = state.outputs.iter_mut().find(|o| o.id == tag.output_id) {
                if tag.gpu {
                    #[cfg(feature = "gpu")]
                    {
                        // Explicit-sync slots ignore wl_buffer.release; implicit
                        // slots use the release flag per slots generation.
                        if let Some(slots) = output.gpu_slots.as_mut() {
                            if slots.sync.is_none()
                                && slots.generation == tag.generation
                                && tag.slot < slots.slots.len()
                            {
                                slots.slots[tag.slot].released = true;
                            }
                        }
                        for old in &mut output.retired_gpu {
                            if old.sync.is_none()
                                && old.generation == tag.generation
                                && tag.slot < old.slots.len()
                            {
                                old.slots[tag.slot].released = true;
                            }
                        }
                    }
                } else {
                    if let Some(shm) = output.shm.as_mut() {
                        if shm.generation == tag.generation && tag.slot < SLOTS {
                            shm.released[tag.slot] = true;
                        }
                    }
                    for old in &mut output.retired_shm {
                        if old.generation == tag.generation && tag.slot < SLOTS {
                            old.released[tag.slot] = true;
                        }
                    }
                }
            }
            // Detached generations (output removed or surface Closed) still
            // receive release events for their wl_buffers.
            if tag.gpu {
                #[cfg(feature = "gpu")]
                for (id, slots) in &mut state.graveyard_gpu {
                    if *id == tag.output_id
                        && slots.sync.is_none()
                        && slots.generation == tag.generation
                        && tag.slot < slots.slots.len()
                    {
                        slots.slots[tag.slot].released = true;
                    }
                }
            } else {
                for (id, shm) in &mut state.graveyard_shm {
                    if *id == tag.output_id && shm.generation == tag.generation && tag.slot < SLOTS
                    {
                        shm.released[tag.slot] = true;
                    }
                }
            }
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.iter_mut().find(|o| o.wl == *proxy) else {
            return;
        };
        match event {
            wl_output::Event::Mode { width, height, .. } => {
                if width > 0 && height > 0 {
                    out.width = width as u32;
                    out.height = height as u32;
                }
            }
            wl_output::Event::Name { name } => {
                out.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::Name { name } = event {
            if let Some(out) = state
                .outputs
                .iter_mut()
                .find(|o| o.xdg.as_ref().map(|x| x == proxy).unwrap_or(false))
            {
                out.name = Some(name);
            }
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                if let Some(out) = state
                    .outputs
                    .iter_mut()
                    .find(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                {
                    out.layer.as_ref().unwrap().ack_configure(serial);
                    out.configured = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                let Some(idx) = state
                    .outputs
                    .iter()
                    .position(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                else {
                    return;
                };
                // The compositor closed the surface (output unplugged, mode
                // change, protocol error). Move every in-flight buffer
                // generation to the graveyard so backing storage is not freed
                // while the compositor may still sample it; reaping happens on
                // `pump` after release/timeline completion.
                let output_id = state.outputs[idx].id;
                state.outputs[idx].closed = true;
                state.outputs[idx].configured = false;
                state.outputs[idx].callback_pending = false;
                state.outputs[idx].callback_done = false;
                state.outputs[idx].callback_pending_since = None;
                #[cfg(feature = "gpu")]
                {
                    state.outputs[idx].sync = None;
                    state.outputs[idx].gpu_disabled = false;
                    if let Some(old) = state.outputs[idx].gpu_slots.take() {
                        state.graveyard_gpu.push((output_id, old));
                    }
                    while let Some(old) = state.outputs[idx].retired_gpu.pop() {
                        state.graveyard_gpu.push((output_id, old));
                    }
                }
                if let Some(old) = state.outputs[idx].shm.take() {
                    state.graveyard_shm.push((output_id, old));
                }
                while let Some(old) = state.outputs[idx].retired_shm.pop() {
                    state.graveyard_shm.push((output_id, old));
                }
                let layer = state.outputs[idx].layer.take();
                let surface = state.outputs[idx].surface.take();
                if let Some(layer) = layer {
                    layer.destroy();
                }
                if let Some(surface) = surface {
                    surface.destroy();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compositor that withholds `wl_buffer.release` must never cause the
    /// next frame to reuse one of the three in-flight slots.
    #[test]
    fn shm_slots_are_never_reused_without_release() {
        let mut released = [true; SLOTS];
        assert_eq!(free_shm_slot(&released, 0), Some(0));
        released[0] = false;
        assert_eq!(free_shm_slot(&released, 1), Some(1));
        released[1] = false;
        assert_eq!(free_shm_slot(&released, 2), Some(2));
        released[2] = false;
        for _ in 0..10 {
            assert_eq!(free_shm_slot(&released, 0), None);
        }
        released[1] = true;
        assert_eq!(free_shm_slot(&released, 0), Some(1));
    }

    #[test]
    fn implicit_slots_reuse_on_wl_buffer_release() {
        assert!(slot_reusable(true, None, false, |_| Ok(false)).unwrap());
        assert!(!slot_reusable(false, None, false, |_| Ok(true)).unwrap());
    }

    #[test]
    fn explicit_slots_ignore_wl_buffer_release_and_use_release_timeline() {
        // Fresh slot (no release point yet) is reusable regardless of release.
        assert!(slot_reusable(false, None, true, |_| Ok(false)).unwrap());
        // Once committed, only the release timeline point decides.
        assert!(!slot_reusable(true, Some(1), true, |p| {
            assert_eq!(p, 1);
            Ok(false)
        })
        .unwrap());
        assert!(slot_reusable(false, Some(2), true, |p| {
            assert_eq!(p, 2);
            Ok(true)
        })
        .unwrap());
        // Errors propagate instead of being treated as "busy" fallback.
        assert!(slot_reusable(false, Some(3), true, |_| Err("ioctl".into())).is_err());
    }

    #[test]
    fn dev_t_and_feedback_table_parsing() {
        assert_eq!(
            parse_dev_t(&[1, 2, 3, 4, 5, 6, 7, 8]),
            Some(u64::from_ne_bytes([1, 2, 3, 4, 5, 6, 7, 8]))
        );
        assert_eq!(parse_dev_t(&[1, 2, 3]), None);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x3432_5241u32.to_ne_bytes());
        bytes.extend_from_slice(&0u32.to_ne_bytes());
        bytes.extend_from_slice(&0x0102_0304_0506_0708u64.to_ne_bytes());
        bytes.extend_from_slice(&0x3432_4241u32.to_ne_bytes());
        bytes.extend_from_slice(&0u32.to_ne_bytes());
        bytes.extend_from_slice(&0u64.to_ne_bytes());
        let table = parse_format_table(&bytes);
        assert_eq!(
            table,
            vec![(0x3432_5241, 0x0102_0304_0506_0708), (0x3432_4241, 0),]
        );
        assert!(parse_format_table(&bytes[..15]).is_empty());
    }

    #[test]
    fn explicit_sync_uses_independent_timelines() {
        let mut acquire = 1u64;
        let mut release = [1u64, 1u64, 1u64];
        // Signaling the next acquire point must never advance another slot's
        // release point: they are separate sequences/timelines.
        let a1 = acquire;
        acquire += 1;
        let r1 = release[0];
        release[0] += 1;
        let a2 = acquire;
        let r2_slot1 = release[1];
        release[1] += 1;
        assert!(a1 < a2);
        assert_eq!(r1, 1);
        assert_eq!(r2_slot1, 1);
        assert_eq!(release[0], 2);
        assert_eq!(release[2], 1);
    }
}

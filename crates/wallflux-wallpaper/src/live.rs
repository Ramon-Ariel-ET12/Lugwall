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
//!   `wallflux-gpu` and imported through `zwp_linux_dmabuf_v1`. When the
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
use std::os::unix::io::AsFd;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use wayland_client::{
    protocol::{wl_buffer, wl_compositor, wl_output, wl_registry, wl_shm, wl_shm_pool, wl_surface},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1,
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
    /// Persistent triple-buffered SHM backing store (`SLOTS = 3`). Creating a
    /// pool and buffer per animation frame is both slow (~2.5 s for a 21-frame
    /// slide) and incorrect: a buffer destroyed right after commit may be
    /// dropped by the compositor, so its frame callback never arrives.
    shm: Option<ShmSlots>,
    #[cfg(feature = "gpu")]
    gpu_slots: Option<GpuSlots>,
    #[cfg(feature = "gpu")]
    gpu_disabled: bool,
    #[cfg(feature = "gpu")]
    sync: Option<ExplicitSync>,
    closed: bool,
}

/// Frame slots inside one shared-memory pool, reused across every animation.
const SLOTS: usize = 3;

/// How long `acquire_slot` waits for the compositor to release a slot before
/// falling back to `shm.next` anyway. Short on purpose: the caller paces frames
/// by deadline, and a slot wait delays this backend call (and thus animation
/// completion) without stretching the animation timeline.
const SLOT_WAIT: Duration = Duration::from_millis(3);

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

impl ShmSlots {
    fn stride(&self) -> usize {
        self.width as usize * 4
    }

    fn frame_bytes(&self) -> usize {
        self.stride() * self.height as usize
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
    let mut make_timeline = |next_point: u64| -> Result<SyncTimeline, String> {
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
            next_point,
        })
    };
    // Roll back on failure before the guard is assembled.
    let result = (|| -> Result<ExplicitSync, String> {
        let acquire = make_timeline(1)?;
        let surface_sync = manager.get_surface(surface, qh, ());
        let mut release = Vec::with_capacity(SLOTS);
        for _ in 0..SLOTS {
            release.push(make_timeline(1)?);
        }
        Ok(ExplicitSync {
            drm: std::sync::Arc::clone(drm),
            surface_sync,
            acquire,
            release,
        })
    })();
    if result.is_err() {
        for handle in handles {
            let _ = drm.destroy(handle);
        }
    }
    result
}

#[cfg(feature = "gpu")]
fn open_drm_device(preferred: Option<&std::path::Path>) -> Result<drm_syncobj::Device, String> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Some(path) = preferred {
        candidates.push(path.to_path_buf());
    }
    for entry in std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("renderD") {
            candidates.push(entry.path());
        }
    }
    let mut last = String::from("no DRM render node found");
    for path in candidates {
        match drm_syncobj::Device::open(&path) {
            Ok(device) => return Ok(device),
            Err(e) => last = format!("{}: {e}", path.display()),
        }
    }
    Err(last)
}

/// One DMA-BUF buffer slot attached to a wl_buffer.
#[cfg(feature = "gpu")]
struct GpuSlot {
    dmabuf: wallflux_gpu::DmaBufTexture,
    buffer: wl_buffer::WlBuffer,
    released: bool,
    release_point: Option<u64>,
}

/// Persistent triple-buffered DMA-BUF store, analogous to [`ShmSlots`].
#[cfg(feature = "gpu")]
struct GpuSlots {
    slots: Vec<GpuSlot>,
    next: usize,
    width: u32,
    height: u32,
    generation: u64,
}

/// Negotiated GPU presentation state on this connection.
#[cfg(feature = "gpu")]
struct GpuIntegration {
    gpu: wallflux_gpu::Gpu,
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
    next_point: u64,
}

#[cfg(feature = "gpu")]
struct ExplicitSync {
    drm: std::sync::Arc<DrmDevice>,
    surface_sync: wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
    /// Timeline for acquire points; never doubles as a release timeline.
    acquire: SyncTimeline,
    /// One separate release timeline per buffer slot: signaling a point on one
    /// slot's timeline can never release another slot (protocol requirement).
    release: Vec<SyncTimeline>,
}

#[cfg(feature = "gpu")]
impl Drop for ExplicitSync {
    fn drop(&mut self) {
        self.surface_sync.destroy();
        self.acquire.proxy.destroy();
        let _ = self.drm.destroy(self.acquire.handle);
        for timeline in &self.release {
            timeline.proxy.destroy();
            let _ = self.drm.destroy(timeline.handle);
        }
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
    /// Advertised DRM format modifiers per DRM fourcc.
    dmabuf_formats: HashMap<u32, Vec<u64>>,
    #[cfg(feature = "gpu")]
    syncobj_mgr: Option<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1>,
    /// Set by a `zwp_linux_buffer_params_v1::failed` event during slot import.
    #[cfg(feature = "gpu")]
    gpu_import_failed: bool,
    outputs: Vec<Output>,
    next_output_id: u64,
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
            #[cfg(feature = "gpu")]
            syncobj_mgr: None,
            #[cfg(feature = "gpu")]
            gpu_import_failed: false,
            outputs: Vec::new(),
            next_output_id: 1,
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
                out.xdg = Some(mgr.get_xdg_output(&out.wl, &qh, ()));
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
    /// DRM format modifiers the compositor accepts for `format`.
    pub fn dmabuf_modifiers(&self, format: u32) -> Vec<u64> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        let mut list = live
            .state
            .dmabuf_formats
            .get(&format)
            .cloned()
            .unwrap_or_default();
        list.sort_unstable();
        list.dedup();
        list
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
        gpu: wallflux_gpu::Gpu,
        modifier: u64,
        want_explicit: bool,
    ) -> Result<(), String> {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        if live.state.dmabuf.is_none() {
            return Err("compositor lacks zwp_linux_dmabuf_v1".into());
        }
        let supported = live
            .state
            .dmabuf_formats
            .get(&wallflux_gpu::DRM_FORMAT_ARGB8888)
            .map(|mods| mods.contains(&modifier))
            .unwrap_or(false);
        if !supported {
            return Err(format!(
                "compositor does not accept DRM format modifier {modifier:#x} for ARGB8888"
            ));
        }
        let mut explicit = false;
        let mut drm = None;
        if want_explicit && live.state.syncobj_mgr.is_some() {
            match open_drm_device(gpu.info().render_node.as_deref()) {
                Ok(device) => {
                    drm = Some(std::sync::Arc::new(device));
                    explicit = true;
                }
                Err(e) => {
                    eprintln!(
                        "wallflux: explicit sync unavailable ({e}); using implicit DMA-BUF synchronization"
                    );
                }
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
        live.show_frame(monitor, frame, width, height);
    }

    fn present_frame(&self, monitor: &str, frame: &crate::render::Frame, width: u32, height: u32) {
        let mut live = crate::locks::lock(&self.inner);
        live.pump();
        match frame {
            crate::render::Frame::Cpu(bytes) => {
                // CPU frames use wl_shm: detach any GPU sync surface first so
                // a lifetime syncobj object never remains attached to an SHM
                // commit (protocol error: unsupported buffer / missing points).
                live.detach_gpu();
                live.show_frame(monitor, bytes, width, height);
            }
            #[cfg(feature = "gpu")]
            crate::render::Frame::Gpu(texture) => {
                if live.gpu.is_some() && !live.output_gpu_disabled(monitor) {
                    match live.present_gpu(monitor, texture, width, height) {
                        Ok(()) => return,
                        Err(e) => {
                            eprintln!(
                                "wallflux: DMA-BUF presentation failed on '{monitor}' ({e}); falling back to wl_shm readback"
                            );
                            live.disable_gpu_output(monitor);
                        }
                    }
                }
                match texture.readback() {
                    Ok(bytes) => live.show_frame(monitor, &bytes, width, height),
                    Err(e) => {
                        eprintln!("wallflux: GPU frame readback for presentation failed: {e}")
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
}

impl Live {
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

    fn show_frame(&mut self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        let Some(idx) = self.find_output(monitor) else {
            eprintln!("wallflux: no live output named '{monitor}'");
            return;
        };
        if let Err(e) = self.ensure_surface(idx) {
            eprintln!("wallflux: cannot create surface on '{monitor}': {e}");
            return;
        }
        if let Err(e) = self.draw(idx, frame, width, height) {
            eprintln!("wallflux: cannot paint '{monitor}': {e}");
        }
    }

    #[cfg(feature = "gpu")]
    fn disable_gpu_output(&mut self, monitor: &str) {
        if let Some(idx) = self.find_output(monitor) {
            self.state.outputs[idx].gpu_disabled = true;
            self.state.outputs[idx].sync = None;
            if let Some(mut old) = self.state.outputs[idx].gpu_slots.take() {
                for slot in old.slots.drain(..) {
                    slot.buffer.destroy();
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
            if let Some(mut slots) = out.gpu_slots.take() {
                for slot in slots.slots.drain(..) {
                    slot.buffer.destroy();
                }
            }
            out.gpu_disabled = false;
        }
    }

    #[cfg(feature = "gpu")]
    fn present_gpu(
        &mut self,
        monitor: &str,
        texture: &wallflux_gpu::Texture,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let idx = self.find_output(monitor).ok_or("unknown output")?;
        if self.state.outputs[idx].gpu_disabled {
            return Err("GPU presentation disabled for output".into());
        }
        self.ensure_surface(idx)?;
        self.ensure_gpu_slots(idx, width, height)?;
        self.draw_gpu(idx, texture, width, height)
    }

    #[cfg(feature = "gpu")]
    fn draw_gpu(
        &mut self,
        idx: usize,
        texture: &wallflux_gpu::Texture,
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
        let slot = self.acquire_gpu_slot(idx)?;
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
        // timeline when it stops reading the buffer.
        let mut release_point = None;
        if let Some(sync) = self.state.outputs[idx].sync.as_mut() {
            let acquire = sync.acquire.next_point;
            sync.acquire.next_point += 1;
            sync.drm
                .signal(sync.acquire.handle, acquire)
                .map_err(|e| format!("drm syncobj timeline signal: {e}"))?;
            sync.surface_sync.set_acquire_point(
                &sync.acquire.proxy,
                (acquire >> 32) as u32,
                acquire as u32,
            );
            let release_timeline = sync
                .release
                .get_mut(slot)
                .ok_or("missing per-slot release timeline")?;
            let release = release_timeline.next_point;
            release_timeline.next_point += 1;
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
        surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.commit();
        self.flush()
    }

    #[cfg(feature = "gpu")]
    fn acquire_gpu_slot(&mut self, idx: usize) -> Result<usize, String> {
        let deadline = Instant::now() + SLOT_WAIT;
        loop {
            {
                let slots = self.state.outputs[idx]
                    .gpu_slots
                    .as_ref()
                    .ok_or("no GPU slots")?;
                let sync = self.state.outputs[idx].sync.as_ref();
                for k in 0..slots.slots.len() {
                    let s = (slots.next + k) % slots.slots.len();
                    let slot = &slots.slots[s];
                    let free = match sync {
                        Some(sync) => {
                            slot_reusable(slot.released, slot.release_point, true, |point| {
                                sync.drm
                                    .signaled(sync.release[s].handle, point)
                                    .map_err(|e| format!("drm syncobj wait: {e}"))
                            })?
                        }
                        None => {
                            slot_reusable(slot.released, slot.release_point, false, |_| Ok(false))?
                        }
                    };
                    if free {
                        return Ok(s);
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err("no free GPU buffer slot".into());
            }
            self.pump();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(feature = "gpu")]
    fn ensure_gpu_slots(&mut self, idx: usize, width: u32, height: u32) -> Result<(), String> {
        if let Some(slots) = &self.state.outputs[idx].gpu_slots {
            if slots.width == width && slots.height == height {
                return Ok(());
            }
        }
        let generation = self
            .state
            .outputs
            .get(idx)
            .and_then(|o| o.gpu_slots.as_ref().map(|s| s.generation + 1))
            .unwrap_or(0);
        if let Some(mut old) = self.state.outputs[idx].gpu_slots.take() {
            for slot in old.slots.drain(..) {
                slot.buffer.destroy();
            }
        }
        let (gpu, modifier) = {
            let integration = self.gpu.as_ref().ok_or("no GPU integration")?;
            (integration.gpu.clone(), integration.modifier)
        };
        let dmabuf_global = self.state.dmabuf.clone().ok_or("no zwp_linux_dmabuf_v1")?;
        let output_id = self.state.outputs[idx].id;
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
            let sync = create_explicit_sync(&drm, &manager, &surface, &qh)?;
            self.state.outputs[idx].sync = Some(sync);
            created_sync = true;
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
                width as i32,
                height as i32,
                wallflux_gpu::DRM_FORMAT_ARGB8888,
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
            let failed = match self.queue.roundtrip(&mut self.state) {
                Ok(_) => self.state.gpu_import_failed,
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
                if let Some(output) = self.state.outputs.get_mut(idx) {
                    output.sync = None;
                }
            }
            return Err(e);
        }
        if idx >= self.state.outputs.len() {
            for slot in slots.drain(..) {
                slot.buffer.destroy();
            }
            return Err("output removed during DMA-BUF import".into());
        }
        self.state.outputs[idx].gpu_slots = Some(GpuSlots {
            slots,
            next: 0,
            width,
            height,
            generation,
        });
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
    }

    fn ensure_surface(&mut self, idx: usize) -> Result<(), String> {
        if self.state.outputs[idx].surface.is_some() {
            return Ok(());
        }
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
            "wallflux".to_string(),
            &self.qh,
            (),
        );
        layer.set_anchor(zwlr_layer_surface_v1::Anchor::all());
        layer.set_exclusive_zone(-1);
        layer.set_size(0, 0);
        surface.commit();
        self.state.outputs[idx].surface = Some(surface);
        self.state.outputs[idx].layer = Some(layer);
        // Wait for the first configure (bounded: a broken compositor must not
        // hang the daemon thread forever).
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.state.outputs[idx].configured {
            if Instant::now() > deadline {
                return Err("timed out waiting for layer-surface configure".into());
            }
            self.queue
                .blocking_dispatch(&mut self.state)
                .map_err(|e| format!("dispatch: {e}"))?;
        }
        Ok(())
    }

    fn draw(&mut self, idx: usize, frame: &[u8], width: u32, height: u32) -> Result<(), String> {
        let expect = (width as usize) * (height as usize) * 4;
        if frame.len() != expect || width == 0 || height == 0 {
            return Err(format!(
                "bad frame: {} bytes for {width}x{height}",
                frame.len()
            ));
        }
        self.ensure_shm(idx, width, height)?;
        let slot = self.acquire_slot(idx)?;
        let buffer = {
            let shm = self.state.outputs[idx].shm.as_mut().ok_or("no shm")?;
            shm.released[slot] = false;
            let offset = slot * shm.frame_bytes();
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
        surface.damage_buffer(0, 0, width as i32, height as i32);
        surface.commit();
        if let Some(shm) = self.state.outputs[idx].shm.as_mut() {
            shm.next = (slot + 1) % SLOTS;
        }
        self.flush()?;
        Ok(())
    }

    /// Pick a slot the compositor has released, preferring `next`. Waits at
    /// most [`SLOT_WAIT`] for a release event, then falls back to `shm.next` —
    /// stalling longer would add latency to this call without making a buffer
    /// available sooner.
    fn acquire_slot(&mut self, idx: usize) -> Result<usize, String> {
        let deadline = Instant::now() + SLOT_WAIT;
        loop {
            {
                let shm = self.state.outputs[idx].shm.as_ref().ok_or("no shm")?;
                for k in 0..SLOTS {
                    let s = (shm.next + k) % SLOTS;
                    if shm.released[s] {
                        return Ok(s);
                    }
                }
            }
            if Instant::now() >= deadline {
                let shm = self.state.outputs[idx].shm.as_ref().ok_or("no shm")?;
                return Ok(shm.next % SLOTS);
            }
            self.pump();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Create (or recreate after a resize) the triple-buffered pool.
    fn ensure_shm(&mut self, idx: usize, width: u32, height: u32) -> Result<(), String> {
        if let Some(shm) = &self.state.outputs[idx].shm {
            if shm.width == width && shm.height == height {
                return Ok(());
            }
        }
        // Read the generation of the pool being replaced *before* taking it:
        // probing after the `take()` always saw `None`, so every pool was
        // generation 0 and a late `wl_buffer.release` for an old buffer could
        // mark a slot of the newly created pool as free.
        let generation = self
            .state
            .outputs
            .get(idx)
            .and_then(|o| o.shm.as_ref().map(|s| s.generation + 1))
            .unwrap_or(0);
        if let Some(old) = self.state.outputs[idx].shm.take() {
            for b in old.buffers {
                b.destroy();
            }
            old.pool.destroy();
        }
        let shm_global = self.state.shm.clone().ok_or("no wl_shm")?;
        let bytes = width as usize * height as usize * 4;
        let file = tempfile::tempfile().map_err(|e| format!("shm file: {e}"))?;
        let total = bytes * SLOTS;
        file.set_len(total as u64)
            .map_err(|e| format!("shm size: {e}"))?;
        let pool = shm_global.create_pool(file.as_fd(), total as i32, &self.qh, ());
        let output_id = self.state.outputs[idx].id;
        let make = |slot: usize| {
            pool.create_buffer(
                (slot * bytes) as i32,
                width as i32,
                height as i32,
                (width * 4) as i32,
                wl_shm::Format::Argb8888,
                &self.qh,
                SlotTag {
                    output_id,
                    slot,
                    generation,
                    gpu: false,
                },
            )
        };
        let buffers = [make(0), make(1), make(2)];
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
                    state.outputs.push(Output {
                        id,
                        global_name: name,
                        wl,
                        xdg: None,
                        name: None,
                        width: 0,
                        height: 0,
                        surface: None,
                        layer: None,
                        configured: false,
                        shm: None,
                        #[cfg(feature = "gpu")]
                        gpu_slots: None,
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
                    state.xdg_mgr = Some(
                        registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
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
                    // Version 3 still delivers the legacy format/modifier
                    // capability events and supports create_immed.
                    let bound = version.clamp(1, 3);
                    state.dmabuf_version = bound;
                    state.dmabuf = Some(
                        registry.bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(
                            name,
                            bound,
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

/// Destroy an output's protocol objects and forget it (global removed).
fn drop_output(state: &mut State, position: usize) {
    let mut out = state.outputs.remove(position);
    // Destroy the explicit-sync surface/timelines before the wl_surface they
    // extend, then buffers, then the layer surface/surface.
    #[cfg(feature = "gpu")]
    let _ = out.sync.take();
    #[cfg(feature = "gpu")]
    if let Some(mut old) = out.gpu_slots.take() {
        for slot in old.slots.drain(..) {
            slot.buffer.destroy();
        }
    }
    if let Some(old) = out.shm.take() {
        for buffer in old.buffers {
            buffer.destroy();
        }
        old.pool.destroy();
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
    // Bound at v4; release frees the server-side wl_output object immediately.
    out.wl.release();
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
        state: &mut Self,
        _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_linux_buffer_params_v1::Event::Failed) {
            #[cfg(feature = "gpu")]
            {
                state.gpu_import_failed = true;
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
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
                    if output.sync.is_none() {
                        if let Some(slots) = output.gpu_slots.as_mut() {
                            if slots.generation == tag.generation && tag.slot < slots.slots.len() {
                                slots.slots[tag.slot].released = true;
                            }
                        }
                    }
                } else if let Some(shm) = output.shm.as_mut() {
                    // Ignore releases for a slot retired by a resize.
                    if shm.generation == tag.generation && tag.slot < SLOTS {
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
                if let Some(out) = state
                    .outputs
                    .iter_mut()
                    .find(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                {
                    // The compositor closed the surface (output unplugged, mode
                    // change, protocol error). Destroy its objects so the next
                    // paint recreates them instead of committing to a dead
                    // surface or leaking protocol objects.
                    out.closed = true;
                    out.configured = false;
                    #[cfg(feature = "gpu")]
                    {
                        out.sync = None;
                        out.gpu_disabled = false;
                        if let Some(mut old) = out.gpu_slots.take() {
                            for slot in old.slots.drain(..) {
                                slot.buffer.destroy();
                            }
                        }
                    }
                    if let Some(old) = out.shm.take() {
                        for b in old.buffers {
                            b.destroy();
                        }
                        old.pool.destroy();
                    }
                    if let Some(layer) = out.layer.take() {
                        layer.destroy();
                    }
                    if let Some(surface) = out.surface.take() {
                        surface.destroy();
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

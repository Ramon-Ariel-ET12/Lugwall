#![cfg(feature = "gpu")]

use super::*;
use std::os::unix::io::AsFd;

#[cfg(feature = "gpu")]
pub(super) fn create_explicit_sync(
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

#[cfg(feature = "gpu")]
pub(super) fn open_drm_device(
    preferred: Option<&std::path::Path>,
) -> Result<drm_syncobj::Device, String> {
    let path = preferred.ok_or("no Vulkan DRM render node")?;
    drm_syncobj::Device::open(path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(feature = "gpu")]
pub(crate) mod drm_syncobj {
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

    pub(crate) struct Device {
        fd: OwnedFd,
    }

    impl Device {
        pub(crate) fn open(path: &std::path::Path) -> io::Result<Self> {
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

        pub(crate) fn create(&self, signaled: bool) -> io::Result<u32> {
            let mut req = SyncobjCreate {
                handle: 0,
                flags: if signaled { 1 } else { 0 },
            };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_CREATE, &mut req)?;
            Ok(req.handle)
        }

        pub(crate) fn destroy(&self, handle: u32) -> io::Result<()> {
            let mut req = SyncobjDestroy { handle, pad: 0 };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_DESTROY, &mut req)
        }

        pub(crate) fn handle_to_fd(&self, handle: u32) -> io::Result<OwnedFd> {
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

        pub(crate) fn signal(&self, handle: u32, point: u64) -> io::Result<()> {
            let mut req = TimelineArray {
                handles: &handle,
                points: &point,
                count_handles: 1,
                flags: 0,
            };
            ioctl(self.raw(), DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &mut req)
        }

        /// Non-blocking check whether `point` has been signaled.
        pub(crate) fn signaled(&self, handle: u32, point: u64) -> io::Result<bool> {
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

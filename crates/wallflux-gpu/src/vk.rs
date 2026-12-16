//! Safe wrapper around the Vulkan objects used by Wallflux.
//!
//! All `unsafe` Vulkan calls in the crate live in this module. Objects follow
//! RAII: `TextureInner` destroys its image/view/memory when the last `Texture`
//! clone is dropped, and `Inner` destroys pipelines/descriptors/device after
//! every texture is gone (textures hold a strong reference to `Inner`).
//! Every operation records one command buffer, submits it and waits for its
//! fence before returning, so no GPU work is ever in flight across calls; that
//! single-threaded submission discipline is what makes descriptor reuse and
//! layout tracking safe.

use std::collections::HashMap;
use std::ffi::CStr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use ash::khr::external_memory_fd;
use ash::vk;

use crate::error::GpuError;
use crate::{Direction, Effect, TransitionSpec, DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR};

const MAX_DIMENSION: u32 = 32_768;
const MAX_TEXTURE_PIXELS: u64 = 64_000_000;
const MAX_GPU_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_GPU_ALLOCATION_BYTES: u64 = 256 * 1024 * 1024;
const MAX_STAGING_BYTES: u64 = 256 * 1024 * 1024;
const UNIFORM_BYTES: usize = 128;
const WAIT_TIMEOUT_NS: u64 = 5_000_000_000;

const SPIRV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/effects.spv"));

const VS_MAIN: &CStr = c"vs_main";
const FS_COPY: &CStr = c"fs_copy";
const FS_SCALE_V: &CStr = c"fs_scale_v";
const FS_SCALE_H: &CStr = c"fs_scale_h";
const FS_FADE: &CStr = c"fs_fade";
const FS_SLIDE: &CStr = c"fs_slide";
const FS_ZOOM: &CStr = c"fs_zoom";
const FS_BLUR: &CStr = c"fs_blur";
const FS_WIPE: &CStr = c"fs_wipe";
const FS_CIRCLE: &CStr = c"fs_circle";
const FS_SPLIT: &CStr = c"fs_split";
const FS_BLUR_DOWN: &CStr = c"fs_blur_down";
const FS_BLUR_BOX: &CStr = c"fs_blur_box";
const FS_BLUR_UP: &CStr = c"fs_blur_up";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Public, stable description of the selected GPU.
#[derive(Debug, Clone)]
pub struct GpuInfo {
    pub device_name: String,
    pub device_type: &'static str,
    pub vendor_id: u32,
    pub device_id: u32,
    pub api_version: String,
    pub driver_version: String,
    pub render_node: Option<PathBuf>,
    /// `dev_t` identifiers of the DRM primary/render nodes reported by
    /// `VK_EXT_physical_device_drm` (used to match compositor DMA-BUF feedback).
    pub drm_devices: Vec<u64>,
    pub dmabuf_export: bool,
    /// DRM format modifiers this device can render/export for ARGB8888.
    pub dmabuf_modifiers: Vec<u64>,
}

fn make_dev_t(major: u32, minor: u32) -> u64 {
    let major = major as u64;
    let minor = minor as u64;
    ((major & 0xfff) << 8) | (minor & 0xff) | ((major & !0xfff) << 32) | ((minor & !0xff) << 12)
}

fn dev_major(dev: u64) -> u32 {
    (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)) as u32
}

fn dev_minor(dev: u64) -> u32 {
    ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32
}

#[cfg(unix)]
fn drm_node_for(major: u32, minor: u32, prefer_render: bool) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let expected = make_dev_t(major, minor);
    let mut candidates = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::metadata(entry.path()) else {
                continue;
            };
            let path = entry.path();
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let is_render = name.starts_with("renderD");
            let is_card = name.starts_with("card");
            if !is_render && !is_card {
                continue;
            }
            if make_dev_t(dev_major(meta.rdev()), dev_minor(meta.rdev())) == expected {
                candidates.push((is_render, path));
            }
        }
    }
    candidates.sort_by_key(|(is_render, _)| (*is_render != prefer_render) as u8);
    candidates.into_iter().next().map(|(_, path)| path)
}

#[cfg(not(unix))]
fn drm_node_for(_major: u32, _minor: u32, _prefer_render: bool) -> Option<PathBuf> {
    None
}

fn owned_fd(raw: i32, context: &str) -> Result<OwnedFd, GpuError> {
    if raw < 0 {
        return Err(GpuError::Operation(format!("{context}: negative fd")));
    }
    let rc = unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        unsafe { libc::close(raw) };
        return Err(GpuError::Operation(format!("{context}: FD_CLOEXEC: {err}")));
    }
    use std::os::fd::FromRawFd;
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TextureFormat {
    Unorm8,
    Float32,
}

impl TextureFormat {
    fn vk(self) -> vk::Format {
        match self {
            Self::Unorm8 => vk::Format::B8G8R8A8_UNORM,
            Self::Float32 => vk::Format::R32G32B32A32_SFLOAT,
        }
    }
}

pub(crate) struct State {
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    descriptor_pool: vk::DescriptorPool,
    descriptor_set: vk::DescriptorSet,
    descriptor_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    uniform_buffer: vk::Buffer,
    uniform_memory: vk::DeviceMemory,
    uniform_ptr: usize,
    fence: vk::Fence,
    shader: vk::ShaderModule,
    render_passes: HashMap<vk::Format, vk::RenderPass>,
    pipelines: HashMap<(vk::Format, &'static CStr), vk::Pipeline>,
    /// Render passes are one-attachment; cache per (pass, target view) so a
    /// draw does not allocate/destroy a framebuffer every frame.
    framebuffers: HashMap<(vk::RenderPass, vk::ImageView), vk::Framebuffer>,
}

pub(crate) struct Inner {
    /// Keeps the dynamically loaded Vulkan loader alive for `instance`.
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: vk::Queue,
    queue_family: u32,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    external_memory_fd: Option<external_memory_fd::Device>,
    info: GpuInfo,
    lost: AtomicBool,
    max_image_dimension: u32,
    allocated_bytes: std::sync::atomic::AtomicU64,
    /// False while `Gpu::init` is still building `State`; Drop must not touch
    /// placeholder null handles in that case.
    initialized: bool,
    state: Mutex<State>,
}

pub(crate) struct TextureInner {
    pub(crate) gpu: Arc<Inner>,
    pub(crate) image: vk::Image,
    pub(crate) view: vk::ImageView,
    pub(crate) memory: vk::DeviceMemory,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: TextureFormat,
    /// Current Vulkan image layout (raw `vk::ImageLayout` value).
    layout: AtomicI32,
    /// Size of the bound VkDeviceMemory, released on drop.
    allocation_bytes: u64,
}

impl Inner {
    fn device(&self) -> &ash::Device {
        &self.device
    }

    fn check_lost(&self) -> Result<(), GpuError> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(GpuError::DeviceLost);
        }
        Ok(())
    }

    fn mark_lost(&self) {
        self.lost.store(true, Ordering::SeqCst);
    }

    fn vk_error(&self, context: &str, e: vk::Result) -> GpuError {
        if e == vk::Result::ERROR_DEVICE_LOST {
            self.mark_lost();
            GpuError::DeviceLost
        } else {
            GpuError::Operation(format!("{context}: {e:?}"))
        }
    }

    fn try_reserve(&self, bytes: u64) -> bool {
        if bytes > MAX_GPU_ALLOCATION_BYTES {
            return false;
        }
        let mut current = self.allocated_bytes.load(Ordering::SeqCst);
        loop {
            let Some(next) = current.checked_add(bytes) else {
                return false;
            };
            if next > MAX_GPU_MEMORY_BYTES {
                return false;
            }
            match self.allocated_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    fn release(&self, bytes: u64) {
        let mut current = self.allocated_bytes.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(bytes);
            match self.allocated_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: `self` owns the device and every handle destroyed below was
        // created on it. If initialization failed (`initialized == false`) the
        // placeholder State holds null handles, which are not destroyed. If the
        // device was lost, child objects are left to the driver instead of
        // issuing destroy calls against a possibly hung device.
        unsafe {
            let lost = self.lost.load(Ordering::SeqCst);
            if self.initialized && !lost {
                let mut state = lock(&self.state);
                let device = &self.device;
                for (_, framebuffer) in state.framebuffers.drain() {
                    device.destroy_framebuffer(framebuffer, None);
                }
                for (_, pipeline) in state.pipelines.drain() {
                    device.destroy_pipeline(pipeline, None);
                }
                for (_, pass) in state.render_passes.drain() {
                    device.destroy_render_pass(pass, None);
                }
                device.destroy_pipeline_layout(state.pipeline_layout, None);
                device.destroy_descriptor_pool(state.descriptor_pool, None);
                device.destroy_descriptor_set_layout(state.descriptor_layout, None);
                device.unmap_memory(state.uniform_memory);
                device.destroy_buffer(state.uniform_buffer, None);
                device.free_memory(state.uniform_memory, None);
                device.destroy_fence(state.fence, None);
                device.destroy_shader_module(state.shader, None);
                device.destroy_command_pool(state.command_pool, None);
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl Drop for TextureInner {
    fn drop(&mut self) {
        // Check lost only after taking the device lock: a concurrent submit may
        // mark the device lost and release the lock while its timed-out command
        // still references this image.
        let mut state = lock(&self.gpu.state);
        if self.gpu.lost.load(Ordering::SeqCst) {
            // A lost device may still reference the image; leaking the handle
            // until `Inner::drop` destroys the device is safer than a destroy
            // call on a hung/lost device.
            return;
        }
        // SAFETY: all handles were created on `self.gpu.device` and are not in
        // flight or concentrated by any other Texture clone (last strong ref).
        unsafe {
            let device = self.gpu.device();
            let stale: Vec<(vk::RenderPass, vk::ImageView)> = state
                .framebuffers
                .keys()
                .filter(|(_, view)| *view == self.view)
                .copied()
                .collect();
            for key in stale {
                if let Some(framebuffer) = state.framebuffers.remove(&key) {
                    device.destroy_framebuffer(framebuffer, None);
                }
            }
            device.destroy_image_view(self.view, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.memory, None);
        }
        self.gpu.release(self.allocation_bytes);
    }
}

/// A GPU texture: a sampled/render-target image in either UNORM8 (B8G8R8A8)
/// or RGBA32F format.
#[derive(Clone)]
pub struct Texture {
    pub(crate) inner: Arc<TextureInner>,
}

impl Texture {
    pub fn width(&self) -> u32 {
        self.inner.width
    }

    /// True when both handles refer to the same GPU texture.
    pub fn same(&self, other: &Texture) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn height(&self) -> u32 {
        self.inner.height
    }

    /// Copy the texture to CPU memory as B,G,R,A bytes.
    pub fn readback(&self) -> Result<Vec<u8>, GpuError> {
        let gpu = Gpu {
            inner: Arc::clone(&self.inner.gpu),
        };
        gpu.readback_inner(&self.inner)
    }
}

/// A texture backed by an exported DMA-BUF file descriptor.
pub struct DmaBufTexture {
    texture: Texture,
    fd: OwnedFd,
    stride: u32,
    offset: u32,
    modifier: u64,
}

impl DmaBufTexture {
    pub fn texture(&self) -> &Texture {
        &self.texture
    }

    pub fn into_texture(self) -> Texture {
        self.texture
    }

    pub fn fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    pub fn stride(&self) -> u32 {
        self.stride
    }

    pub fn offset(&self) -> u32 {
        self.offset
    }

    pub fn modifier(&self) -> u64 {
        self.modifier
    }

    pub fn drm_format(&self) -> u32 {
        DRM_FORMAT_ARGB8888
    }

    pub fn width(&self) -> u32 {
        self.texture.width()
    }

    pub fn height(&self) -> u32 {
        self.texture.height()
    }
}

/// Handle to the initialized Vulkan device.
#[derive(Clone)]
pub struct Gpu {
    pub(crate) inner: Arc<Inner>,
}

impl Gpu {
    /// Initialize a headless Vulkan device on the best hardware GPU.
    ///
    /// Software rasterizers are rejected: callers get an error instead of a
    /// silently slow CPU implementation labelled as GPU acceleration.
    pub fn new() -> Result<Self, GpuError> {
        unsafe { Self::init(&[]) }
    }

    /// Initialize using the compositor's preferred DRM devices when the GPU
    /// reports `VK_EXT_physical_device_drm`; falls back to the first suitable
    /// hardware device when none of `preferred_devices` matches.
    pub fn new_with_preferred_devices(preferred_devices: &[u64]) -> Result<Self, GpuError> {
        unsafe { Self::init(preferred_devices) }
    }

    pub fn info(&self) -> &GpuInfo {
        &self.inner.info
    }

    pub fn is_lost(&self) -> bool {
        self.inner.lost.load(Ordering::SeqCst)
    }

    // SAFETY: loads Vulkan dynamically, queries devices/formats, and creates
    // the device only with extensions/reports checked in `probe_device`. All
    // returned handles are owned by `Inner` and destroyed in `Drop`.
    unsafe fn init(preferred_devices: &[u64]) -> Result<Self, GpuError> {
        let entry = ash::Entry::load().map_err(|e| GpuError::VulkanUnavailable(e.to_string()))?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"wallflux")
            .application_version(vk::make_api_version(0, 0, 2, 3))
            .engine_name(c"wallflux-gpu")
            .engine_version(vk::make_api_version(0, 0, 2, 3))
            .api_version(vk::make_api_version(0, 1, 1, 0));
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = entry
            .create_instance(&create_info, None)
            .map_err(|e| GpuError::Init(format!("create_instance: {e}")))?;
        let devices = match instance.enumerate_physical_devices() {
            Ok(devices) => devices,
            Err(e) => {
                instance.destroy_instance(None);
                return Err(GpuError::Init(format!("enumerate_physical_devices: {e}")));
            }
        };

        let mut last_reason = String::from("no Vulkan physical devices");
        let mut fallback: Option<Probe> = None;
        let mut preferred: Option<(usize, Probe)> = None;
        for physical_device in devices {
            match Self::probe_device(&instance, physical_device) {
                Ok(probe) => {
                    let rank = if preferred_devices.is_empty() {
                        None
                    } else {
                        // Rank by the compositor's preference order, not by the
                        // probe's internal [render, primary] order.
                        preferred_devices
                            .iter()
                            .position(|dev| probe.info.drm_devices.contains(dev))
                    };
                    if let Some(rank) = rank {
                        if preferred.as_ref().is_none_or(|(best, _)| rank < *best) {
                            preferred = Some((rank, probe));
                        }
                    } else if fallback.is_none() {
                        fallback = Some(probe);
                    }
                }
                Err(reason) => last_reason = reason,
            }
        }
        let Some(probe) = preferred.map(|(_, probe)| probe).or(fallback) else {
            instance.destroy_instance(None);
            return Err(GpuError::NoHardwareGpu(last_reason));
        };

        let priorities = [1.0f32];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(probe.queue_family)
            .queue_priorities(&priorities);
        let queues = [queue_info];
        let extension_ptrs: Vec<*const i8> = probe.extensions.iter().map(|e| e.as_ptr()).collect();
        let features = vk::PhysicalDeviceFeatures::default();
        let device_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&queues)
            .enabled_extension_names(&extension_ptrs)
            .enabled_features(&features);
        let device = instance
            .create_device(probe.physical_device, &device_info, None)
            .map_err(|e| {
                instance.destroy_instance(None);
                GpuError::Init(format!("create_device: {e}"))
            })?;
        let queue = device.get_device_queue(probe.queue_family, 0);

        let memory_properties =
            instance.get_physical_device_memory_properties(probe.physical_device);
        let max_image_dimension = instance
            .get_physical_device_properties(probe.physical_device)
            .limits
            .max_image_dimension2_d
            .min(MAX_DIMENSION);
        let external_fd = probe
            .external_memory_fd_enabled
            .then(|| external_memory_fd::Device::new(&instance, &device));

        let info = GpuInfo {
            device_name: probe.info.device_name,
            device_type: probe.info.device_type,
            vendor_id: probe.info.vendor_id,
            device_id: probe.info.device_id,
            api_version: probe.info.api_version,
            driver_version: probe.info.driver_version,
            render_node: probe.info.render_node,
            drm_devices: probe.info.drm_devices.clone(),
            dmabuf_export: probe.dmabuf_export,
            dmabuf_modifiers: probe.dmabuf_modifiers.clone(),
        };

        let mut inner = Inner {
            _entry: entry,
            instance,
            device,
            queue,
            queue_family: probe.queue_family,
            memory_properties,
            external_memory_fd: external_fd,
            info,
            lost: AtomicBool::new(false),
            max_image_dimension,
            allocated_bytes: std::sync::atomic::AtomicU64::new(0),
            initialized: false,
            // Placeholder replaced below; State holds device objects that are
            // created right after the device.
            state: Mutex::new(State::default()),
        };
        let state = Self::create_state(&inner)?;
        *lock(&inner.state) = state;
        inner.initialized = true;
        Ok(Gpu {
            inner: Arc::new(inner),
        })
    }

    // SAFETY: `instance` and `physical_device` are valid for the duration of
    // the query; pNext chains reference stack values that outlive each call.
    unsafe fn probe_device(
        instance: &ash::Instance,
        physical_device: vk::PhysicalDevice,
    ) -> Result<Probe, String> {
        let properties = instance.get_physical_device_properties(physical_device);
        let raw_name = unsafe {
            std::slice::from_raw_parts(
                properties.device_name.as_ptr().cast::<u8>(),
                properties.device_name.len(),
            )
        };
        let name = CStr::from_bytes_until_nul(raw_name)
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let device_type = match properties.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => "discrete_gpu",
            vk::PhysicalDeviceType::INTEGRATED_GPU => "integrated_gpu",
            vk::PhysicalDeviceType::VIRTUAL_GPU => "virtual_gpu",
            vk::PhysicalDeviceType::CPU => "cpu",
            _ => "other",
        };
        if properties.device_type == vk::PhysicalDeviceType::CPU
            || name.to_ascii_lowercase().contains("llvmpipe")
            || name.to_ascii_lowercase().contains("lavapipe")
            || name.to_ascii_lowercase().contains("swiftshader")
        {
            return Err(format!("{name} is a software rasterizer"));
        }
        if properties.api_version < vk::make_api_version(0, 1, 1, 0) {
            return Err(format!("{name} does not support Vulkan 1.1"));
        }
        let qfamilies = instance.get_physical_device_queue_family_properties(physical_device);
        let queue_family = qfamilies
            .iter()
            .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or_else(|| format!("{name} has no graphics queue"))?
            as u32;

        // Required format support.
        let props8 = instance
            .get_physical_device_format_properties(physical_device, vk::Format::B8G8R8A8_UNORM);
        let need = vk::FormatFeatureFlags::COLOR_ATTACHMENT
            | vk::FormatFeatureFlags::SAMPLED_IMAGE
            | vk::FormatFeatureFlags::TRANSFER_SRC
            | vk::FormatFeatureFlags::TRANSFER_DST;
        if !props8.optimal_tiling_features.contains(need) {
            return Err(format!("{name} lacks B8G8R8A8_UNORM render/sample support"));
        }
        let propsf = instance.get_physical_device_format_properties(
            physical_device,
            vk::Format::R32G32B32A32_SFLOAT,
        );
        if !propsf.optimal_tiling_features.contains(
            vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::SAMPLED_IMAGE,
        ) {
            return Err(format!("{name} lacks RGBA32F color attachment support"));
        }

        let extensions = instance
            .enumerate_device_extension_properties(physical_device)
            .map_err(|e| format!("{name}: extension query failed: {e}"))?;
        let has_ext = |wanted: &CStr| {
            extensions.iter().any(|e| {
                let raw = unsafe {
                    std::slice::from_raw_parts(
                        e.extension_name.as_ptr().cast::<u8>(),
                        e.extension_name.len(),
                    )
                };
                CStr::from_bytes_until_nul(raw).is_ok_and(|value| value == wanted)
            })
        };
        let has_external_memory_fd = has_ext(external_memory_fd::NAME);
        let has_dma_buf = has_ext(ash::ext::external_memory_dma_buf::NAME);
        let has_drm_modifier = has_ext(ash::ext::image_drm_format_modifier::NAME);
        // VK_EXT_image_drm_format_modifier requires VK_KHR_image_format_list
        // to be enabled on the same device (VUID-vkCreateDevice-ppEnabledExtensionNames-01387).
        let has_image_format_list = has_ext(ash::khr::image_format_list::NAME);
        let drm_modifier_supported = has_drm_modifier && has_image_format_list;

        let mut enabled: Vec<&'static CStr> = Vec::new();
        if has_external_memory_fd {
            enabled.push(external_memory_fd::NAME);
            if has_dma_buf {
                enabled.push(ash::ext::external_memory_dma_buf::NAME);
            }
            if drm_modifier_supported {
                enabled.push(ash::khr::image_format_list::NAME);
                enabled.push(ash::ext::image_drm_format_modifier::NAME);
            }
        }

        // DMA-BUF export support: RADV (and other drivers) only export
        // external images created with DRM format modifier tiling, so query
        // the modifier list instead of testing LINEAR tiling.
        let mut dmabuf_modifiers = Vec::new();
        if has_external_memory_fd && has_dma_buf && drm_modifier_supported {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut props2 = vk::FormatProperties2::default().push_next(&mut list);
            instance.get_physical_device_format_properties2(
                physical_device,
                vk::Format::B8G8R8A8_UNORM,
                &mut props2,
            );
            let count = list.drm_format_modifier_count;
            if count > 0 {
                let mut items = vec![vk::DrmFormatModifierPropertiesEXT::default(); count as usize];
                let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                    .drm_format_modifier_properties(&mut items);
                let mut props2 = vk::FormatProperties2::default().push_next(&mut list);
                instance.get_physical_device_format_properties2(
                    physical_device,
                    vk::Format::B8G8R8A8_UNORM,
                    &mut props2,
                );
                let needed = vk::FormatFeatureFlags::SAMPLED_IMAGE
                    | vk::FormatFeatureFlags::TRANSFER_SRC
                    | vk::FormatFeatureFlags::TRANSFER_DST;
                for m in items {
                    if m.drm_format_modifier_plane_count == 1
                        && m.drm_format_modifier_tiling_features.contains(needed)
                    {
                        dmabuf_modifiers.push(m.drm_format_modifier);
                    }
                }
            }
        }
        let dmabuf_export = !dmabuf_modifiers.is_empty();

        // DRM node identity from VK_EXT_physical_device_drm when present. Both
        // primary and render dev_t values are recorded so compositor DMA-BUF
        // feedback can be matched to the exact GPU, and the node path is found
        // by verifying st_rdev rather than assuming a minor-number filename.
        let mut render_node = None;
        let mut drm_devices = Vec::new();
        if has_ext(ash::ext::physical_device_drm::NAME) {
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            instance.get_physical_device_properties2(physical_device, &mut props2);
            if drm.has_render != 0 {
                let major = drm.render_major as u32;
                let minor = drm.render_minor as u32;
                drm_devices.push(make_dev_t(major, minor));
                render_node = drm_node_for(major, minor, true);
            }
            if drm.has_primary != 0 {
                let major = drm.primary_major as u32;
                let minor = drm.primary_minor as u32;
                let dev = make_dev_t(major, minor);
                if !drm_devices.contains(&dev) {
                    drm_devices.push(dev);
                }
                if render_node.is_none() {
                    render_node = drm_node_for(major, minor, false);
                }
            }
        }

        let api_version = format!(
            "{}.{}.{}",
            vk::api_version_major(properties.api_version),
            vk::api_version_minor(properties.api_version),
            vk::api_version_patch(properties.api_version)
        );
        let driver_version = format!(
            "{}.{}.{}",
            (properties.driver_version >> 22) & 0x3ff,
            (properties.driver_version >> 12) & 0x3ff,
            properties.driver_version & 0xfff
        );

        Ok(Probe {
            physical_device,
            queue_family,
            extensions: enabled,
            external_memory_fd_enabled: has_external_memory_fd,
            dmabuf_export,
            dmabuf_modifiers,
            info: ProbeInfo {
                device_name: name,
                device_type,
                vendor_id: properties.vendor_id,
                device_id: properties.device_id,
                api_version,
                driver_version,
                render_node,
                drm_devices,
            },
        })
    }

    // SAFETY: `inner` owns a live Vulkan device; every created handle is
    // stored in `State` and destroyed by `Inner::drop` once initialized. On a
    // partial failure the handles are reclaimed when the device is destroyed.
    unsafe fn create_state(inner: &Inner) -> Result<State, GpuError> {
        let device = &inner.device;
        let descriptor_layout = {
            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(3)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            ];
            let info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            device
                .create_descriptor_set_layout(&info, None)
                .map_err(|e| GpuError::Init(format!("descriptor set layout: {e}")))?
        };
        let set_layouts = [descriptor_layout];
        let pipeline_layout_info =
            vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
        let pipeline_layout = device
            .create_pipeline_layout(&pipeline_layout_info, None)
            .map_err(|e| GpuError::Init(format!("pipeline layout: {e}")))?;

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(3),
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(&pool_sizes);
        let descriptor_pool = device
            .create_descriptor_pool(&pool_info, None)
            .map_err(|e| GpuError::Init(format!("descriptor pool: {e}")))?;
        let alloc_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(descriptor_pool)
            .set_layouts(&set_layouts);
        let sets = device
            .allocate_descriptor_sets(&alloc_info)
            .map_err(|e| GpuError::Init(format!("descriptor set: {e}")))?;
        let descriptor_set = sets[0];

        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(inner.queue_family);
        let command_pool = device
            .create_command_pool(&pool_info, None)
            .map_err(|e| GpuError::Init(format!("command pool: {e}")))?;
        let cmd_alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffers = device
            .allocate_command_buffers(&cmd_alloc)
            .map_err(|e| GpuError::Init(format!("command buffer: {e}")))?;
        let command_buffer = command_buffers[0];

        let shader = create_shader_module(device)?;
        let fence = device
            .create_fence(&vk::FenceCreateInfo::default(), None)
            .map_err(|e| GpuError::Init(format!("fence: {e}")))?;

        let buffer_info = vk::BufferCreateInfo::default()
            .size(UNIFORM_BYTES as u64)
            .usage(vk::BufferUsageFlags::UNIFORM_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let uniform_buffer = device
            .create_buffer(&buffer_info, None)
            .map_err(|e| GpuError::Init(format!("uniform buffer: {e}")))?;
        let requirements = device.get_buffer_memory_requirements(uniform_buffer);
        let memory_type = find_memory_type(
            &inner.memory_properties,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .ok_or_else(|| GpuError::Init("no host-visible coherent memory for uniforms".into()))?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        let uniform_memory = device
            .allocate_memory(&alloc, None)
            .map_err(|e| GpuError::Init(format!("uniform memory: {e}")))?;
        device
            .bind_buffer_memory(uniform_buffer, uniform_memory, 0)
            .map_err(|e| GpuError::Init(format!("bind uniform memory: {e}")))?;
        let uniform_ptr = device
            .map_memory(
                uniform_memory,
                0,
                UNIFORM_BYTES as u64,
                vk::MemoryMapFlags::empty(),
            )
            .map_err(|e| GpuError::Init(format!("map uniform buffer: {e}")))?
            as usize;

        Ok(State {
            command_pool,
            command_buffer,
            descriptor_pool,
            descriptor_set,
            descriptor_layout,
            pipeline_layout,
            uniform_buffer,
            uniform_memory,
            uniform_ptr,
            fence,
            shader,
            render_passes: HashMap::new(),
            pipelines: HashMap::new(),
            framebuffers: HashMap::new(),
        })
    }

    fn ensure_render_pass(
        inner: &Inner,
        state: &mut State,
        format: vk::Format,
    ) -> Result<vk::RenderPass, GpuError> {
        if let Some(pass) = state.render_passes.get(&format) {
            return Ok(*pass);
        }
        let device = inner.device();
        unsafe {
            let attachment = vk::AttachmentDescription::default()
                .format(format)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
            let reference = vk::AttachmentReference::default()
                .attachment(0)
                .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
            let references = [reference];
            let subpass = vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&references);
            let dependency = vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
            let attachments = [attachment];
            let subpasses = [subpass];
            let dependencies = [dependency];
            let info = vk::RenderPassCreateInfo::default()
                .attachments(&attachments)
                .subpasses(&subpasses)
                .dependencies(&dependencies);
            let pass = device
                .create_render_pass(&info, None)
                .map_err(|e| inner.vk_error("create_render_pass", e))?;
            state.render_passes.insert(format, pass);
            Ok(pass)
        }
    }

    fn ensure_pipeline(
        inner: &Inner,
        state: &mut State,
        format: vk::Format,
        entry: &'static CStr,
    ) -> Result<vk::Pipeline, GpuError> {
        if let Some(pipeline) = state.pipelines.get(&(format, entry)) {
            return Ok(*pipeline);
        }
        let render_pass = Self::ensure_render_pass(inner, state, format)?;
        let device = inner.device();
        unsafe {
            let stages = [
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::VERTEX)
                    .module(state.shader)
                    .name(VS_MAIN),
                vk::PipelineShaderStageCreateInfo::default()
                    .stage(vk::ShaderStageFlags::FRAGMENT)
                    .module(state.shader)
                    .name(entry),
            ];
            let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
            let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
                .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
            let viewport = vk::PipelineViewportStateCreateInfo::default()
                .viewport_count(1)
                .scissor_count(1);
            let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                .line_width(1.0);
            let multisample = vk::PipelineMultisampleStateCreateInfo::default()
                .rasterization_samples(vk::SampleCountFlags::TYPE_1);
            let blend_attachment = vk::PipelineColorBlendAttachmentState::default()
                .blend_enable(false)
                .color_write_mask(vk::ColorComponentFlags::RGBA);
            let blend_attachments = [blend_attachment];
            let blend =
                vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachments);
            let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
            let dynamic_state =
                vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(&vertex_input)
                .input_assembly_state(&input_assembly)
                .viewport_state(&viewport)
                .rasterization_state(&rasterizer)
                .multisample_state(&multisample)
                .color_blend_state(&blend)
                .dynamic_state(&dynamic_state)
                .layout(state.pipeline_layout)
                .render_pass(render_pass)
                .subpass(0);
            let pipelines = device
                .create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
                .map_err(|(_, e)| inner.vk_error("create_graphics_pipelines", e))?;
            let pipeline = pipelines[0];
            state.pipelines.insert((format, entry), pipeline);
            Ok(pipeline)
        }
    }

    fn image_barrier(
        &self,
        device: &ash::Device,
        cmd: vk::CommandBuffer,
        image: vk::Image,
        old_layout: vk::ImageLayout,
        new_layout: vk::ImageLayout,
    ) {
        let (src_stage, src_access) = match old_layout {
            vk::ImageLayout::UNDEFINED => (
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::AccessFlags::empty(),
            ),
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL => (
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ),
            vk::ImageLayout::TRANSFER_DST_OPTIMAL => (
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_WRITE,
            ),
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_READ,
            ),
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => (
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::SHADER_READ,
            ),
            _ => (
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::AccessFlags::empty(),
            ),
        };
        let (dst_stage, dst_access) = match new_layout {
            vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL => (
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ),
            vk::ImageLayout::TRANSFER_DST_OPTIMAL => (
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_WRITE,
            ),
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL => (
                vk::PipelineStageFlags::TRANSFER,
                vk::AccessFlags::TRANSFER_READ,
            ),
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL => (
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::SHADER_READ,
            ),
            _ => (
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::AccessFlags::empty(),
            ),
        };
        let barrier = vk::ImageMemoryBarrier::default()
            .old_layout(old_layout)
            .new_layout(new_layout)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(full_subresource_range())
            .src_access_mask(src_access)
            .dst_access_mask(dst_access);
        let barriers = [barrier];
        unsafe {
            device.cmd_pipeline_barrier(
                cmd,
                src_stage,
                dst_stage,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers,
            );
        }
        let _ = self;
    }

    /// Execute one recorded command buffer and wait for it to finish.
    fn submit_locked(
        &self,
        state: &mut State,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer) -> Result<(), GpuError>,
        cleanup: impl FnOnce(&ash::Device),
    ) -> Result<(), GpuError> {
        self.inner.check_lost()?;
        let device = &self.inner.device;
        let vk = |context: &str, e: vk::Result| self.inner.vk_error(context, e);
        unsafe {
            if let Err(e) = device
                .reset_command_buffer(state.command_buffer, vk::CommandBufferResetFlags::empty())
            {
                cleanup(device);
                return Err(vk("reset_command_buffer", e));
            }
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            if let Err(e) = device.begin_command_buffer(state.command_buffer, &begin) {
                cleanup(device);
                return Err(vk("begin_command_buffer", e));
            }
            let result = record(device, state.command_buffer);
            if let Err(e) = result {
                let _ = device.end_command_buffer(state.command_buffer);
                cleanup(device);
                return Err(e);
            }
            if let Err(e) = device.end_command_buffer(state.command_buffer) {
                cleanup(device);
                return Err(vk("end_command_buffer", e));
            }
            if let Err(e) = device.reset_fences(&[state.fence]) {
                cleanup(device);
                return Err(vk("reset_fences", e));
            }
            let cmd = [state.command_buffer];
            let submit = vk::SubmitInfo::default().command_buffers(&cmd);
            if let Err(e) = device.queue_submit(self.inner.queue, &[submit], state.fence) {
                if e == vk::Result::ERROR_DEVICE_LOST {
                    // Device lost: the driver may still reference submitted
                    // resources; mark lost and leak them until teardown.
                    self.inner.mark_lost();
                    return Err(GpuError::DeviceLost);
                }
                // A rejected submit did not enqueue the command buffer, so
                // staged/transient objects captured by `cleanup` are safe to
                // free and their memory reservation must be released.
                cleanup(device);
                return Err(vk("queue_submit", e));
            }
            match device.wait_for_fences(&[state.fence], true, WAIT_TIMEOUT_NS) {
                Ok(()) => Ok(()),
                Err(e) => {
                    // A lost or hung GPU may still be executing the command
                    // buffer; do not destroy referenced resources.
                    self.inner.mark_lost();
                    if matches!(e, vk::Result::TIMEOUT | vk::Result::ERROR_DEVICE_LOST) {
                        Err(GpuError::DeviceLost)
                    } else {
                        Err(self.inner.vk_error("wait_for_fences", e))
                    }
                }
            }
        }
    }

    fn execute(
        &self,
        record: impl FnOnce(&ash::Device, vk::CommandBuffer) -> Result<(), GpuError>,
        cleanup: impl FnOnce(&ash::Device),
    ) -> Result<(), GpuError> {
        let mut state = lock(&self.inner.state);
        if let Err(e) = self.inner.check_lost() {
            cleanup(&self.inner.device);
            return Err(e);
        }
        self.submit_locked(&mut state, record, cleanup)
    }

    // ---------------------------------------------------------------------
    // Texture creation and data transfer
    // ---------------------------------------------------------------------

    // SAFETY: all handles are created on `self.inner.device`; image usage is
    // validated before creation and the returned Texture owns the handles.
    unsafe fn create_texture_inner(
        &self,
        width: u32,
        height: u32,
        format: TextureFormat,
        tiling: vk::ImageTiling,
        usage: vk::ImageUsageFlags,
        external_modifier: Option<u64>,
    ) -> Result<Texture, GpuError> {
        self.inner.check_lost()?;
        if width == 0
            || height == 0
            || width > self.inner.max_image_dimension
            || height > self.inner.max_image_dimension
        {
            return Err(GpuError::InvalidInput(format!(
                "texture size {width}x{height} is out of range (max {} per side)",
                self.inner.max_image_dimension
            )));
        }
        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| GpuError::InvalidInput("texture dimensions overflow".into()))?;
        if pixels > MAX_TEXTURE_PIXELS {
            return Err(GpuError::InvalidInput(format!(
                "texture {width}x{height} exceeds the {MAX_TEXTURE_PIXELS}-pixel limit"
            )));
        }
        let device = self.inner.device();
        let vk_format = format.vk();
        let mut external_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(tiling)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        let external_dmabuf = external_modifier.is_some();
        let modifiers = external_modifier.map(|m| [m]).unwrap_or_default();
        let mut modifier_info =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&modifiers);
        if external_dmabuf {
            info = info
                .push_next(&mut external_info)
                .push_next(&mut modifier_info);
        }
        let image = device
            .create_image(&info, None)
            .map_err(|e| self.inner.vk_error("create_image", e))?;
        let requirements = device.get_image_memory_requirements(image);
        if requirements.size > MAX_GPU_ALLOCATION_BYTES
            || !self.inner.try_reserve(requirements.size)
        {
            device.destroy_image(image, None);
            return Err(GpuError::Operation(format!(
                "GPU memory budget exceeded for {width}x{height} image ({} bytes)",
                requirements.size
            )));
        }

        let memory = if external_dmabuf {
            let dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            // Try device-local first, then any allowed type, until the driver
            // accepts an exportable allocation.
            let mut candidates = Vec::new();
            for i in 0..self.inner.memory_properties.memory_type_count {
                if requirements.memory_type_bits & (1 << i) == 0 {
                    continue;
                }
                let flags = self.inner.memory_properties.memory_types[i as usize].property_flags;
                if flags.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL) {
                    candidates.insert(0, i);
                } else {
                    candidates.push(i);
                }
            }
            let mut allocation = None;
            for index in candidates {
                let mut export = export;
                let mut dedicated = dedicated;
                let alloc = vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index)
                    .push_next(&mut export)
                    .push_next(&mut dedicated);
                match device.allocate_memory(&alloc, None) {
                    Ok(memory) => {
                        allocation = Some(memory);
                        break;
                    }
                    Err(_) => continue,
                }
            }
            match allocation {
                Some(memory) => memory,
                None => {
                    device.destroy_image(image, None);
                    self.inner.release(requirements.size);
                    return Err(GpuError::Operation(
                        "allocate exportable DMA-BUF memory failed".into(),
                    ));
                }
            }
        } else {
            let wanted = if tiling == vk::ImageTiling::LINEAR {
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
            } else {
                vk::MemoryPropertyFlags::DEVICE_LOCAL
            };
            let Some(memory_type) = find_memory_type(
                &self.inner.memory_properties,
                requirements.memory_type_bits,
                wanted,
            ) else {
                device.destroy_image(image, None);
                self.inner.release(requirements.size);
                return Err(GpuError::Operation(
                    "no memory type for image allocation".into(),
                ));
            };
            let alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(memory_type);
            device.allocate_memory(&alloc, None).map_err(|e| {
                device.destroy_image(image, None);
                self.inner.release(requirements.size);
                self.inner.vk_error("allocate image memory", e)
            })?
        };
        if let Err(e) = device.bind_image_memory(image, memory, 0) {
            device.destroy_image(image, None);
            device.free_memory(memory, None);
            self.inner.release(requirements.size);
            return Err(self.inner.vk_error("bind image memory", e));
        }
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk_format)
            .subresource_range(full_subresource_range());
        let view = match device.create_image_view(&view_info, None) {
            Ok(view) => view,
            Err(e) => {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
                self.inner.release(requirements.size);
                return Err(self.inner.vk_error("create_image_view", e));
            }
        };
        Ok(Texture {
            inner: Arc::new(TextureInner {
                gpu: Arc::clone(&self.inner),
                image,
                view,
                memory,
                width,
                height,
                format,
                layout: AtomicI32::new(vk::ImageLayout::UNDEFINED.as_raw()),
                allocation_bytes: requirements.size,
            }),
        })
    }

    // SAFETY: creates/binds/maps a device-owned buffer; the caller must unmap
    // before freeing it on every path, and the returned mapping stays valid
    // until then.
    unsafe fn create_staging(
        &self,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8), GpuError> {
        if size == 0 || size > MAX_STAGING_BYTES {
            return Err(GpuError::InvalidInput(format!(
                "staging size {size} is out of range"
            )));
        }
        if !self.inner.try_reserve(size) {
            return Err(GpuError::Operation(format!(
                "GPU memory budget exceeded for {size}-byte staging buffer"
            )));
        }
        let device = self.inner.device();
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buffer = match device.create_buffer(&info, None) {
            Ok(buffer) => buffer,
            Err(e) => {
                self.inner.release(size);
                return Err(self.inner.vk_error("create staging buffer", e));
            }
        };
        let requirements = device.get_buffer_memory_requirements(buffer);
        let Some(memory_type) = find_memory_type(
            &self.inner.memory_properties,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        ) else {
            device.destroy_buffer(buffer, None);
            self.inner.release(size);
            return Err(GpuError::Operation(
                "no host-visible coherent memory for staging".into(),
            ));
        };
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(memory_type);
        let memory = match device.allocate_memory(&alloc, None) {
            Ok(memory) => memory,
            Err(e) => {
                device.destroy_buffer(buffer, None);
                self.inner.release(size);
                return Err(self.inner.vk_error("allocate staging memory", e));
            }
        };
        if let Err(e) = device.bind_buffer_memory(buffer, memory, 0) {
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
            self.inner.release(size);
            return Err(self.inner.vk_error("bind staging memory", e));
        }
        let ptr = match device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) {
            Ok(ptr) => ptr as *mut u8,
            Err(e) => {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
                self.inner.release(size);
                return Err(self.inner.vk_error("map staging memory", e));
            }
        };
        Ok((buffer, memory, ptr))
    }

    fn check_device(&self, texture: &Texture) -> Result<(), GpuError> {
        if !Arc::ptr_eq(&self.inner, &texture.inner.gpu) {
            return Err(GpuError::InvalidInput(
                "texture belongs to a different GPU context".into(),
            ));
        }
        Ok(())
    }

    /// Upload BGRA8 pixels into a sampled device-local texture.
    // SAFETY: staging memory is written and unmapped before submission; the
    // command buffer only runs while the device lock is held and the submit
    // fence is awaited before returning.
    pub fn upload(&self, width: u32, height: u32, bgra: &[u8]) -> Result<Texture, GpuError> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| GpuError::InvalidInput("texture dimensions overflow".into()))?;
        if expected != bgra.len() {
            return Err(GpuError::InvalidInput(format!(
                "upload expects {expected} bytes for {width}x{height}, got {}",
                bgra.len()
            )));
        }
        if expected as u64 > MAX_STAGING_BYTES {
            return Err(GpuError::InvalidInput(format!(
                "upload of {expected} bytes exceeds the staging limit"
            )));
        }
        unsafe {
            let texture = self.create_texture_inner(
                width,
                height,
                TextureFormat::Unorm8,
                vk::ImageTiling::OPTIMAL,
                vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::TRANSFER_SRC,
                None,
            )?;
            let (buffer, memory, ptr) =
                self.create_staging(bgra.len() as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
            ptr::copy_nonoverlapping(bgra.as_ptr(), ptr, bgra.len());
            let device = self.inner.device();
            device.unmap_memory(memory);
            let result = self.execute(
                |device, cmd| {
                    self.image_barrier(
                        device,
                        cmd,
                        texture.inner.image,
                        vk::ImageLayout::UNDEFINED,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    );
                    let region = vk::BufferImageCopy::default()
                        .buffer_offset(0)
                        .buffer_row_length(0)
                        .buffer_image_height(0)
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                        .image_extent(vk::Extent3D {
                            width,
                            height,
                            depth: 1,
                        });
                    let regions = [region];
                    device.cmd_copy_buffer_to_image(
                        cmd,
                        buffer,
                        texture.inner.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &regions,
                    );
                    self.image_barrier(
                        device,
                        cmd,
                        texture.inner.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    );
                    Ok(())
                },
                |device| {
                    device.destroy_buffer(buffer, None);
                    device.free_memory(memory, None);
                    self.inner.release(bgra.len() as u64);
                },
            );
            result?;
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
            self.inner.release(bgra.len() as u64);
            texture
                .inner
                .set_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            Ok(texture)
        }
    }

    /// Create a zeroed sampleable texture (used for the first transition's
    /// blank previous frame).
    pub fn blank(&self, width: u32, height: u32) -> Result<Texture, GpuError> {
        if width == 0
            || height == 0
            || width > self.inner.max_image_dimension
            || height > self.inner.max_image_dimension
        {
            return Err(GpuError::InvalidInput(format!(
                "texture size {width}x{height} is out of range (max {} per side)",
                self.inner.max_image_dimension
            )));
        }
        let pixels = u64::from(width)
            .checked_mul(u64::from(height))
            .ok_or_else(|| GpuError::InvalidInput("texture dimensions overflow".into()))?;
        if pixels > MAX_TEXTURE_PIXELS {
            return Err(GpuError::InvalidInput(format!(
                "texture {width}x{height} exceeds the {MAX_TEXTURE_PIXELS}-pixel limit"
            )));
        }
        let bytes = usize::try_from(
            pixels
                .checked_mul(4)
                .ok_or_else(|| GpuError::InvalidInput("texture bytes overflow".into()))?,
        )
        .map_err(|_| GpuError::InvalidInput("texture bytes do not fit in memory".into()))?;
        if bytes as u64 > MAX_STAGING_BYTES {
            return Err(GpuError::InvalidInput(format!(
                "blank texture of {bytes} bytes exceeds the staging limit"
            )));
        }
        self.upload(width, height, &vec![0u8; bytes])
    }

    /// Create an empty render-target texture (device-local, sampleable).
    pub fn create_target(&self, width: u32, height: u32) -> Result<Texture, GpuError> {
        unsafe {
            self.create_texture_inner(
                width,
                height,
                TextureFormat::Unorm8,
                vk::ImageTiling::OPTIMAL,
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC,
                None,
            )
        }
    }

    unsafe fn create_float_target(&self, width: u32, height: u32) -> Result<Texture, GpuError> {
        self.create_texture_inner(
            width,
            height,
            TextureFormat::Float32,
            vk::ImageTiling::OPTIMAL,
            vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::SAMPLED,
            None,
        )
    }

    /// Create an exportable DMA-BUF texture using a supported modifier.
    pub fn dmabuf_target(&self, width: u32, height: u32) -> Result<DmaBufTexture, GpuError> {
        let modifier = if self
            .inner
            .info
            .dmabuf_modifiers
            .contains(&DRM_FORMAT_MOD_LINEAR)
        {
            DRM_FORMAT_MOD_LINEAR
        } else {
            *self
                .inner
                .info
                .dmabuf_modifiers
                .first()
                .ok_or_else(|| GpuError::DmaBufUnsupported("no exportable modifier".into()))?
        };
        self.dmabuf_target_with_modifier(width, height, modifier)
    }

    /// Create an exportable DMA-BUF texture with a specific DRM format modifier
    /// negotiated with the compositor.
    pub fn dmabuf_target_with_modifier(
        &self,
        width: u32,
        height: u32,
        modifier: u64,
    ) -> Result<DmaBufTexture, GpuError> {
        if !self.inner.info.dmabuf_export {
            return Err(GpuError::DmaBufUnsupported(
                "device lacks external memory DMA-BUF support".into(),
            ));
        }
        if !self.inner.info.dmabuf_modifiers.contains(&modifier) {
            return Err(GpuError::DmaBufUnsupported(format!(
                "modifier {modifier:#x} is not supported by this GPU"
            )));
        }
        unsafe {
            let texture = self.create_texture_inner(
                width,
                height,
                TextureFormat::Unorm8,
                vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT,
                vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_DST
                    | vk::ImageUsageFlags::TRANSFER_SRC,
                Some(modifier),
            )?;
            let external = self.inner.external_memory_fd.as_ref().ok_or_else(|| {
                GpuError::DmaBufUnsupported("external memory fd not loaded".into())
            })?;
            let get_info = vk::MemoryGetFdInfoKHR::default()
                .memory(texture.inner.memory)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let raw_fd = external
                .get_memory_fd(&get_info)
                .map_err(|e| self.inner.vk_error("get_memory_fd", e))?;
            let fd = owned_fd(raw_fd, "get_memory_fd")?;
            // DRM-modifier images must be queried by memory-plane aspect
            // (VUID-vkGetImageSubresourceLayout-tiling-09433), not COLOR.
            let subresource = vk::ImageSubresource {
                aspect_mask: vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                mip_level: 0,
                array_layer: 0,
            };
            let layout = self
                .inner
                .device()
                .get_image_subresource_layout(texture.inner.image, subresource);
            if layout.offset > u32::MAX as u64
                || layout.row_pitch > u32::MAX as u64
                || layout.row_pitch == 0
            {
                return Err(GpuError::Operation(
                    "DMA-BUF layout has invalid stride/offset".into(),
                ));
            }
            Ok(DmaBufTexture {
                texture,
                fd,
                stride: layout.row_pitch as u32,
                offset: layout.offset as u32,
                modifier,
            })
        }
    }

    pub fn dmabuf_modifiers(&self) -> &[u64] {
        &self.inner.info.dmabuf_modifiers
    }

    /// Copy a texture to another same-sized texture (GPU-to-GPU, no readback).
    pub fn blit(&self, src: &Texture, dst: &Texture) -> Result<(), GpuError> {
        self.check_device(src)?;
        self.check_device(dst)?;
        if src.width() != dst.width() || src.height() != dst.height() {
            return Err(GpuError::InvalidInput(format!(
                "blit size mismatch: {}x{} -> {}x{}",
                src.width(),
                src.height(),
                dst.width(),
                dst.height()
            )));
        }
        let dummy = [src.clone(), src.clone(), src.clone()];
        self.draw(FS_COPY, dst, &dummy, [0.0f32; 32])
    }

    /// Copy a texture into a freshly allocated sampleable texture.
    pub fn copy_texture(&self, src: &Texture) -> Result<Texture, GpuError> {
        let dst = self.create_target(src.width(), src.height())?;
        self.blit(src, &dst)?;
        Ok(dst)
    }

    pub(crate) fn readback_inner(&self, texture: &TextureInner) -> Result<Vec<u8>, GpuError> {
        self.inner.check_lost()?;
        if texture.format != TextureFormat::Unorm8 {
            return Err(GpuError::InvalidInput(
                "readback is only implemented for UNORM8 textures".into(),
            ));
        }
        let width = texture.width;
        let height = texture.height;
        let bytes = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| GpuError::InvalidInput("readback dimensions overflow".into()))?;
        if bytes > MAX_STAGING_BYTES {
            return Err(GpuError::InvalidInput(format!(
                "readback of {bytes} bytes exceeds the staging limit"
            )));
        }
        let bytes_usize = usize::try_from(bytes)
            .map_err(|_| GpuError::InvalidInput("readback size does not fit in memory".into()))?;
        // SAFETY: staging memory is host-visible/coherent, unmapped before
        // submission (so error cleanup never frees mapped memory) and mapped
        // again only after the fence has completed the copy.
        unsafe {
            let (buffer, memory, _ptr) =
                self.create_staging(bytes, vk::BufferUsageFlags::TRANSFER_DST)?;
            let device = self.inner.device();
            device.unmap_memory(memory);
            let mut state = lock(&self.inner.state);
            if let Err(e) = self.inner.check_lost() {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
                self.inner.release(bytes);
                return Err(e);
            }
            let old_layout = texture.layout();
            let result = self.submit_locked(
                &mut state,
                |device, cmd| {
                    self.image_barrier(
                        device,
                        cmd,
                        texture.image,
                        old_layout,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    );
                    let region = vk::BufferImageCopy::default()
                        .buffer_offset(0)
                        .buffer_row_length(0)
                        .buffer_image_height(0)
                        .image_subresource(vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                        .image_extent(vk::Extent3D {
                            width,
                            height,
                            depth: 1,
                        });
                    let regions = [region];
                    device.cmd_copy_image_to_buffer(
                        cmd,
                        texture.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        buffer,
                        &regions,
                    );
                    self.image_barrier(
                        device,
                        cmd,
                        texture.image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    );
                    Ok(())
                },
                |device| {
                    device.destroy_buffer(buffer, None);
                    device.free_memory(memory, None);
                    self.inner.release(bytes);
                },
            );
            if result.is_ok() {
                texture.set_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
            }
            drop(state);
            result?;
            let mapped = match device.map_memory(memory, 0, bytes, vk::MemoryMapFlags::empty()) {
                Ok(mapped) => mapped,
                Err(e) => {
                    device.destroy_buffer(buffer, None);
                    device.free_memory(memory, None);
                    self.inner.release(bytes);
                    return Err(self.inner.vk_error("map readback memory", e));
                }
            };
            let mut out = vec![0u8; bytes_usize];
            ptr::copy_nonoverlapping(mapped as *const u8, out.as_mut_ptr(), bytes_usize);
            device.unmap_memory(memory);
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
            self.inner.release(bytes);
            Ok(out)
        }
    }

    /// Draw one shader entry point into `target`.
    // SAFETY: device identity, target/source aliasing and source layouts are
    // validated before recording; the render pass writes the full target and
    // waits its fence under the device lock before layouts are updated.
    pub(crate) fn draw(
        &self,
        entry: &'static CStr,
        target: &Texture,
        sources: &[Texture; 3],
        params: [f32; 32],
    ) -> Result<(), GpuError> {
        self.inner.check_lost()?;
        self.check_device(target)?;
        let mut unique_sources: Vec<&Texture> = Vec::new();
        for source in sources {
            self.check_device(source)?;
            if Arc::ptr_eq(&target.inner, &source.inner) {
                return Err(GpuError::InvalidInput(
                    "draw target aliases a source texture".into(),
                ));
            }
            if !unique_sources
                .iter()
                .any(|seen| Arc::ptr_eq(&seen.inner, &source.inner))
            {
                unique_sources.push(source);
            }
        }
        let mut state = lock(&self.inner.state);
        self.inner.check_lost()?;
        // Layouts are protected by the device lock; snapshot only while holding it.
        let source_layouts: Vec<vk::ImageLayout> = unique_sources
            .iter()
            .map(|source| source.inner.layout())
            .collect();
        let device = &self.inner.device;
        unsafe {
            let pipeline =
                Gpu::ensure_pipeline(&self.inner, &mut state, target.inner.format.vk(), entry)?;
            let render_pass =
                Gpu::ensure_render_pass(&self.inner, &mut state, target.inner.format.vk())?;
            // Upload uniform parameters.
            ptr::copy_nonoverlapping(params.as_ptr(), state.uniform_ptr as *mut f32, params.len());
            // Bind descriptors (descriptor set is idle: every submit waits).
            let buffer_info = vk::DescriptorBufferInfo::default()
                .buffer(state.uniform_buffer)
                .offset(0)
                .range(UNIFORM_BYTES as u64);
            let image_infos = [
                vk::DescriptorImageInfo::default()
                    .image_view(sources[0].inner.view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
                vk::DescriptorImageInfo::default()
                    .image_view(sources[1].inner.view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
                vk::DescriptorImageInfo::default()
                    .image_view(sources[2].inner.view)
                    .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL),
            ];
            let buffer_ref = [buffer_info];
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(state.descriptor_set)
                    .dst_binding(0)
                    .descriptor_count(1)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .buffer_info(&buffer_ref),
                vk::WriteDescriptorSet::default()
                    .dst_set(state.descriptor_set)
                    .dst_binding(1)
                    .descriptor_count(1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(std::slice::from_ref(&image_infos[0])),
                vk::WriteDescriptorSet::default()
                    .dst_set(state.descriptor_set)
                    .dst_binding(2)
                    .descriptor_count(1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(std::slice::from_ref(&image_infos[1])),
                vk::WriteDescriptorSet::default()
                    .dst_set(state.descriptor_set)
                    .dst_binding(3)
                    .descriptor_count(1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(std::slice::from_ref(&image_infos[2])),
            ];
            device.update_descriptor_sets(&writes, &[]);

            let fb_key = (render_pass, target.inner.view);
            let framebuffer = match state.framebuffers.get(&fb_key).copied() {
                Some(framebuffer) => framebuffer,
                None => {
                    let attachments = [target.inner.view];
                    let framebuffer_info = vk::FramebufferCreateInfo::default()
                        .render_pass(render_pass)
                        .attachment_count(1)
                        .attachments(&attachments)
                        .width(target.inner.width)
                        .height(target.inner.height)
                        .layers(1);
                    let framebuffer = device
                        .create_framebuffer(&framebuffer_info, None)
                        .map_err(|e| self.inner.vk_error("create_framebuffer", e))?;
                    state.framebuffers.insert(fb_key, framebuffer);
                    framebuffer
                }
            };
            let old_layout = target.inner.layout();
            let target_image = target.inner.image;
            let width = target.inner.width;
            let height = target.inner.height;
            let descriptor_set = state.descriptor_set;
            let pipeline_layout = state.pipeline_layout;
            let result = self.submit_locked(
                &mut state,
                |device, cmd| {
                    for (source, old) in unique_sources.iter().zip(source_layouts.iter().copied()) {
                        if old != vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL {
                            self.image_barrier(
                                device,
                                cmd,
                                source.inner.image,
                                old,
                                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                            );
                        }
                    }
                    self.image_barrier(
                        device,
                        cmd,
                        target_image,
                        old_layout,
                        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    );
                    let render_area = vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width, height },
                    };
                    let pass_begin = vk::RenderPassBeginInfo::default()
                        .render_pass(render_pass)
                        .framebuffer(framebuffer)
                        .render_area(render_area);
                    device.cmd_begin_render_pass(cmd, &pass_begin, vk::SubpassContents::INLINE);
                    device.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    device.cmd_bind_descriptor_sets(
                        cmd,
                        vk::PipelineBindPoint::GRAPHICS,
                        pipeline_layout,
                        0,
                        &[descriptor_set],
                        &[],
                    );
                    device.cmd_set_viewport(
                        cmd,
                        0,
                        &[vk::Viewport {
                            x: 0.0,
                            y: 0.0,
                            width: width as f32,
                            height: height as f32,
                            min_depth: 0.0,
                            max_depth: 1.0,
                        }],
                    );
                    device.cmd_set_scissor(cmd, 0, &[render_area]);
                    device.cmd_draw(cmd, 3, 1, 0, 0);
                    device.cmd_end_render_pass(cmd);
                    self.image_barrier(
                        device,
                        cmd,
                        target_image,
                        vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                        vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    );
                    Ok(())
                },
                |_device| {},
            );
            match result {
                Ok(()) => {
                    target
                        .inner
                        .set_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                    for source in &unique_sources {
                        source
                            .inner
                            .set_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
                    }
                    Ok(())
                }
                Err(e) => Err(e),
            }
        }
    }

    /// Copy `src` into `dst` through a transfer command (used for linear
    /// DMA-BUF presentation targets, which need not support color attachment).
    // SAFETY: device identity/alias checks run first; both images are
    // transitioned, copied and restored while holding the device lock with a
    // fence wait before returning.
    pub fn copy_into(&self, src: &Texture, dst: &Texture) -> Result<(), GpuError> {
        self.check_device(src)?;
        self.check_device(dst)?;
        if Arc::ptr_eq(&src.inner, &dst.inner) {
            return Err(GpuError::InvalidInput(
                "copy source and destination are the same texture".into(),
            ));
        }
        if src.width() != dst.width() || src.height() != dst.height() {
            return Err(GpuError::InvalidInput(format!(
                "copy size mismatch: {}x{} -> {}x{}",
                src.width(),
                src.height(),
                dst.width(),
                dst.height()
            )));
        }
        self.inner.check_lost()?;
        let mut state = lock(&self.inner.state);
        let src_image = src.inner.image;
        let dst_image = dst.inner.image;
        let src_old = src.inner.layout();
        let dst_old = dst.inner.layout();
        let width = src.inner.width;
        let height = src.inner.height;
        let result = self.submit_locked(
            &mut state,
            |device, cmd| {
                self.image_barrier(
                    device,
                    cmd,
                    src_image,
                    src_old,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                );
                self.image_barrier(
                    device,
                    cmd,
                    dst_image,
                    dst_old,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                );
                let copy = vk::ImageCopy::default()
                    .src_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .dst_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    });
                unsafe {
                    device.cmd_copy_image(
                        cmd,
                        src_image,
                        vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                        dst_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[copy],
                    );
                }
                self.image_barrier(
                    device,
                    cmd,
                    src_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                );
                self.image_barrier(
                    device,
                    cmd,
                    dst_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                );
                Ok(())
            },
            |_| {},
        );
        result?;
        src.inner
            .set_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        dst.inner
            .set_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        Ok(())
    }

    /// Cover-fit `src` into an output of `dst_w` x `dst_h` using the same
    /// crop rectangle and filters as the CPU renderer (Triangle downscale,
    /// Lanczos3 upscale).
    pub fn scale_cover(&self, src: &Texture, dst_w: u32, dst_h: u32) -> Result<Texture, GpuError> {
        self.check_device(src)?;
        if dst_w == 0 || dst_h == 0 {
            return self.blank(dst_w, dst_h);
        }
        if dst_w > self.inner.max_image_dimension || dst_h > self.inner.max_image_dimension {
            return Err(GpuError::InvalidInput(format!(
                "target size {dst_w}x{dst_h} is out of range (max {} per side)",
                self.inner.max_image_dimension
            )));
        }
        self.inner.check_lost()?;
        let (sw, sh) = (src.width() as f64, src.height() as f64);
        if src.width() == dst_w && src.height() == dst_h {
            return Ok(src.clone());
        }
        if sw == 0.0 || sh == 0.0 {
            return self.blank(dst_w, dst_h);
        }
        let scale = (dst_w as f64 / sw).max(dst_h as f64 / sh);
        let crop_w = ((dst_w as f64 / scale).round() as u32).clamp(1, src.width());
        let crop_h = ((dst_h as f64 / scale).round() as u32).clamp(1, src.height());
        let x0 = (src.width() - crop_w) / 2;
        let y0 = (src.height() - crop_h) / 2;
        let kernel_kind = if dst_w >= src.width() || dst_h >= src.height() {
            1.0f32 // Lanczos3
        } else {
            0.0f32 // Triangle
        };
        let support = if kernel_kind > 0.5 { 3.0f32 } else { 1.0f32 };
        unsafe {
            let mid = self.create_float_target(crop_w, dst_h)?;
            let ratio_v = crop_h as f32 / dst_h as f32;
            let sratio_v = ratio_v.max(1.0);
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[crop_w as f32, dst_h as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[crop_w as f32, crop_h as f32, 0.0, 0.0]);
            p[8..12].copy_from_slice(&[ratio_v, sratio_v, support * sratio_v, kernel_kind]);
            p[12..16].copy_from_slice(&[x0 as f32, y0 as f32, 0.0, 0.0]);
            let dummy = [src.clone(), src.clone(), src.clone()];
            self.draw(FS_SCALE_V, &mid, &dummy, p)?;

            let out = self.create_target(dst_w, dst_h)?;
            let ratio_h = crop_w as f32 / dst_w as f32;
            let sratio_h = ratio_h.max(1.0);
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[dst_w as f32, dst_h as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[crop_w as f32, dst_h as f32, 0.0, 0.0]);
            p[8..12].copy_from_slice(&[ratio_h, sratio_h, support * sratio_h, kernel_kind]);
            let dummy = [mid.clone(), mid.clone(), mid.clone()];
            self.draw(FS_SCALE_H, &out, &dummy, p)?;
            Ok(out)
        }
    }
}

impl TextureInner {
    /// Current image layout. Callers must hold the device state lock; the
    /// atomic only avoids needing &mut access through shared `Arc`s.
    fn layout(&self) -> vk::ImageLayout {
        vk::ImageLayout::from_raw(self.layout.load(Ordering::SeqCst))
    }

    fn set_layout(&self, layout: vk::ImageLayout) {
        self.layout.store(layout.as_raw(), Ordering::SeqCst);
    }
}

/// GPU transition state: owns the target texture, any blur preparation
/// textures and references to the old/new frames.
pub struct Transition {
    gpu: Gpu,
    old: Texture,
    new: Texture,
    spec: TransitionSpec,
    prepared: bool,
    blurred: Option<Texture>,
}

impl Transition {
    pub fn new(
        gpu: &Gpu,
        old: &Texture,
        new: &Texture,
        spec: TransitionSpec,
    ) -> Result<Self, GpuError> {
        gpu.check_device(old)?;
        gpu.check_device(new)?;
        if old.width() != new.width() || old.height() != new.height() {
            return Err(GpuError::InvalidInput(format!(
                "transition size mismatch: {}x{} vs {}x{}",
                old.width(),
                old.height(),
                new.width(),
                new.height()
            )));
        }
        Ok(Self {
            gpu: gpu.clone(),
            old: old.clone(),
            new: new.clone(),
            spec,
            prepared: false,
            blurred: None,
        })
    }

    pub fn prepare(&mut self) -> Result<(), GpuError> {
        if self.prepared {
            return Ok(());
        }
        if self.spec.effect == Effect::Blur {
            let w = self.old.width();
            let h = self.old.height();
            let bw = (w / 4).max(1);
            let bh = (h / 4).max(1);
            // Downsample (box average over the exact CPU block bounds).
            let small_a = self.gpu.create_target(bw, bh)?;
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[bw as f32, bh as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[w as f32, h as f32, 0.0, 0.0]);
            self.gpu.draw(
                FS_BLUR_DOWN,
                &small_a,
                &[self.old.clone(), self.old.clone(), self.old.clone()],
                p,
            )?;
            // Horizontal then vertical radius-2 box blur with edge clamping.
            let small_b = self.gpu.create_target(bw, bh)?;
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[bw as f32, bh as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[1.0, 0.0, 0.0, 0.0]);
            self.gpu.draw(
                FS_BLUR_BOX,
                &small_b,
                &[small_a.clone(), small_a.clone(), small_a.clone()],
                p,
            )?;
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[bw as f32, bh as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[0.0, 0.0, 0.0, 0.0]);
            self.gpu.draw(
                FS_BLUR_BOX,
                &small_a,
                &[small_b.clone(), small_b.clone(), small_b.clone()],
                p,
            )?;
            // Bilinear upsample into the full-size blurred frame.
            let blurred = self.gpu.create_target(w, h)?;
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[w as f32, h as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[bw as f32, bh as f32, 0.0, 0.0]);
            self.gpu.draw(
                FS_BLUR_UP,
                &blurred,
                &[small_a.clone(), small_a.clone(), small_a.clone()],
                p,
            )?;
            self.blurred = Some(blurred);
        }
        self.prepared = true;
        Ok(())
    }

    /// Render one frame into `target` (same dimensions as old/new).
    pub fn render_into(&mut self, target: &Texture, progress: f64) -> Result<(), GpuError> {
        if target.width() != self.old.width() || target.height() != self.old.height() {
            return Err(GpuError::InvalidInput(
                "transition target size does not match frames".into(),
            ));
        }
        let t = self.spec.easing.apply(progress);
        if self.spec.effect == Effect::Cut || t >= 1.0 {
            return self.gpu.blit(&self.new, target);
        }
        if t <= 0.0 {
            return self.gpu.blit(&self.old, target);
        }
        self.prepare()?;
        let w = self.old.width();
        let h = self.old.height();
        let wf = w as f32;
        let hf = h as f32;
        let weight = (t.clamp(0.0, 1.0) * 256.0).round() as u32;
        let backward = matches!(self.spec.direction, Direction::Backward);
        let forward = !backward;
        let (entry_name, params) = match self.spec.effect {
            Effect::Slide => {
                let shift = ((t * w as f64).round() as usize).min(w as usize) as u32;
                if shift == 0 {
                    return self.gpu.blit(&self.old, target);
                }
                if shift >= w {
                    return self.gpu.blit(&self.new, target);
                }
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[wf, hf, shift as f32, if backward { 1.0 } else { 0.0 }]);
                return self.gpu.draw(
                    FS_SLIDE,
                    target,
                    &[self.old.clone(), self.new.clone(), self.old.clone()],
                    p,
                );
            }
            Effect::Fade => {
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[wf, hf, weight as f32, 0.0]);
                (FS_FADE, p)
            }
            Effect::Zoom => {
                let scale = 1.0 + 0.12 * t;
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[wf, hf, weight as f32, scale as f32]);
                p[4..8].copy_from_slice(&[wf / 2.0, hf / 2.0, 0.0, 0.0]);
                (FS_ZOOM, p)
            }
            Effect::Blur => {
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[wf, hf, weight as f32, 0.0]);
                (FS_BLUR, p)
            }
            Effect::Wipe => {
                let boundary = ((t * w as f64).round() as usize).min(w as usize) as u32;
                if boundary == 0 {
                    return self.gpu.blit(&self.old, target);
                }
                if boundary >= w {
                    return self.gpu.blit(&self.new, target);
                }
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[
                    wf,
                    hf,
                    boundary as f32,
                    if forward { 1.0 } else { 0.0 },
                ]);
                (FS_WIPE, p)
            }
            Effect::Circle => {
                // Exact integer comparison: CPU checks
                // dx^2 + dy^2 <= radius^2 in f64, where 2*dx and 2*dy are
                // integers. Multiply both sides by 4 and floor the threshold;
                // because the left side is an integer, <= floor(rhs) is exact.
                let span = ((w as f64 - 1.0).powi(2) + (h as f64 - 1.0).powi(2)) * t * t;
                let threshold = span.floor().clamp(0.0, u32::MAX as f64) as u32;
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[wf, hf, 0.0, 0.0]);
                p[4] = f32::from_bits(threshold);
                (FS_CIRCLE, p)
            }
            Effect::Split => {
                let boundary = ((t * w as f64).round() as usize).min(w as usize) as u32;
                if boundary == 0 {
                    return self.gpu.blit(&self.old, target);
                }
                if boundary >= w {
                    return self.gpu.blit(&self.new, target);
                }
                let mut p = [0.0f32; 32];
                p[0..4].copy_from_slice(&[
                    wf,
                    hf,
                    boundary as f32,
                    if forward { 1.0 } else { 0.0 },
                ]);
                p[4..8].copy_from_slice(&[(h / 2) as f32, 0.0, 0.0, 0.0]);
                (FS_SPLIT, p)
            }
            Effect::Cut => unreachable!("cut returned above"),
        };
        let third = self.blurred.clone().unwrap_or_else(|| self.old.clone());
        self.gpu.draw(
            entry_name,
            target,
            &[self.old.clone(), self.new.clone(), third],
            params,
        )
    }
}

struct Probe {
    physical_device: vk::PhysicalDevice,
    queue_family: u32,
    extensions: Vec<&'static CStr>,
    external_memory_fd_enabled: bool,
    dmabuf_export: bool,
    dmabuf_modifiers: Vec<u64>,
    info: ProbeInfo,
}

struct ProbeInfo {
    device_name: String,
    device_type: &'static str,
    vendor_id: u32,
    device_id: u32,
    api_version: String,
    driver_version: String,
    render_node: Option<PathBuf>,
    drm_devices: Vec<u64>,
}

impl Default for State {
    fn default() -> Self {
        // Only used as a placeholder before the real State is created in
        // Gpu::init; no methods are called on it.
        Self {
            command_pool: vk::CommandPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            descriptor_set: vk::DescriptorSet::null(),
            descriptor_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            uniform_buffer: vk::Buffer::null(),
            uniform_memory: vk::DeviceMemory::null(),
            uniform_ptr: 0,
            fence: vk::Fence::null(),
            shader: vk::ShaderModule::null(),
            render_passes: HashMap::new(),
            pipelines: HashMap::new(),
            framebuffers: HashMap::new(),
        }
    }
}

fn full_subresource_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .base_mip_level(0)
        .level_count(1)
        .base_array_layer(0)
        .layer_count(1)
}

fn find_memory_type(
    properties: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..properties.memory_type_count).find(|&i| {
        type_bits & (1 << i) != 0
            && properties.memory_types[i as usize]
                .property_flags
                .contains(flags)
    })
}

unsafe fn create_shader_module(device: &ash::Device) -> Result<vk::ShaderModule, GpuError> {
    let words: Vec<u32> = SPIRV
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let info = vk::ShaderModuleCreateInfo::default().code(&words);
    device
        .create_shader_module(&info, None)
        .map_err(|e| GpuError::Init(format!("shader module: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu_or_skip() -> Option<Gpu> {
        match Gpu::new() {
            Ok(gpu) => Some(gpu),
            Err(e) => {
                eprintln!("no hardware GPU, skipping: {e}");
                None
            }
        }
    }

    #[test]
    fn invalid_inputs_are_rejected() {
        let Some(gpu) = gpu_or_skip() else { return };
        assert!(matches!(
            gpu.upload(4, 4, &[0u8; 8]),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(
            gpu.create_target(0, 4),
            Err(GpuError::InvalidInput(_))
        ));
        let a = gpu.blank(4, 4).unwrap();
        let b = gpu.blank(8, 8).unwrap();
        assert!(matches!(gpu.blit(&a, &b), Err(GpuError::InvalidInput(_))));
        assert!(matches!(
            gpu.copy_into(&a, &b),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(
            gpu.dmabuf_target_with_modifier(4, 4, 0xdead_beef),
            Err(GpuError::DmaBufUnsupported(_))
        ));
        assert!(matches!(gpu.blank(0, 4), Err(GpuError::InvalidInput(_))));
        assert!(matches!(
            gpu.blank(100_000, 100_000),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(
            gpu.blank(16_384, 16_384),
            Err(GpuError::InvalidInput(_))
        ));
        let a = gpu.blank(4, 4).unwrap();
        assert!(matches!(
            gpu.copy_into(&a, &a),
            Err(GpuError::InvalidInput(_))
        ));
        assert!(matches!(gpu.blit(&a, &a), Err(GpuError::InvalidInput(_))));
        if let Ok(other) = Gpu::new() {
            let foreign = other.blank(4, 4).unwrap();
            assert!(matches!(
                gpu.blit(&a, &foreign),
                Err(GpuError::InvalidInput(_))
            ));
            assert!(matches!(
                gpu.scale_cover(&foreign, 8, 8),
                Err(GpuError::InvalidInput(_))
            ));
            assert!(matches!(
                gpu.scale_cover(&foreign, foreign.width(), foreign.height()),
                Err(GpuError::InvalidInput(_))
            ));
            assert!(matches!(
                Transition::new(
                    &gpu,
                    &a,
                    &foreign,
                    TransitionSpec {
                        effect: Effect::Fade,
                        direction: Direction::Flat,
                        easing: crate::Easing::Linear,
                    }
                ),
                Err(GpuError::InvalidInput(_))
            ));
        }
    }

    #[test]
    fn lost_device_returns_device_lost_without_panicking() {
        let Some(gpu) = gpu_or_skip() else { return };
        let tex = gpu.blank(8, 8).unwrap();
        assert!(tex.readback().is_ok());
        gpu.inner.mark_lost();
        assert!(gpu.is_lost());
        assert!(matches!(gpu.blank(8, 8), Err(GpuError::DeviceLost)));
        assert!(matches!(tex.readback(), Err(GpuError::DeviceLost)));
        assert!(matches!(
            gpu.scale_cover(&tex, 4, 4),
            Err(GpuError::DeviceLost)
        ));
    }

    #[test]
    fn concurrent_readbacks_keep_layout_and_bytes_consistent() {
        let Some(gpu) = gpu_or_skip() else { return };
        let pixels: Vec<u8> = (0..(32 * 32 * 4)).map(|i| (i % 251) as u8).collect();
        let tex = gpu.upload(32, 32, &pixels).unwrap();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let tex = tex.clone();
                std::thread::spawn(move || tex.readback())
            })
            .collect();
        for handle in handles {
            let out = handle.join().unwrap().expect("readback");
            assert_eq!(out, pixels);
        }
    }

    #[test]
    fn resources_can_be_created_and_dropped_repeatedly() {
        let Some(gpu) = gpu_or_skip() else { return };
        for i in 0..5u32 {
            let pixels = vec![(i * 20) as u8; 16 * 16 * 4];
            let a = gpu.upload(16, 16, &pixels).unwrap();
            let b = gpu.upload(16, 16, &vec![255u8; 16 * 16 * 4]).unwrap();
            let mut tr = Transition::new(
                &gpu,
                &a,
                &b,
                TransitionSpec {
                    effect: Effect::Fade,
                    direction: Direction::Flat,
                    easing: crate::Easing::Linear,
                },
            )
            .unwrap();
            tr.prepare().unwrap();
            let target = gpu.create_target(16, 16).unwrap();
            tr.render_into(&target, 0.5).unwrap();
            let out = target.readback().unwrap();
            assert_eq!(out.len(), 16 * 16 * 4);
        }
        // A fresh context after dropping the first one still works.
        drop(gpu);
        let Some(gpu) = gpu_or_skip() else { return };
        let tex = gpu.blank(4, 4).unwrap();
        assert_eq!(tex.readback().unwrap().len(), 4 * 4 * 4);
    }

    #[test]
    fn repeated_allocations_release_budget_without_growth() {
        let Some(gpu) = gpu_or_skip() else { return };
        let pixels = vec![7u8; 32 * 32 * 4];
        for i in 0..200u32 {
            let a = gpu.upload(32, 32, &pixels).unwrap();
            let b = gpu.upload(32, 32, &pixels).unwrap();
            let target = gpu.create_target(32, 32).unwrap();
            gpu.blit(&a, &target).unwrap();
            let back = target.readback().unwrap();
            assert_eq!(back.len(), pixels.len());
            drop((a, b, target, back));
            if i % 50 == 0 && gpu.inner.lost.load(Ordering::SeqCst) {
                break;
            }
        }
        let outstanding = gpu.inner.allocated_bytes.load(Ordering::SeqCst);
        assert!(
            outstanding <= 1024 * 1024,
            "GPU budget not released after repeated allocations: {outstanding} bytes"
        );
    }
}

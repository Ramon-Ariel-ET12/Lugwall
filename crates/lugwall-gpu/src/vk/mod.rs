//! Safe wrapper around the Vulkan objects used by Lugwall.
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
            // call on a hung/lost device. The budget counter still drops so
            // diagnostics/fallback admission do not treat leaked handles as
            // reusable GPU capacity.
            self.gpu.release(self.allocation_bytes);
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

/// A texture backed by an exported DMA-BUF file descriptor.
pub struct DmaBufTexture {
    texture: Texture,
    fd: OwnedFd,
    stride: u32,
    offset: u32,
    modifier: u64,
}

/// Handle to the initialized Vulkan device.
#[derive(Clone)]
pub struct Gpu {
    pub(crate) inner: Arc<Inner>,
}

impl TextureInner {
    /// Current image layout. Callers must hold the device state lock; the
    /// atomic only avoids needing &mut access through shared `Arc`s.
    pub(crate) fn layout(&self) -> vk::ImageLayout {
        vk::ImageLayout::from_raw(self.layout.load(Ordering::SeqCst))
    }

    pub(crate) fn set_layout(&self, layout: vk::ImageLayout) {
        self.layout.store(layout.as_raw(), Ordering::SeqCst);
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

mod device;
mod inner;
mod resources;
mod scale;
#[cfg(test)]
mod tests;
mod transition;

pub use transition::Transition;

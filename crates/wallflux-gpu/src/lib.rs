//! Wallflux GPU rendering backend.
//!
//! A small, safe Vulkan interface built on `ash` for exactly the operations
//! Wallflux needs: uploading decoded images, cover-fit scaling, transition
//! effects, blur preparation, readback for tests/compatibility fallback, and
//! DMA-BUF export for zero-copy Wayland presentation.
//!
//! # Design
//!
//! * One headless `VkDevice` (no WSI/swapchain; presentation goes through
//!   `linux-dmabuf` from the wallpaper crate).
//! * Software rasterizers (`llvmpipe`/`lavapipe`) are rejected: the GPU
//!   backend is only reported as hardware acceleration when a real GPU renders.
//! * All Vulkan calls live in this crate and are serialized behind one device
//!   mutex; the public API is safe RAII (`Gpu`, `Texture`, `DmaBufTexture`,
//!   `Transition`). Textures own their device reference, so dropping them in
//!   any order is safe.
//! * Every operation submits and waits for its queue fence, so CPU access
//!   (readback, DMA-BUF commit) never races GPU writes. Explicit Wayland
//!   presentation synchronization is handled by the wallpaper crate with DRM
//!   syncobj timelines signaled after that fence; implicit DMA-BUF sync is the
//!   fallback.
//!
//! # Safety
//!
//! All `unsafe` Vulkan calls live in `vk.rs`. The public types enforce the
//! invariants the device lock relies on: every operation serializes through one
//! device mutex, every submitted command waits for its fence before the lock is
//! released, textures/transitions validate device identity and reject aliasing or
//! invalid sizes, and drops are ordered so textures outlive no device
//! destruction. After a lost device, child objects are left to the driver rather
//! than destroyed against a hung device.
//!
//! Shaders are compiled from WGSL to SPIR-V at build time by `build.rs`.

mod error;
mod vk;

pub use error::GpuError;
pub use vk::{DmaBufTexture, Gpu, GpuInfo, Texture, Transition};

/// Subset of the wallpaper transition effects understood by the GPU shaders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Slide,
    Fade,
    Cut,
    Zoom,
    Blur,
    Wipe,
    Circle,
    Split,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
    Flat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Easing {
    Linear,
    EaseIn,
    EaseOut,
    EaseInOut,
}

impl Easing {
    pub fn apply(&self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseIn => t * t * t,
            Self::EaseOut => 1.0 - (1.0 - t).powi(3),
            Self::EaseInOut if t < 0.5 => 4.0 * t * t * t,
            Self::EaseInOut => 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0,
        }
    }
}

/// Parameters shared by CPU and GPU transitions.
#[derive(Debug, Clone, Copy)]
pub struct TransitionSpec {
    pub effect: Effect,
    pub direction: Direction,
    pub easing: Easing,
}

/// The DRM fourcc for `ARGB8888` (memory order B, G, R, A).
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// `DRM_FORMAT_MOD_LINEAR`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

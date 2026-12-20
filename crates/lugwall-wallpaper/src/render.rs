//! Backend-neutral frame rendering: CPU reference implementation and the
//! optional GPU implementation behind one trait.
//!
//! The engine owns pacing, cancellation and presentation; a [`FrameRenderer`]
//! only turns a decoded image into a cover-fitted frame, allocates work
//! targets and renders transition frames. Both backends implement the same
//! logical operations with the same effects and easing.

use std::sync::Arc;

use thiserror::Error;

use crate::decode::{cover_fit, Decoded};
use crate::transition::{Direction, Easing, Effect, Transition};

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("backend mismatch: {0}")]
    Backend(String),
    #[error("frame size mismatch: {0}")]
    Size(String),
    #[error("GPU rendering failed: {0}")]
    Gpu(String),
    #[error("presentation failed: {0}")]
    Present(String),
    #[error("presentation backpressure: {0}")]
    Backpressure(String),
    #[error("frame is still shared and cannot be used as a render target")]
    SharedTarget,
}

#[cfg(feature = "gpu")]
impl From<lugwall_gpu::GpuError> for RenderError {
    fn from(value: lugwall_gpu::GpuError) -> Self {
        if matches!(value, lugwall_gpu::GpuError::DeviceLost) {
            Self::Gpu("device lost".into())
        } else {
            Self::Gpu(value.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RendererKind {
    Cpu,
    Gpu,
}

/// One frame in the renderer's native representation (CPU BGRA bytes or a
/// GPU texture). Clones are cheap: CPU frames share an `Arc`, GPU frames share
/// the texture handle.
#[derive(Clone)]
pub enum Frame {
    Cpu(Arc<Vec<u8>>),
    #[cfg(feature = "gpu")]
    Gpu(lugwall_gpu::Texture),
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cpu(bytes) => f
                .debug_struct("Frame::Cpu")
                .field("bytes", &bytes.len())
                .finish(),
            #[cfg(feature = "gpu")]
            Self::Gpu(tex) => f
                .debug_struct("Frame::Gpu")
                .field("width", &tex.width())
                .field("height", &tex.height())
                .finish(),
        }
    }
}

impl PartialEq for Frame {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Cpu(a), Self::Cpu(b)) => a.as_ref() == b.as_ref(),
            #[cfg(feature = "gpu")]
            (Self::Gpu(a), Self::Gpu(b)) => a.same(b),
            #[cfg(feature = "gpu")]
            _ => false,
        }
    }
}

impl Frame {
    pub fn matches_size(&self, width: u32, height: u32) -> bool {
        match self {
            Self::Cpu(bytes) => crate::decode::checked_frame_bytes(width, height)
                .is_ok_and(|len| bytes.len() == len),
            #[cfg(feature = "gpu")]
            Self::Gpu(tex) => tex.width() == width && tex.height() == height,
        }
    }

    pub fn as_cpu(&self) -> Option<&[u8]> {
        match self {
            Self::Cpu(bytes) => Some(bytes),
            #[cfg(feature = "gpu")]
            Self::Gpu(_) => None,
        }
    }

    /// Copy a frame to CPU memory (readback for GPU frames).
    pub fn to_bytes(&self) -> Result<Vec<u8>, RenderError> {
        match self {
            Self::Cpu(bytes) => Ok(bytes.as_ref().clone()),
            #[cfg(feature = "gpu")]
            Self::Gpu(tex) => Ok(tex.readback()?),
        }
    }
}

/// Per-output transition job bound to one renderer.
pub trait FrameTransition: Send + Sync {
    /// Expensive one-time setup before the animation clock starts.
    fn prepare(&mut self) -> Result<(), RenderError>;
    /// Render one frame into `out` at normalized `progress` (0 = old, 1 = new).
    /// The source and destination frames may change between calls when the
    /// media is animated; implementations must consume the supplied frames.
    fn render(
        &mut self,
        out: &mut Frame,
        old: &Frame,
        new: &Frame,
        progress: f64,
    ) -> Result<(), RenderError>;
}

/// Rendering operations shared by the CPU and GPU backends.
pub trait FrameRenderer: Send + Sync {
    fn kind(&self) -> RendererKind;
    fn cover_fit(&self, src: &Decoded, dst_w: u32, dst_h: u32) -> Result<Frame, RenderError>;
    fn blank(&self, width: u32, height: u32) -> Result<Frame, RenderError>;
    /// Deep, independent copy of an immutable frame snapshot. CPU frames copy
    /// their pixels; GPU frames copy the texture without reading back to CPU.
    fn clone_frame(&self, src: &Frame) -> Result<Frame, RenderError>;
    /// Allocate a work target for transition frames.
    fn create_target(&self, width: u32, height: u32) -> Result<Frame, RenderError>;
    #[allow(clippy::too_many_arguments)]
    fn transition(
        &self,
        old: &Frame,
        new: &Frame,
        width: u32,
        height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Result<Box<dyn FrameTransition>, RenderError>;
    /// Pixels for tests/fallback (GPU readback).
    fn frame_bytes(&self, frame: &Frame) -> Result<Vec<u8>, RenderError>;
}

/// Diagnostics reported by `lugwall status`.
#[derive(Debug, Clone)]
pub struct GraphicsInfo {
    pub requested: &'static str,
    pub selected: &'static str,
    pub api: Option<&'static str>,
    pub device_name: Option<String>,
    pub device_type: Option<String>,
    pub vendor_id: Option<u32>,
    pub device_id: Option<u32>,
    pub driver_version: Option<String>,
    pub presentation: String,
    pub dmabuf: bool,
    pub explicit_sync: bool,
    pub capabilities: GraphicsCapabilities,
    pub fallback_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GraphicsCapabilities {
    pub scaling: bool,
    pub transitions: bool,
    pub blur: bool,
    pub dmabuf_export: bool,
    pub explicit_sync: bool,
}

impl GraphicsInfo {
    pub fn cpu(requested: &'static str, _backend: &'static str, presentation: &str) -> Self {
        Self {
            requested,
            selected: "cpu",
            api: None,
            device_name: None,
            device_type: None,
            vendor_id: None,
            device_id: None,
            driver_version: None,
            presentation: presentation.to_string(),
            dmabuf: false,
            explicit_sync: false,
            capabilities: GraphicsCapabilities {
                scaling: false,
                transitions: false,
                blur: false,
                dmabuf_export: false,
                explicit_sync: false,
            },
            fallback_reason: None,
        }
    }
}

/// CPU reference renderer.
#[derive(Debug, Default, Clone, Copy)]
pub struct CpuRenderer;

struct CpuJob {
    transition: Transition<'static>,
    pixels: usize,
}

#[cfg(not(feature = "gpu"))]
fn cpu_target_mut(out: &mut Frame) -> Result<&mut Arc<Vec<u8>>, RenderError> {
    let Frame::Cpu(bytes) = out;
    Ok(bytes)
}

#[cfg(feature = "gpu")]
fn cpu_target_mut(out: &mut Frame) -> Result<&mut Arc<Vec<u8>>, RenderError> {
    match out {
        Frame::Cpu(bytes) => Ok(bytes),
        Frame::Gpu(_) => Err(RenderError::Backend(
            "CPU transition needs a CPU target".into(),
        )),
    }
}

type CpuPixels<'a> = (&'a Arc<Vec<u8>>, &'a Arc<Vec<u8>>);

#[cfg(not(feature = "gpu"))]
fn cpu_pair<'a>(old: &'a Frame, new: &'a Frame) -> Result<CpuPixels<'a>, RenderError> {
    let (Frame::Cpu(old_bytes), Frame::Cpu(new_bytes)) = (old, new);
    Ok((old_bytes, new_bytes))
}

#[cfg(feature = "gpu")]
fn cpu_pair<'a>(old: &'a Frame, new: &'a Frame) -> Result<CpuPixels<'a>, RenderError> {
    match (old, new) {
        (Frame::Cpu(old_bytes), Frame::Cpu(new_bytes)) => Ok((old_bytes, new_bytes)),
        _ => Err(RenderError::Backend(
            "CPU transition needs CPU frames".into(),
        )),
    }
}

impl FrameTransition for CpuJob {
    fn prepare(&mut self) -> Result<(), RenderError> {
        self.transition.prepare();
        Ok(())
    }

    fn render(
        &mut self,
        out: &mut Frame,
        old: &Frame,
        new: &Frame,
        progress: f64,
    ) -> Result<(), RenderError> {
        let (old_bytes, new_bytes) = cpu_pair(old, new)?;
        if old_bytes.len() != self.pixels || new_bytes.len() != self.pixels {
            return Err(RenderError::Size(format!(
                "expected {} bytes, got {}/{}",
                self.pixels,
                old_bytes.len(),
                new_bytes.len()
            )));
        }
        self.transition
            .update_shared(Arc::clone(old_bytes), Arc::clone(new_bytes));
        let bytes = cpu_target_mut(out)?;
        if bytes.len() != self.pixels {
            return Err(RenderError::Size(format!(
                "expected {} bytes, got {}",
                self.pixels,
                bytes.len()
            )));
        }
        let buffer = Arc::get_mut(bytes).ok_or(RenderError::SharedTarget)?;
        self.transition.render(buffer, progress);
        Ok(())
    }
}

impl FrameRenderer for CpuRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::Cpu
    }

    fn cover_fit(&self, src: &Decoded, dst_w: u32, dst_h: u32) -> Result<Frame, RenderError> {
        crate::decode::checked_frame_bytes(dst_w, dst_h).map_err(RenderError::Size)?;
        Ok(Frame::Cpu(Arc::new(cover_fit(src, dst_w, dst_h))))
    }

    fn blank(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        let len = crate::decode::checked_frame_bytes(width, height).map_err(RenderError::Size)?;
        Ok(Frame::Cpu(Arc::new(vec![0u8; len])))
    }

    fn clone_frame(&self, src: &Frame) -> Result<Frame, RenderError> {
        match src {
            Frame::Cpu(bytes) => Ok(Frame::Cpu(Arc::new(bytes.as_ref().clone()))),
            #[cfg(feature = "gpu")]
            Frame::Gpu(_) => Err(RenderError::Backend("CPU clone needs a CPU frame".into())),
        }
    }

    fn create_target(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        self.blank(width, height)
    }

    fn transition(
        &self,
        old: &Frame,
        new: &Frame,
        width: u32,
        height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Result<Box<dyn FrameTransition>, RenderError> {
        let (old_bytes, new_bytes) = cpu_pair(old, new)?;
        let pixels =
            crate::decode::checked_frame_bytes(width, height).map_err(RenderError::Size)?;
        if old_bytes.len() != pixels || new_bytes.len() != pixels {
            return Err(RenderError::Size(format!(
                "expected {pixels} bytes for {width}x{height}"
            )));
        }
        let transition = Transition::new_shared(
            Arc::clone(old_bytes),
            Arc::clone(new_bytes),
            width,
            height,
            effect,
            direction,
            easing,
        );
        Ok(Box::new(CpuJob { transition, pixels }))
    }

    fn frame_bytes(&self, frame: &Frame) -> Result<Vec<u8>, RenderError> {
        frame.to_bytes()
    }
}

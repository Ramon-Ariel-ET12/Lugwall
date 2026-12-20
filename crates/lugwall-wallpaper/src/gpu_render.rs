//! GPU renderer adapter: maps Lugwall's transition types onto lugwall-gpu.

use lugwall_gpu as vg;

use crate::decode::Decoded;
use crate::render::{Frame, FrameRenderer, FrameTransition, RenderError, RendererKind};
use crate::transition::{Direction, Easing, Effect};

/// GPU implementation of [`FrameRenderer`].
pub struct GpuRenderer {
    gpu: vg::Gpu,
}

impl GpuRenderer {
    pub fn new(gpu: vg::Gpu) -> Self {
        Self { gpu }
    }

    pub fn gpu(&self) -> &vg::Gpu {
        &self.gpu
    }
}

struct GpuJob {
    old: vg::Texture,
    new: vg::Texture,
    transition: vg::Transition,
}

impl FrameTransition for GpuJob {
    fn prepare(&mut self) -> Result<(), RenderError> {
        self.transition.prepare()?;
        Ok(())
    }

    fn render(
        &mut self,
        out: &mut Frame,
        old: &Frame,
        new: &Frame,
        progress: f64,
    ) -> Result<(), RenderError> {
        let Frame::Gpu(target) = out else {
            return Err(RenderError::Backend(
                "GPU transition needs a GPU target".into(),
            ));
        };
        let (Frame::Gpu(old_tex), Frame::Gpu(new_tex)) = (old, new) else {
            return Err(RenderError::Backend(
                "GPU transition needs GPU frames".into(),
            ));
        };
        if !old_tex.same(&self.old) || !new_tex.same(&self.new) {
            let old_changed = !old_tex.same(&self.old);
            let new_changed = !new_tex.same(&self.new);
            self.transition.update_frames(
                old_changed.then_some(old_tex),
                new_changed.then_some(new_tex),
            )?;
            if old_changed {
                self.old = old_tex.clone();
            }
            if new_changed {
                self.new = new_tex.clone();
            }
        }
        self.transition.render_into(target, progress)?;
        Ok(())
    }
}

impl FrameRenderer for GpuRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::Gpu
    }

    fn cover_fit(&self, src: &Decoded, dst_w: u32, dst_h: u32) -> Result<Frame, RenderError> {
        let source = self.gpu.upload(src.width, src.height, &src.rgba)?;
        let scaled = self.gpu.scale_cover(&source, dst_w, dst_h)?;
        Ok(Frame::Gpu(scaled))
    }

    fn blank(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        Ok(Frame::Gpu(self.gpu.blank(width, height)?))
    }

    fn clone_frame(&self, src: &Frame) -> Result<Frame, RenderError> {
        let Frame::Gpu(tex) = src else {
            return Err(RenderError::Backend("GPU clone needs a GPU frame".into()));
        };
        Ok(Frame::Gpu(self.gpu.copy_texture(tex)?))
    }

    fn create_target(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        Ok(Frame::Gpu(self.gpu.create_target(width, height)?))
    }

    fn transition(
        &self,
        old: &Frame,
        new: &Frame,
        _width: u32,
        _height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Result<Box<dyn FrameTransition>, RenderError> {
        let (Frame::Gpu(old_tex), Frame::Gpu(new_tex)) = (old, new) else {
            return Err(RenderError::Backend(
                "GPU transition needs GPU frames".into(),
            ));
        };
        let spec = vg::TransitionSpec {
            effect,
            direction,
            easing,
        };
        let transition = vg::Transition::new(&self.gpu, old_tex, new_tex, spec)?;
        Ok(Box::new(GpuJob {
            old: old_tex.clone(),
            new: new_tex.clone(),
            transition,
        }))
    }

    fn frame_bytes(&self, frame: &Frame) -> Result<Vec<u8>, RenderError> {
        frame.to_bytes()
    }
}

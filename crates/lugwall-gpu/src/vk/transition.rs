use super::*;

/// GPU transition state: owns the target texture, any blur preparation
/// textures and references to the old/new frames.
pub struct Transition {
    gpu: Gpu,
    old: Texture,
    new: Texture,
    spec: TransitionSpec,
    pub(super) prepared: bool,
    pub(super) blurred: Option<Texture>,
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

    /// Replace the source/destination textures without reallocating the
    /// transition object. A changed old frame invalidates blur preparation;
    /// a changed destination frame alone (animated wallpaper playback) keeps
    /// prepared blur data and only swaps the sampled `new` texture.
    pub fn update_frames(
        &mut self,
        old: Option<&Texture>,
        new: Option<&Texture>,
    ) -> Result<(), GpuError> {
        let w = self.old.width();
        let h = self.old.height();
        if let Some(old) = old {
            self.gpu.check_device(old)?;
            if old.width() != w || old.height() != h {
                return Err(GpuError::InvalidInput(
                    "transition old frame size changed".into(),
                ));
            }
            if !self.old.same(old) {
                self.old = old.clone();
                self.prepared = false;
                // Keep the blurred target allocation; prepare() redraws into
                // it instead of churning a full-size texture per frame.
            }
        }
        if let Some(new) = new {
            self.gpu.check_device(new)?;
            if new.width() != w || new.height() != h {
                return Err(GpuError::InvalidInput(
                    "transition new frame size changed".into(),
                ));
            }
            if !self.new.same(new) {
                self.new = new.clone();
            }
        }
        Ok(())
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
            // Bilinear upsample into the full-size blurred frame. Reuse the
            // existing blurred target when one is already allocated at size.
            let reuse = self
                .blurred
                .as_ref()
                .is_some_and(|tex| tex.width() == w && tex.height() == h);
            let blurred = if reuse {
                self.blurred
                    .as_ref()
                    .expect("checked blurred target")
                    .clone()
            } else {
                self.gpu.create_target(w, h)?
            };
            let mut p = [0.0f32; 32];
            p[0..4].copy_from_slice(&[w as f32, h as f32, 0.0, 0.0]);
            p[4..8].copy_from_slice(&[bw as f32, bh as f32, 0.0, 0.0]);
            self.gpu.draw(
                FS_BLUR_UP,
                &blurred,
                &[small_a.clone(), small_a.clone(), small_a.clone()],
                p,
            )?;
            if !reuse {
                self.blurred = Some(blurred);
            }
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

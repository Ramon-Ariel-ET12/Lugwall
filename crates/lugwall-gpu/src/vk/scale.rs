use super::*;

impl Gpu {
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

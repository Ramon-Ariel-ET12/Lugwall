use super::*;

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

impl Gpu {
    pub(crate) unsafe fn create_texture_inner(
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
    pub(crate) unsafe fn create_staging(
        &self,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8, u64), GpuError> {
        if size == 0 || size > MAX_STAGING_BYTES {
            return Err(GpuError::InvalidInput(format!(
                "staging size {size} is out of range"
            )));
        }
        let device = self.inner.device();
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buffer = device
            .create_buffer(&info, None)
            .map_err(|e| self.inner.vk_error("create staging buffer", e))?;
        let requirements = device.get_buffer_memory_requirements(buffer);
        let reserved = requirements.size;
        if reserved == 0 || reserved > MAX_STAGING_BYTES || !self.inner.try_reserve(reserved) {
            device.destroy_buffer(buffer, None);
            return Err(GpuError::Operation(format!(
                "GPU memory budget exceeded for {reserved}-byte staging buffer"
            )));
        }
        let Some(memory_type) = find_memory_type(
            &self.inner.memory_properties,
            requirements.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        ) else {
            device.destroy_buffer(buffer, None);
            self.inner.release(reserved);
            return Err(GpuError::Operation(
                "no host-visible coherent memory for staging".into(),
            ));
        };
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(reserved)
            .memory_type_index(memory_type);
        let memory = match device.allocate_memory(&alloc, None) {
            Ok(memory) => memory,
            Err(e) => {
                device.destroy_buffer(buffer, None);
                self.inner.release(reserved);
                return Err(self.inner.vk_error("allocate staging memory", e));
            }
        };
        if let Err(e) = device.bind_buffer_memory(buffer, memory, 0) {
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
            self.inner.release(reserved);
            return Err(self.inner.vk_error("bind staging memory", e));
        }
        let ptr = match device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) {
            Ok(ptr) => ptr as *mut u8,
            Err(e) => {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
                self.inner.release(reserved);
                return Err(self.inner.vk_error("map staging memory", e));
            }
        };
        Ok((buffer, memory, ptr, reserved))
    }

    pub(crate) fn check_device(&self, texture: &Texture) -> Result<(), GpuError> {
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
            let (buffer, memory, ptr, reserved) =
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
                    self.inner.release(reserved);
                },
            );
            result?;
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
            self.inner.release(reserved);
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

    pub(crate) unsafe fn create_float_target(
        &self,
        width: u32,
        height: u32,
    ) -> Result<Texture, GpuError> {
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
            let (buffer, memory, _ptr, reserved) =
                self.create_staging(bytes, vk::BufferUsageFlags::TRANSFER_DST)?;
            let device = self.inner.device();
            device.unmap_memory(memory);
            let mut state = lock(&self.inner.state);
            if let Err(e) = self.inner.check_lost() {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
                self.inner.release(reserved);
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
                    self.inner.release(reserved);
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
                    self.inner.release(reserved);
                    return Err(self.inner.vk_error("map readback memory", e));
                }
            };
            let mut out = vec![0u8; bytes_usize];
            ptr::copy_nonoverlapping(mapped as *const u8, out.as_mut_ptr(), bytes_usize);
            device.unmap_memory(memory);
            device.destroy_buffer(buffer, None);
            device.free_memory(memory, None);
            self.inner.release(reserved);
            Ok(out)
        }
    }
}

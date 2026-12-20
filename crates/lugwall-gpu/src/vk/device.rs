use super::*;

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
    pub(crate) unsafe fn init(preferred_devices: &[u64]) -> Result<Self, GpuError> {
        let entry = ash::Entry::load().map_err(|e| GpuError::VulkanUnavailable(e.to_string()))?;
        let app_info = vk::ApplicationInfo::default()
            .application_name(c"lugwall")
            .application_version(vk::make_api_version(0, 0, 2, 3))
            .engine_name(c"lugwall-gpu")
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

    pub(crate) fn ensure_render_pass(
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

    pub(crate) fn ensure_pipeline(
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

    pub(crate) fn image_barrier(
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
    pub(crate) fn submit_locked(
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

    pub(crate) fn execute(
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
}

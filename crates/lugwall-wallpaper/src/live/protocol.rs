use super::*;

// Protocol dispatch
// ---------------------------------------------------------------------------

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            if let Some(pos) = state.outputs.iter().position(|o| o.global_name == name) {
                drop_output(state, pos);
            }
            return;
        }
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    state.compositor = Some(registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(6),
                        qh,
                        (),
                    ));
                }
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "wl_output" => {
                    let wl =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, ());
                    let id = state.next_output_id;
                    state.next_output_id += 1;
                    let xdg = state
                        .xdg_mgr
                        .as_ref()
                        .map(|mgr| mgr.get_xdg_output(&wl, qh, ()));
                    state.outputs.push(Output {
                        id,
                        next_generation: 0,
                        global_name: name,
                        wl,
                        xdg,
                        name: None,
                        width: 0,
                        height: 0,
                        surface: None,
                        layer: None,
                        configured: false,
                        callback_seq: 0,
                        callback_pending: false,
                        callback_done: false,
                        callback_pending_since: None,
                        callback_timed_out: false,
                        shm: None,
                        retired_shm: Vec::new(),
                        #[cfg(feature = "gpu")]
                        gpu_slots: None,
                        #[cfg(feature = "gpu")]
                        retired_gpu: Vec::new(),
                        #[cfg(feature = "gpu")]
                        gpu_disabled: false,
                        #[cfg(feature = "gpu")]
                        sync: None,
                        closed: false,
                    });
                }
                "zwlr_layer_shell_v1" => {
                    state.layer_shell = Some(
                        registry.bind::<zwlr_layer_shell_v1::ZwlrLayerShellV1, _, _>(
                            name,
                            version.min(4),
                            qh,
                            (),
                        ),
                    );
                }
                "zxdg_output_manager_v1" => {
                    let mgr = registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                        name,
                        version.min(3),
                        qh,
                        (),
                    );
                    let pending: Vec<(usize, zxdg_output_v1::ZxdgOutputV1)> = state
                        .outputs
                        .iter()
                        .enumerate()
                        .filter(|(_, o)| o.xdg.is_none())
                        .map(|(i, o)| (i, mgr.get_xdg_output(&o.wl, qh, ())))
                        .collect();
                    for (idx, xdg) in pending {
                        state.outputs[idx].xdg = Some(xdg);
                    }
                    state.xdg_mgr = Some(mgr);
                }
                #[cfg(feature = "gpu")]
                "wp_linux_drm_syncobj_manager_v1" => {
                    state.syncobj_mgr = Some(
                        registry.bind::<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                "zwp_linux_dmabuf_v1" => {
                    // v4+ replaces legacy format/modifier events with default
                    // feedback (preferred device + tranche-ordered formats and
                    // modifiers). Binding v4 keeps the widely supported
                    // main_device/tranche semantics even against v5/v6 servers.
                    let bound = version.clamp(1, 4);
                    state.dmabuf_version = bound;
                    let proxy = registry.bind::<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, _, _>(
                        name,
                        bound,
                        qh,
                        (),
                    );
                    if bound >= 4 {
                        let feedback = proxy.get_default_feedback(qh, ());
                        state.dmabuf_feedback = Some(feedback);
                    }
                    state.dmabuf = Some(proxy);
                }
                _ => {}
            }
        }
    }
}

/// Destroy an output's protocol objects and forget it (global removed).
/// Buffers that may still be sampled are moved to the connection graveyard and
/// destroyed only after release (explicit timeline or wl_buffer.release).
pub(super) fn drop_output(state: &mut State, position: usize) {
    let mut out = state.outputs.remove(position);
    let id = out.id;
    if let Some(old) = out.shm.take() {
        state.graveyard_shm.push((id, old));
    }
    for old in out.retired_shm.drain(..) {
        state.graveyard_shm.push((id, old));
    }
    // Destroy the surface-sync object before the wl_surface it extends. The
    // shared sync timelines stay alive through GpuSlots::sync in the graveyard.
    #[cfg(feature = "gpu")]
    {
        let _ = out.sync.take();
        if let Some(old) = out.gpu_slots.take() {
            state.graveyard_gpu.push((id, old));
        }
        for old in out.retired_gpu.drain(..) {
            state.graveyard_gpu.push((id, old));
        }
    }
    if let Some(layer) = out.layer.take() {
        layer.destroy();
    }
    if let Some(surface) = out.surface.take() {
        surface.destroy();
    }
    if let Some(xdg) = out.xdg.take() {
        xdg.destroy();
    }
    // `wl_output.release` is since v3; older proxies are simply dropped.
    if out.wl.version() >= 3 {
        out.wl.release();
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            state.roundtrip_done = true;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, FrameCallbackTag> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        tag: &FrameCallbackTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_callback::Event::Done { .. }) {
            if let Some(out) = state.outputs.iter_mut().find(|o| o.id == tag.output_id) {
                if out.callback_pending && out.callback_seq == tag.seq {
                    out.callback_done = true;
                    out.callback_timed_out = false;
                }
            }
        }
    }
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                // Table entries are 16 bytes: u32 format, u32 padding, u64
                // modifier, native endian. Bound the read so a broken server
                // cannot force a huge allocation.
                const MAX_TABLE: u32 = 4 * 1024 * 1024;
                if size == 0 || size > MAX_TABLE || size % 16 != 0 {
                    state.feedback_table.clear();
                    return;
                }
                let file = std::fs::File::from(fd);
                let mut bytes = vec![0u8; size as usize];
                // The compositor may have populated the memfd with write() and
                // left the shared file offset at the end; always read from 0.
                use std::os::unix::fs::FileExt;
                if file.read_exact_at(&mut bytes, 0).is_err() {
                    state.feedback_table.clear();
                    return;
                }
                state.feedback_table = parse_format_table(&bytes);
            }
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                state.feedback_staging_main = parse_dev_t(&device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheTargetDevice { device } => {
                let tranche = state
                    .feedback_current
                    .get_or_insert_with(DmabufTranche::default);
                tranche.device = parse_dev_t(&device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                let table = &state.feedback_table;
                let tranche = state
                    .feedback_current
                    .get_or_insert_with(DmabufTranche::default);
                for pair in indices.as_chunks::<2>().0 {
                    let index = u16::from_ne_bytes([pair[0], pair[1]]) as usize;
                    if let Some((format, modifier)) = table.get(index) {
                        tranche.formats.push((*format, *modifier));
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => {
                if let Some(tranche) = state.feedback_current.take() {
                    state.feedback_staging_tranches.push(tranche);
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags { .. } => {}
            zwp_linux_dmabuf_feedback_v1::Event::Done => {
                state.feedback_main_device = state.feedback_staging_main.take();
                state.feedback_tranches = std::mem::take(&mut state.feedback_staging_tranches);
                state.feedback_current = None;
                state.feedback_done = true;
            }
            _ => {}
        }
    }
}

pub(super) fn parse_dev_t(bytes: &[u8]) -> Option<u64> {
    if bytes.len() != 8 {
        return None;
    }
    Some(u64::from_ne_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

pub(super) fn parse_format_table(bytes: &[u8]) -> Vec<(u32, u64)> {
    if !bytes.len().is_multiple_of(16) {
        return Vec::new();
    }
    let mut table = Vec::with_capacity(bytes.len() / 16);
    for chunk in bytes.as_chunks::<16>().0 {
        let format = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let modifier = u64::from_ne_bytes([
            chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
        ]);
        table.push((format, modifier));
    }
    table
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "gpu")]
impl Dispatch<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        _: wp_linux_drm_syncobj_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "gpu")]
impl Dispatch<wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
        _: wp_linux_drm_syncobj_timeline_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(feature = "gpu")]
impl Dispatch<wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        _: wp_linux_drm_syncobj_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.dmabuf_formats.entry(format).or_default();
            }
            zwp_linux_dmabuf_v1::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => {
                let modifier = ((modifier_hi as u64) << 32) | modifier_lo as u64;
                let list = state.dmabuf_formats.entry(format).or_default();
                if !list.contains(&modifier) {
                    list.push(modifier);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, SlotTag> for State {
    fn event(
        _state: &mut Self,
        _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, zwp_linux_buffer_params_v1::Event::Failed) {
            #[cfg(feature = "gpu")]
            {
                _state.gpu_import_failed = true;
            }
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_shm::WlShm,
        event: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event {
            state.shm_formats.push(format.into());
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, SlotTag> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        tag: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            if let Some(output) = state.outputs.iter_mut().find(|o| o.id == tag.output_id) {
                if tag.gpu {
                    #[cfg(feature = "gpu")]
                    {
                        // Explicit-sync slots ignore wl_buffer.release; implicit
                        // slots use the release flag per slots generation.
                        if let Some(slots) = output.gpu_slots.as_mut() {
                            if slots.sync.is_none()
                                && slots.generation == tag.generation
                                && tag.slot < slots.slots.len()
                            {
                                slots.slots[tag.slot].released = true;
                            }
                        }
                        for old in &mut output.retired_gpu {
                            if old.sync.is_none()
                                && old.generation == tag.generation
                                && tag.slot < old.slots.len()
                            {
                                old.slots[tag.slot].released = true;
                            }
                        }
                    }
                } else {
                    if let Some(shm) = output.shm.as_mut() {
                        if shm.generation == tag.generation && tag.slot < SLOTS {
                            shm.released[tag.slot] = true;
                        }
                    }
                    for old in &mut output.retired_shm {
                        if old.generation == tag.generation && tag.slot < SLOTS {
                            old.released[tag.slot] = true;
                        }
                    }
                }
            }
            // Detached generations (output removed or surface Closed) still
            // receive release events for their wl_buffers.
            if tag.gpu {
                #[cfg(feature = "gpu")]
                for (id, slots) in &mut state.graveyard_gpu {
                    if *id == tag.output_id
                        && slots.sync.is_none()
                        && slots.generation == tag.generation
                        && tag.slot < slots.slots.len()
                    {
                        slots.slots[tag.slot].released = true;
                    }
                }
            } else {
                for (id, shm) in &mut state.graveyard_shm {
                    if *id == tag.output_id && shm.generation == tag.generation && tag.slot < SLOTS
                    {
                        shm.released[tag.slot] = true;
                    }
                }
            }
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(out) = state.outputs.iter_mut().find(|o| o.wl == *proxy) else {
            return;
        };
        match event {
            wl_output::Event::Mode { width, height, .. } => {
                if width > 0 && height > 0 {
                    out.width = width as u32;
                    out.height = height as u32;
                }
            }
            wl_output::Event::Name { name } => {
                out.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_manager_v1::ZxdgOutputManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zxdg_output_manager_v1::ZxdgOutputManagerV1,
        _: zxdg_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_output_v1::Event::Name { name } = event {
            if let Some(out) = state
                .outputs
                .iter_mut()
                .find(|o| o.xdg.as_ref().map(|x| x == proxy).unwrap_or(false))
            {
                out.name = Some(name);
            }
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                if let Some(out) = state
                    .outputs
                    .iter_mut()
                    .find(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                {
                    out.layer.as_ref().unwrap().ack_configure(serial);
                    out.configured = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                let Some(idx) = state
                    .outputs
                    .iter()
                    .position(|o| o.layer.as_ref().map(|l| l == proxy).unwrap_or(false))
                else {
                    return;
                };
                // The compositor closed the surface (output unplugged, mode
                // change, protocol error). Move every in-flight buffer
                // generation to the graveyard so backing storage is not freed
                // while the compositor may still sample it; reaping happens on
                // `pump` after release/timeline completion.
                let output_id = state.outputs[idx].id;
                state.outputs[idx].closed = true;
                state.outputs[idx].configured = false;
                state.outputs[idx].callback_pending = false;
                state.outputs[idx].callback_done = false;
                state.outputs[idx].callback_pending_since = None;
                state.outputs[idx].callback_timed_out = false;
                #[cfg(feature = "gpu")]
                {
                    state.outputs[idx].sync = None;
                    state.outputs[idx].gpu_disabled = false;
                    if let Some(old) = state.outputs[idx].gpu_slots.take() {
                        state.graveyard_gpu.push((output_id, old));
                    }
                    while let Some(old) = state.outputs[idx].retired_gpu.pop() {
                        state.graveyard_gpu.push((output_id, old));
                    }
                }
                if let Some(old) = state.outputs[idx].shm.take() {
                    state.graveyard_shm.push((output_id, old));
                }
                while let Some(old) = state.outputs[idx].retired_shm.pop() {
                    state.graveyard_shm.push((output_id, old));
                }
                let layer = state.outputs[idx].layer.take();
                let surface = state.outputs[idx].surface.take();
                if let Some(layer) = layer {
                    layer.destroy();
                }
                if let Some(surface) = surface {
                    surface.destroy();
                }
            }
            _ => {}
        }
    }
}

# `lugwall-gpu`

Optional Vulkan rendering backend built on `ash` (dynamically loaded at
runtime). It implements exactly the GPU operations Lugwall needs: image upload,
cover-fit scaling, transition and blur shaders, texture copies/readback, and
DMA-BUF export with DRM format modifiers.

It has **no Wayland dependency**; presentation, buffer import and synchronization
with the compositor live in `lugwall-wallpaper/src/live/`.

## Build and shaders

- `build.rs` compiles `shaders/effects.wgsl` from WGSL to SPIR-V using `naga`
  and writes it to `OUT_DIR/effects.spv`.
- The SPIR-V binary is embedded in the crate and validated in CI with
  `spirv-val --target-env vulkan1.1` (generated with Vulkan 1.1-compatible
  capabilities).
- `Cargo.toml` depends on `ash` (feature `loaded`, `std`), `libc`,
  `lugwall-core` and `thiserror`. `Effect`/`Easing`/`Direction`/`TransitionSpec`
  are re-exported from `lugwall-core::render`; the GPU backend does not define a
  parallel effect vocabulary. `ash` loads `libvulkan.so.1` at runtime; a missing
  loader or no suitable hardware device is reported as an error and higher
  layers fall back to CPU.

## Public API

Re-exported from `lib.rs`:

- `Gpu`: headless Vulkan device/context created with `Gpu::new()` or
  `Gpu::new_with_preferred_devices(&[drm_device_ids])` (matching
  `VK_EXT_physical_device_drm`; compositor-preferred devices win). Exposes
  `info() -> &GpuInfo`, `is_lost()`, `upload`, `blank`, `create_target`,
  `dmabuf_target`, `dmabuf_target_with_modifier`, `dmabuf_modifiers`, `blit`,
  `copy_texture`, `copy_into`, `scale_cover`.
- `GpuInfo`: selected device metadata and exported DMA-BUF modifiers, included in
  diagnostics (`api`, `device`, type, vendor/device ids, driver version, DRM
  devices).
- `Texture`: safe RAII GPU texture owning its device reference; `width`,
  `height`, `readback()`, `same()`.
- `DmaBufTexture`: exported texture with `fd`, `stride`, `offset`, `modifier`,
  `drm_format`, `width`, `height`; `texture()`/`into_texture()`.
- `Transition` + shared `TransitionSpec { effect, direction, easing }`:
  uploads input frames and renders transition/blur frames into a target texture
  via `Transition::new`, `update_frames` (replace one changed live frame without
  discarding blur preparation when only the destination changed), `prepare()`
  (one-time blur setup), `render_into(target, progress)`. `GpuRenderer` updates
  the backend transition in place when active media frames change, keeping
  animation progress independent.
- `Effect` (`Slide`, `Fade`, `Cut`, `Zoom`, `Blur`, `Wipe`, `Circle`, `Split`),
  `Direction` (`Forward`, `Backward`, `Flat`), `Easing` (`Linear`, `EaseIn`,
  `EaseOut`, `EaseInOut`) with `Easing::apply(t)`.
- Constants `DRM_FORMAT_ARGB8888` (`0x34325241`, memory order B,G,R,A) and
  `DRM_FORMAT_MOD_LINEAR` (`0`).
- `GpuError` (`error.rs`): device/loader unavailable, lost device, invalid
  input, allocation/export failures, etc.

## Implementation structure

All Vulkan code and `unsafe` blocks live under `src/vk/`: `mod.rs` (types,
constants, `GpuInfo`), `inner.rs` (device state and memory reservation),
`device.rs` (instance/device selection, render passes/pipelines, command
submission), `resources.rs` (texture creation/upload/readback/DMA-BUF),
`vk/scale.rs` (fullscreen draw, copy and cover-fit scaling), and `vk/transition.rs`
(effect transitions and blur). High-level steps:

1. Dynamically load Vulkan via `ash::Entry::load`; enumerate physical devices
   with required extensions/features; skip software rasterizers
   (`llvmpipe`/`lavapipe`) and devices without hardware features.
2. Create one headless logical device with one queue and one command pool.
   Enable `VK_KHR_image_format_list` before
   `VK_EXT_image_drm_format_modifier` where needed.
3. Create the compute pipeline from the embedded shader; create samplers and
   descriptor sets for upload/scale/transition/blur.
4. Export images for DMA-BUF using `VkExportMemoryAllocateInfo` +
   `VkImageDrmFormatModifierExplicitCreateInfoEXT`/dedicated allocations with a
   negotiated DRM format modifier.
5. Every operation allocates command buffers, submits to the queue, waits for a
   fence, and only then returns/readbacks; device access is serialized by one
   mutex.

## Safety invariants

All Vulkan `unsafe` is confined to `src/vk/`. The public API is safe RAII and
enforces:

- One device mutex serializes every device/queue operation; every submission
  waits on its fence before the lock is released, so CPU readback or DMA-BUF
  presentation cannot race GPU writes.
- Textures carry a device reference and validate device identity; aliasing and
  invalid dimensions are rejected; `same()` compares identity without exposing
  raw handles.
- Drop order is controlled so textures do not outlive device destruction; after a
  lost device (`VkError::DeviceLost` latched under the lock), child objects are
  left to the driver where destroying against a hung device would be invalid.
- Memory/allocations are bounded by the device budget; texture and staging
  reservations release the actual driver-allocation size (including alignment),
  and lost-device drops release budget accounting. Framebuffers/command objects
  are cleaned up on error paths; explicit synchronization resources are rolled
  back on errors.
- Exported DMA-BUF FDs are checked and marked `FD_CLOEXEC` before crossing into
  the Wayland backend.

## Used by `lugwall-wallpaper`

- `gpu_render::GpuRenderer` wraps `Gpu` and implements `FrameRenderer`:
  - uploads decoded BGRA frames once; `scale_cover` matches the `lugwall-cpu`
    `cover_fit_bgra` crop/filter choices (Lanczos3/Triangle as implemented in
    the shader);
  - transition jobs accept the current immutable old/new frames on every render,
    updating `Transition` in place and rendering on GPU; animated media frames
    render into a work target and copy into the DMA-BUF presentation buffer;
  - `Frame::Gpu(Texture)` lets the live backend attach a DMA-BUF without CPU
    readback; `readback()` is the fallback for `wl_shm (gpu readback)`. Texture
    handles are reference-counted (`Arc<TextureInner>`); active transitions and
    presentation buffers own their textures while alive and dropping the last
    handle frees the GPU resource and its budget reservation.
- `backend::select_graphics` uses the GPU only for an explicit
  `graphics.backend = "gpu"`; `auto` selects the CPU renderer because loading the
  Vulkan driver (RADV/LLVM) costs roughly 30 MiB of shared pages before an image
  is decoded. Explicit GPU selection calls `Gpu::new_with_preferred_devices` with
  DRM devices read from compositor DMA-BUF feedback and filters modifier lists by
  `GpuInfo::drm_devices`.

## Tests

- `tests/smoke.rs`: device loading/selection and wrapper lifecycle in headless
  environments; skips when no hardware GPU is present.
- GPU correctness tests live in `crates/lugwall-wallpaper/tests/` (CPU/GPU
  scaling, effects, easing, endpoints, masks, fallback) and are hardware-gated.
- `src/vk/tests.rs` also covers allocation budget release and in-place transition
  frame updates without re-preparing blur.
- Benchmarks: `crates/lugwall-wallpaper/examples/graphics_bench.rs` (requires
  `--features gpu`).

# Memory-bounded rendering, media and lifecycle

## Symptoms

- Long-lived daemon RSS grew into the hundreds of megabytes after ordinary
  workspace switching, 4K previews and video/GIF playback. On the reference
  Hyprland/RADV suite the baseline was 570 MiB steady / 572 MiB peak for explicit
  GPU and 517 MiB steady / 646 MiB peak for CPU.
- Fresh static daemons still paid for FFmpeg shared libraries linked at startup
  and for full-frame caches/poster decoding even when no animated media was
  playing; explicit GPU/RADV added roughly 30 MiB of driver/LLVM pages before
  any wallpaper was decoded.
- Workspace bursts could keep decoded source images and per-transition targets
  alive far beyond the visible frame, and playback queues held several 1080p
  BGRA buffers per stream.

## Root causes

1. **Persistent full-frame retention.** Entry/byte-bounded `frame_cache` and
   `preloaded` caches were still full-resolution frames; completed snapshots
   retained pixels; each active transition held source/destination plus private
   target buffers. Count-only caps multiplied memory by 4K frames.
2. **Unconditional media decode and eager libraries.** Still images invoked the
   native FFmpeg probe; FFmpeg shared libraries and their large transitive
   dependency graph were mapped at process start (or loaded for every probe);
   `image` decoding of a still and poster decoding for animated media allocated
   full RGB/RGBA buffers even while playback was running.
3. **Playback queueing.** A bounded queue per decoder plus engine pending frames
   and live/transition snapshots could hold many full BGRA frames concurrently;
   frames were decoded ahead of their media timestamps.
4. **Allocator retention.** Freed full-frame `Vec`s raised glibc's dynamic mmap
   threshold and stayed in the heap/thread arenas; the process RSS plateaued
   above the live application working set.
5. **Default graphics policy.** `auto` initialized Vulkan/RADV on GPU systems,
   mapping `libLLVM.so`/`libvulkan_radeon.so` (~30 MiB RSS) even for a static
   wallpaper, which is incompatible with a <10 MiB static budget.
6. **Transition/lifecycle gaps.** GPU budget failures could leave stale
   `Frame::Gpu` snapshots pinning a failed device; staging accounting used the
   requested size instead of the driver allocation; retired/graveyard Wayland
   pools had no aggregate cap; a failed SHM write left a slot busy; withheld
   frame callbacks could accumulate.

## Fixes

- **Streaming resampler.** `lugwall-cpu/src/scale.rs` performs separable
  Lanczos3/Triangle cover-fit with one output allocation, one scratch row and
  flat tap tables instead of the image crate's full-size float intermediate.
- **No full-frame caches.** Removed `frame_cache`/`preloaded` and their
  diagnostics; completed snapshots retain metadata only; instant cuts to
  animated media complete without allocating an initial frame; transitions
  decode a source poster lazily when leaving an animated layer and reuse one
  full-resolution target per active transition after presentation. Budgets are
  now `MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 96 MiB` and
  `MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 24 MiB`; pending work remains
  sequence-ordered and every started transition completes.
- **Lazy FFmpeg + native MP4 demux.** The C shim opens only
  `libavcodec`/`libavutil`/`libswscale` with `dlopen` on first media use and
  `dlclose`s them when the last decoder closes. `media/mp4_demux.c` parses ISO
  BMFF sample tables (`stts`/`ctts`/`stss`/`stsc`/`stsz`/`stco`/`st64`, `avcC`,
  `hvcC`, `esds`) so MP4/MOV/M4V never load `libavformat`; other containers use
  lazily loaded `libavformat` as fallback. `build.rs` requests FFmpeg headers
  through `pkg-config` only; no FFmpeg library is linked into the executable.
  Stills decode through the `image` crate without touching FFmpeg;
  `media::first_frame` decodes one frame for animated media and reuses a cached
  poster before decoding.
- **Bounded playback pipeline.** `NativePlayer` paces each decoder to its media
  timeline, sends through a rendezvous `sync_channel(0)` and waits for a
  `frame_consumed` acknowledgment; at most one decoded BGRA frame is live outside
  the decoder. The engine keeps one pending frame slot and clears the retained
  live frame after each presented frame. Native decoders are suspended while a
  transition covers their layer and as soon as a different wallpaper request is
  accepted, releasing FFmpeg frame pools before the next image is prepared;
  runtime entries remain registered until release and resume only if the layer
  becomes top again. Palette extraction samples a ≤160 px PNG thumbnail written
  next to the full poster so it never decodes a full poster while playback runs.
- **Allocator and binary hygiene.** The daemon sets `M_ARENA_MAX = 1` and pins
  `M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` to 256 KiB so released full frames are
  unmapped rather than retained; no `malloc_trim` leak mask is used. Release
  builds use fat LTO, `opt-level = "s"` and `panic = "abort"`.
- **Graphics/backend policy.** `auto` selects the memory-bounded CPU renderer and
  `wl_shm`; explicit `graphics.backend = "gpu"` remains the hardware
  Vulkan/DMA-BUF path. GPU fallback clears every reachable GPU frame and drops
  presentation state; texture drops release budget accounting after device loss;
  staging reservations account for the driver allocation size; transition
  updates reuse blur state when only the destination changed.
- **Wayland pools/pacing.** `MAX_RETIRED_POOL_BYTES = 256 MiB` caps
  unreleased generations; failed SHM writes restore slot availability; SHM
  error paths destroy partial pools/buffers; at most one frame callback is
  outstanding per output with fallback pacing.

## Measured result

Isolated daemons on Hyprland 0.57.2 / HDMI-A-1 1920×1080 / RADV RENOIR, same
scenario harness (fresh startup, 10 sequential still previews, five rapid
workspace bursts, all effects, 4K/1440p previews, three MP4 and two GIF playback
cycles, 15 s switching loop):

| Scenario | Baseline | Final |
|---|---|---|
| Static fresh daemon (`auto`/CPU) | 68.6 MiB steady / 68.6 MiB peak (CPU-linked build) | **6.7–7.1 MiB steady** / ≈22 MiB initial-decode peak (target < 10 MiB) |
| Continuous 1080p MP4, `auto`/CPU | 146–467 MiB RSS / 504–646 MiB peak | **62.7–63.5 MiB steady and peak** over a 15 s looping run (target < 70 MiB), 422/422 frames decoded/presented, 0 errors |
| Media switch-away/stop, `auto`/CPU | 400+ MiB retained | Playback 63.2 MiB; peak **63.4 MiB** during media scenario; stops to ≈15–27 MiB depending on palette work and unloads FFmpeg decoder libraries |
| Full suite, explicit GPU | 570 MiB steady / 572 MiB peak | ≈51 MiB idle, **121 MiB peak** during rapid transitions/media, 0 failed transitions |
| Full suite, CPU (`auto`/`backend=cpu`) | 517 MiB steady / 646 MiB peak | ≈6.8 MiB idle, **130 MiB peak** during rapid transition stress, 0 failed transitions |

The strict animated and media checks peak below 70 MiB on the default CPU path;
explicit GPU mode remains opt-in and exceeds 70 MiB because the RADV/LLVM shared
libraries alone are ~30 MiB. System VRAM usage excludes other desktop clients
and was not reduced; Lugwall's GPU texture budget accounting and Wayland pool
cleanup target its own resources.

## Regression coverage

- `crates/lugwall-wallpaper/src/tests/memory.rs`: no full-frame cache retention
  across repeated presents, active-frame byte admission with ordered pending
  requests, deferred pending preparation budget.
- `crates/lugwall-wallpaper/src/tests/lifecycle.rs`: frame/source release after
  transitions, replaced-file redecoding, frame-ready gating and lifecycle
  invariants.
- `crates/lugwall-wallpaper/src/media/mod.rs` tests: native MP4 sample-table
  decoding/rewind timelines, GIF/MP4 probes, single-frame `first_frame`, poster
  and palette-thumbnail generation.
- `crates/lugwall-wallpaper/src/tests/media.rs`: live GIF/video transitions,
  decoder suspension/resumption ownership, rapid media switches.
- `crates/lugwall-cpu/src/scale.rs`: streaming resampler parity against the
  reference image resampler.
- `crates/lugwall-gpu/src/vk/tests.rs`: in-place transition frame updates and
  allocation-budget release.
- `docs/testing.md` documents the isolated-daemon memory/load verification.

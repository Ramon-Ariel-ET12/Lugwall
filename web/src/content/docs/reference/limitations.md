---
title: Limitations
description: "Current boundaries: compositor support, optional tools, one palette at a time and verification scope."
---

What Lugwall does not claim, and where the verification stopped. Nothing here is
a plan; it is the current boundary.

## Compositor and playback

- **Live pixels need Hyprland (or a wlroots compositor with
  `zwlr_layer_shell_v1`).** The `live` feature is enabled by the packaged build.
  Without it (or without a compositor) the daemon runs degraded: assignments,
  palettes, the JSON export and templates all work, but nothing reaches the
  screen. `lugwall status` reports `degraded` and the wallpaper backend.
- **Workspace-following is Hyprland-specific.** The watcher reads
  `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` and parses
  `focusedmon`/`workspace`/`moveworkspace`/`monitor*`/`createworkspace` events.
  On another compositor, assign per monitor/workspace explicitly (`lugwall set`)
  and they stay applied; only automatic switching on workspace changes is lost.
- **Animated wallpapers are decoded natively, video only.** GIF and video
  wallpapers are decoded by Lugwall through FFmpeg's libraries inside the daemon;
  no `mpvpaper` or other external player process is started, and the system
  `ffmpeg` package supplies the shared libraries (loaded on first media use and
  unloaded when the last decoder stops). MP4/MOV/M4V files are demuxed by
  Lugwall's native sample-table parser; other containers load `libavformat` as a
  fallback. Audio is not played; the video track loops. A decoder failure keeps
  the last valid frame and increments
  `runtime.outputs.<monitor>.playback_errors` without stopping transition clocks.
- **Direct video palette sampling still uses `ffmpeg`.** Daemon palette/theme
  chains sample the natively decoded poster, but `lugwall palette generate` on a
  video file directly runs the optional `ffmpeg` executable (15 s timeout) to
  extract its first frame; GIFs and images are decoded by the `image` crate.

## Hardware acceleration

- **GPU rendering is explicit and needs a Vulkan loader and hardware driver.**
  The packaged build compiles the `gpu` feature in alongside `live`, but `auto`
  and `cpu` use the lightweight CPU renderer (`wl_shm`). Loading a Vulkan driver
  (RADV/LLVM) costs roughly 30 MiB of shared pages before any image is decoded,
  which exceeds the static memory budget. Software rasterizers
  (`llvmpipe`/`lavapipe`) are rejected; a missing driver, device or Vulkan loader
  makes explicit `graphics.backend = "gpu"` fail startup with a clear error.
  Explicit GPU mode also exceeds the <70 MiB animated budget because of the
  driver's shared libraries; `auto` is the memory-bounded default.
- **DMA-BUF presentation depends on compositor support.** The GPU path negotiates
  `zwp_linux_dmabuf_v1` v4+ default DMA-BUF feedback (preferred DRM device and
  tranche-ordered format/modifier pairs) or legacy v1–v3 events; a compositor
  without the protocol or without a common modifier receives a `wl_shm` readback
  under explicit `gpu` (slower); `auto` stays on the CPU backend. Explicit
  synchronization requires `linux-drm-syncobj-v1`, DRM syncobj timeline support
  and a Vulkan GPU with `VK_EXT_physical_device_drm`; otherwise (or if explicit
  setup fails) implicit DMA-BUF synchronization with `wl_buffer.release` is used.
- **Decoding and palette extraction are CPU-only.** The GPU backend accelerates
  cover-fit scaling, transition rendering, blur preparation and DMA-BUF
  presentation; PNG/JPEG/GIF decoding and palette extraction are shared CPU code,
  so palettes are identical on both backends. The palette samples a 160 px
  thumbnail where a GPU transfer would cost more than `pick_source()`.
- **`graphics.backend` is chosen at daemon startup.** `daemon.reload` updates
  wallpaper, palette and template settings but keeps the running renderer; restart
  the daemon after changing the backend. A runtime GPU render failure switches to
  the CPU renderer until restart; a DMA-BUF presentation failure disables DMA-BUF
  for that output (it stays on `wl_shm` readback).
- **Verified vs. theoretical hardware.** Live GPU presentation, all transition
  effects and explicit synchronization were verified on Hyprland 0.57.2 with an
  AMD Radeon Vega iGPU (RADV RENOIR, Mesa 26.3.2, Vulkan 1.4.363,
  `linux-dmabuf` v4 feedback and `linux-drm-syncobj` advertised), and the GPU
  tests were run under `VK_LAYER_KHRONOS_validation` with synchronization
  validation enabled. Other Mesa/vendor Vulkan drivers, hybrid/multi-GPU device
  matching and wlroots compositors are supported by the same negotiated code
  paths but were not manually exercised here; the GPU correctness tests run
  against the local hardware and skip when no hardware GPU is available (CI is
  headless).

## Color and themes

- **The palette is Lugwall's own Material-style construction**, not a
  byte-for-byte reproduction of Material You or of any other tool. Roles,
  ranges and the base16 mapping are documented in
  [Palette mapping](../../guides/palette/).
- **Lugwall writes files; it does not reload applications.** A `post_hook` is
  how a bar, terminal or compositor is told to re-read its colors. Which file a
  program reads, and whether it needs a reload signal, is up to the entry you
  write.
- **Icon and cursor themes are not generated.** A cursor or icon theme is
  artwork, not a palette; the shipped `cursor.theme`/`index.theme` examples only
  record the palette colors as metadata.
- **The light/dark system preference is not written.** Lugwall used to call
  `gsettings`; that integration is gone with the other desktop-specific code.
  Write the preference yourself with a template, or let the session's own
  tooling do it (the `theme set` override only governs which assignment Lugwall
  publishes).

## Concurrency and multiple writers

- **One palette is published at a time inside the daemon.** The worker, the
  startup pass, the coalescing theme queue and `theme set` serialise on a
  publish lock, so `palette.json`, the rendered files and the daemon's in-memory
  palette cannot describe different wallpapers.
- **The global palette follows the focused monitor.** Multiple monitors can show
  different wallpapers, but `palette.json` and templates describe the focused
  monitor's active wallpaper. Commits from unfocused outputs are ignored for
  palette publication; moving focus enqueues that output's current target.
  Theme notices are coalesced latest-wins and an obsolete palette generation is
  skipped before publishing.
- **The CLI can write while the daemon runs.** `lugwall palette generate` now
  publishes `palette.json` and templates as one transaction, and `lugwall
  template render` writes the template outputs from the caller's process; the
  daemon's lock cannot cover a second process. The two can still overwrite each
  other with the last writer's palette (and may run a hook twice). Use one or the
  other when a chain is in flight.
- **A slow hook delays the next chain.** Publishing is serialised, so a
  `post_hook` that runs to its 10 s timeout also delays a concurrent
  `wallpaper.set`/`theme.set`; the CLI's 60 s reply timeout is the point where it
  reports a transport error even though the daemon is still working.
- **Shutdown stops the paint thread first.** A `daemon.quit`/SIGTERM sets a stop
  flag, cancels active hooks and helpers, waits up to 6 s for a running paint
  (covering the 5 s Vulkan fence timeout), then stops native playback decoders
  and reaps their workers; a blocked paint is skipped. The
  socket is bound before the first paint, and `lugwall daemon run` reports
  readiness only after the startup palette and paint complete (bounded at 10 s);
  a slower chain continues in the background.

## Verified

- The full test suite (`cargo test --workspace --all-features`) is hermetic: temp
  HOME/XDG roots, a stub `PATH`, a fake compositor socket. It covers extraction,
  palettes, the JSON round-trip, template rendering and errors, hooks and
  timeouts, the lookup precedence (`explicit` → `user` → `system`), seeding,
  restore, the daemon chain, restarts, the variant override, workspace
  attribution and the CLI's local commands.
- Every shipped template is rendered in CI against a real palette
  (`crates/lugwall-colors/tests/shipped_templates.rs`), so a typo in the default
  set cannot ship.
- CPU/GPU equivalence is covered by hardware-gated tests: `gpu_correctness`
  checks scaling (upscale Lanczos3, downscale Triangle, crop, odd sizes, plus a
  1080p case), every transition effect and direction, easing curves, alpha
  handling, exact endpoints and exact circle masks across sizes/progress;
  `lugwall-gpu`'s `src/vk/tests.rs` cover DMA-BUF modifier round-trips, invalid inputs,
  cross-device/aliased textures, concurrent readback, device-loss errors and
  resource lifecycle; `live/` module tests cover implicit/explicit slot
  bookkeeping; `engine_graphics` covers GPU headless paints, multi-monitor CPU
  paints and CPU fallback after simulated GPU failures (cover-fit and
  transition). Tolerances are at most one 8-bit level difference on
  resampling/float effects (MAE < 0.5 scaling, < 0.05 transitions). Hardware is
  skipped when absent, so headless CI does not claim GPU validation.
- Live behaviour of the layer-shell backend (actual pixels) cannot be covered by
  the hermetic test suite: it needs a running compositor. It was verified manually
  on Hyprland 0.57.2 / AMD RADV: CPU `wl_shm` painting, transitions,
  per-workspace switching, native video playback during transitions, and the GPU
  DMA-BUF
  path with explicit synchronization (`examples/live_gpu_smoke.rs`, which asserts
  the selected presentation mode, and the daemon status `graphics` block).

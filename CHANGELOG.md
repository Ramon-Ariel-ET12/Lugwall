# Changelog

All notable changes to Lugwall are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Version 0.2.3 is in the tree but not tagged yet.

### Added

- Python production audit under `scripts/audit/` (`main.py`, `config.py`,
  `daemon.py`, `scenarios.py`, `metrics.py`, `gpu.py`, `workspace.py`,
  `report.py`, `README.md`, unit tests) that runs `./target/release/lugwall`
  against the real configuration and wallpapers with static, dynamic, mixed and
  idle scenarios, continuous `/proc` CPU/RSS/PSS/USS sampling, optional
  vendor-neutral GPU telemetry, strict `< 10 MiB` static / `< 70 MiB` dynamic
  RSS checks and a single delimited result section in `README.md`.
- `scripts/setup.sh bin|git`: validates the existing configuration, builds the
  selected AUR package without installing it, extracts the exact candidate
  release binary to `./target/release/lugwall`, runs the production audit before
  installation, then installs the package and starts/verifies the installed
  daemon through the detected systemd user unit or `lugwall daemon run`.
- `scripts/memory_regression.py` live strict memory regression probe with
  continuous `/proc` sampling, daemon identity/uniqueness checks, real 1080p
  playback and screenshot verification, resource-cleanup checks and machine-
  readable PASS/FAIL gates for `STATIC_RSS_MIB < 10` and
  `ANIMATED_RSS_MIB < 70`; `scripts/setup_lugwall_git.sh` builds and installs a
  `lugwall-git` package from the exact local working tree (including
  uncommitted fixes), handles old daemons, starts it through
  `lugwall daemon run` and preserves user configuration and wallpapers.
- `wallpaper.transition` IPC accepts `duration_ms` (50..=2000) alongside
  `name`/`easing`, updates the live engine for future transitions only,
  persists all three values atomically to `config.toml` (preserving comments,
  formatting and unrelated keys), and returns the effective values plus
  supported lists/defaults. `status.animation` exposes the same effective
  configuration and `lugwall wallpaper transition` accepts
  `--duration-ms`/`--duration`. Invalid values or types are rejected with
  `-32602` without changing runtime or config state.
- Native GIF/video wallpaper decoding through FFmpeg's libraries
  (`libavformat`/`libavcodec`/`libavutil`/`libswscale`) behind the small C shim
  in `crates/lugwall-wallpaper/src/media`: real decoder probing and first frame,
  a native ISO BMFF sample-table demuxer for MP4/MOV/M4V (no `libavformat`),
  lazily `dlopen`ed FFmpeg libraries unloaded when the last decoder closes,
  natively encoded JPEG posters plus ≤160 px palette thumbnails, paced
  per-`(monitor, path)` decoder threads with a rendezvous channel and
  frame-consumed acknowledgement, timestamped BGRA frames and looping. Active
  transitions receive live media frames without restarting their clocks; native
  decoders keep decoding while an active transition source/destination or the
  completed top layer references the path, and stop as soon as the last
  reference releases. Worker threads are joined by a bounded reaper thread and
  duplicate sessions for the same `(monitor, path)` are prevented.
  `status.player` is `"native"`; `mpvpaper` and external player processes are
  removed. New `status.runtime` fields report `playback_paths`,
  `playback_sessions` (per-path decoder running, pending frames/bytes, last PTS,
  origin/next-due and error), `live_frame_paths`/`live_frame_bytes`,
  `playback_frames_decoded`, `playback_frames_presented`,
  `playback_frames_dropped`, `playback_errors` and matching counters. Per-transition
  diagnostics expose preparation, admission, first-submit and first-visible
  timing fields.
- `lugwall-cpu` crate: cover-fit scaling and the complete CPU transition pixel
  engine (all effects, blur preparation, live frame swap, exact circle mask)
  moved out of `lugwall-wallpaper`. Shared `Effect`/`Easing`/`Direction`/
  `TransitionSpec` types live once in `lugwall-core::render` for both CPU and
  GPU backends.
- Real GIF/MP4 fixture tests for native probing, first-frame/poster generation,
  transitions with live media, rapid switching with animated media,
  multi-monitor concurrent playback and decoder reference lifetime; the existing
  A–H deterministic concurrency suite remains green.
- Concurrent wallpaper transition engine: ordered workspace request
  resolution, independent elapsed-time clocks and immutable source/destination
  snapshots, with a global concurrency guard of 10 active transitions by default
  (the oldest active transition is discarded immediately at the limit, never
  queued behind a FIFO scheduler). Lifecycles are explicit
  `Created → Running → Completed|Discarded|Failed → Released` (`Failed` only for
  shutdown, output removal, renderer failure or a 5 s stall; `Discarded` for
  concurrency-guard eviction). A deterministic newest-opaque-layer compositor
  presents one coherent frame per output and prevents older transitions from
  overwriting newer destinations.
- Additive `status.runtime` diagnostics: per-output sequence counters,
  active/pending counts, presented workspace/wallpaper/sequence, frame-callback
  readiness, playback paths/frame counters, active render-target count and byte
  diagnostics, lifecycle counters and per-transition
  progress/identity/frame-interval data.
- Bounded asynchronous media preparation (`PrepService`, four workers, queue cap
  128, bounded result channel) with identity-tagged results and byte-budgeted
  pending preparation (48 MiB) off the paint thread. Full-resolution frames are
  not cached between requests: completed snapshots retain metadata only, active
  transition buffers are bounded by the 10-transition global guard, and each
  transition reuses one full-resolution render target after presentation.
  Consecutive switches to the same source or destination share immutable
  cover-fitted frames instead of re-copying them.
- Per-output Wayland frame-callback pacing with a 50 ms fallback and non-blocking
  SHM/DMA-BUF slot acquisition with explicit 2 ms retry scheduling; native media
  lifecycle is independent from transitions, with decoder sessions kept while an
  active transition references the media path and workers reaped off the paint
  thread.
- Mandatory deterministic concurrency tests: 4→3→4, rapid traversal,
  independent clocks, reverse preparation completion, repeated alternation,
  overlapping static/dynamic/dynamic-to-dynamic transitions, multi-monitor
  isolation, global cap eviction of the oldest active transition, survivor
  progress preservation, stress with backpressure and an end-to-end
  rapid-workspace daemon test. The production audit rapid mixed burst also
  submits more than 10 requests and reports max active, completed, discarded,
  released and failed transition counts.

- `wallpaper.set_batch` IPC method for a single monitor's workspace slot set:
  validates the monitor, unique workspaces and every path up front, persists all
  assignments with one atomic write, paints only the active workspace (once) and
  runs the palette/theme chain at most once when `wallpaper_only` is false. It
  reports per-assignment `applied`/`skipped` entries and the `rendered` slots,
  and is backward compatible with existing clients.
- Compositor DMA-BUF feedback (`zwp_linux_dmabuf_v1` v4+): Lugwall reads the
  compositor's preferred DRM devices, format/modifier table and preference
  tranches, matches the Vulkan physical device through
  `VK_EXT_physical_device_drm`, honors tranche order when choosing a modifier,
  and keeps legacy v1–v3 format/modifier negotiation as fallback.
- Transactional theme publishing: all template outputs and `palette.json` are
  rendered, staged in their destination directories and published as one
  batch; render, hook or publication failures roll back already-replaced files.
  A failing hook is now a failed theme stage rather than a warning.
- Sequenced event publication in the IPC hub: operations reserve a sequence and
  emit their batch through a serialized dispatcher, so subscribers observe
  monotonic, batch-ordered `seq` values even when concurrent requests finish out
  of order (events in one operation share its sequence).
- Five new wallpaper transitions: `zoom`, `blur`, `wipe`, `circle` and
  `split`, alongside `slide`, `fade` and `none`.
- An independent easing curve for transitions: `[wallpaper] easing`
  (`linear`, `ease-in`, `ease-out`, `ease-in-out` default), overridable with
  `LUGWALL_EASING` or at runtime with `lugwall wallpaper transition --easing`
  and the `easing` field of the `wallpaper.transition` IPC method. The default
  is the symmetric cubic ease-in-out; `ease-out` keeps the previous cubic curve.
- A `hypr_lua.lua` example for Hyprland 0.5x configurations that use the Lua
  config.
- A release-mode `transition_bench` example that measures transition
  preparation and steady-state rendering for every animated effect at
  1080p, 1440p and 4K using synthetic frames. Run it with
  `cargo run --release -p lugwall-wallpaper --example transition_bench`.
- Hardware-accelerated wallpaper rendering and presentation behind a new
  `[graphics] backend = "auto" | "cpu" | "gpu"` setting (environment override
  `LUGWALL_GRAPHICS_BACKEND`). The new optional `lugwall-gpu` crate uses
  dynamically loaded Vulkan (`ash`) to render cover-fit scaling (Lanczos3 /
  Triangle), every transition effect, blur preparation and texture copies,
  with all Vulkan `unsafe` isolated behind RAII types.
- DMA-BUF presentation through `zwp_linux_dmabuf_v1` with negotiated DRM format
  modifiers (no CPU round trip; one GPU copy per presented frame into the
  exported buffer), triple-buffered slots, explicit synchronization via
  `linux-drm-syncobj-v1` when the compositor and DRM timeline support it, and
  implicit DMA-BUF synchronization otherwise. When no shared format/modifier is
  available, GPU rendering falls back to `wl_shm` readback; `auto` selects the
  CPU backend instead and records the reason.
- Graphics diagnostics in `lugwall status` and the `status` IPC result: a new
  additive `graphics` object reports requested/selected backend, API, device,
  presentation method, capabilities and fallback reason. The human-readable
  status adds a `graphics:` line.
- `auto` selects the memory-bounded CPU renderer and `wl_shm` presentation
  because loading a Vulkan driver (RADV/LLVM) maps roughly 30 MiB of shared
  library pages before any image is decoded; explicit `graphics.backend = "gpu"`
  remains the hardware Vulkan/DMA-BUF path. A runtime GPU render failure switches
  the engine back to CPU, and image decoding plus palette extraction stay on
  shared CPU code so palettes are identical on both backends.
- CPU/GPU equivalence tests (`gpu_correctness`, `engine_graphics`) covering
  scaling, all effects and directions, easing curves, alpha handling, DMA-BUF
  modifier round-trips and simulated device-loss fallback, plus release
  benchmark examples `graphics_bench` (CPU vs GPU scaling, transitions,
  transfers, readback, end-to-end paint, initialization and sustained rendering)
  and `palette_bench` (why palette extraction stays on CPU).

### Changed

- Workspace switches no longer cancel previously started transitions or wait
  in a FIFO animation queue: every accepted workspace change starts its own
  concurrent transition as soon as media is ready, and survivors keep their
  independent progress when a new transition starts. A global resource guard
  keeps at most 10 active transitions by default; at the limit it discards the
  oldest active transition immediately, releases its frames/renderer/playback
  references, and starts the new one. Active/completed/discarded/released/failed
  counters are exposed in `status.runtime.counters`. Sequence allocation and
  pending insertion remain serialized, and the Hyprland watcher enqueues
  switches onto its dedicated processing thread.
- `/docs` is reorganized around feature contracts (transitions, wallpapers,
  playback, palette/themes, daemon/clients, configuration, performance and
  validation) instead of implementation structure and historical fix records;
  internal refactors no longer require documentation edits, while observable
  behavior changes update the matching feature page.
- The global palette/templates now follow the focused monitor's active
  wallpaper deterministically: background commits from unfocused outputs are
  ignored until focus moves there, theme notices are coalesced latest-wins in a
  queue that never drops the newest notice, and an obsolete palette generation
  is discarded before publishing. Startup priming also prefers the focused
  monitor. `lugwall palette generate` publishes `palette.json` and templates as
  one transaction.
- Native playback frames use a one-slot channel with wake-after-send instead of
  the previous 8 ms paint-loop polling fallback; rewind failures and silently
  dead decoder sessions now surface explicit playback errors instead of freezing
  the wallpaper, and idle `malloc_trim` runs only when every output is idle.
- Transition defaults are now `duration_ms = 600` and `easing = "ease-in-out"`
  (previously `200`/`ease-out`) so every effect and curve stays perceptible
  during workspace navigation. Explicit values in existing `config.toml` files
  are preserved; loading a missing/partial file inherits the new defaults,
  out-of-range durations clamp to 50..=2000 with a warning, and
  `LUGWALL_DURATION_MS` overrides the duration. Runtime changes to duration,
  easing or effect never mutate an already-active transition.
- The `live` feature (Wayland layer-shell) no longer implies `gpu` (Vulkan); CPU
  presentation via `wl_shm` works with `--features live`. Packaged builds use
  `--features live,gpu`. Building from source now requires `pkg-config` and the
  FFmpeg development libraries; the Arch packages depend on `ffmpeg` at runtime
  and no longer list `mpvpaper`.
- Workspace events are captured at ingestion as immutable sequence-tagged
  snapshots (workspace id, output, timestamp) and submitted directly to the
  engine; a delayed active-workspace query can no longer replace the event's
  identity. Activation preserves event order even when asynchronous preparation
  completes out of order. The daemon separates the paint owner thread from the
  palette/template and theme-sync threads, and post-switch re-assert cuts wait
  until no transition is active on the output.

- **Breaking:** the project was renamed from Wallflux to Lugwall. Every active
  identifier and path changed with it: the workspace crates are now
  `lugwall-core`, `lugwall-cpu`, `lugwall-colors`, `lugwall-wallpaper`,
  `lugwall-gpu` and `lugwall`; the binary and CLI are `lugwall`; configuration, cache and runtime
  paths use `lugwall` (`~/.config/lugwall`, `~/.cache/lugwall`,
  `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`); environment variables use the
  `LUGWALL_*` prefix; and the user unit and Arch packages are `lugwall.service`,
  `lugwall-bin` and `lugwall-git`. Existing installations must move their data
  and files to the new names; no compatibility aliases are provided.
- `lugwall daemon start`/`restart` retry the startup lock for a bounded window
  during an imminent shutdown; `lugwall config path` honors `--config`;
  `lugwall status` prints the wallpaper backend; shutdown waits up to 6 s to
  join the paint worker (covering the 5 s Vulkan fence timeout) and seals the
  event hub after the final `stopping` notice.
- `LUGWALL_DEBUG=1` animation summaries now report rendered frames, completed
  backend calls, skipped slots, rendering-start lateness, and separate
  preparation, render, backend-call and animation-clock timings. Backend calls
  are submissions, not proof of compositor presentation.
- `[wallpaper] transition` is the animation of every paint again: an explicit
  `set`, a preview and a workspace switch. The `switch_transition` key added in
  0.2.2 has been removed; `transition: "none"` still snaps.
- `lugwall-wallpaper` renders through a backend-neutral `FrameRenderer` trait
  with a CPU adapter over `lugwall-cpu` and an optional GPU adapter over
  `lugwall-gpu`; transition input frames are shared zero-copy and live media
  frames update active transitions. Packaged builds use `live,gpu`; CPU-only
  builds remain available and `graphics.backend` changes require a daemon restart
  (`daemon.reload` keeps the running renderer).
- `lugwall status` prints the selected graphics backend and presentation
  method; `--json` and the `status` IPC reply include the full `graphics`
  object.
- Palette extraction and still-image decoding remain CPU-only and are shared by
  both graphics backends.
- Lugwall now ships a single `lugwall` executable. The daemon remains an
  independent background process and runs as the hidden `lugwall __daemon` mode
  spawned by `lugwall daemon run` (alias `start`) and `lugwall daemon restart`;
  the separate daemon binary is no longer built or installed. The user unit
  now runs `/usr/bin/lugwall __daemon --foreground`.

### Removed

- External `mpvpaper` playback and poster extraction through an `ffmpeg`
  subprocess for wallpapers; both are replaced by the native FFmpeg media
  decoder in `lugwall-wallpaper`.
- The classic `hyprland.conf` example. Hyprland 0.5x uses the Lua config, and
  `hypr_lua.lua` replaces it.

### Security

- Template hooks no longer splice `{{ image }}`/`{{ wallpaper }}` values raw
  into `sh -c`: hook rendering expands them through `LUGWALL_IMAGE`/
  `LUGWALL_WALLPAPER` with quote-aware shell-context handling (including
  heredocs and nested command substitutions), and a `shell_quote` filter is
  available. Hook stdout is drained and discarded with bounded stderr capture,
  process groups are cancelled on timeout/shutdown, and hooks that leave
  descendants behind no longer hang the paint worker.
- IPC connections and event subscribers are capped (`MAX_CONNECTIONS`,
  `MAX_SUBSCRIBERS`), server writes have a timeout and disconnected
  subscribers are reaped without waiting for a published event. The runtime
  socket is created with `0600` permissions under a startup lock, and stale
  non-socket paths/foreign sockets are refused.
- Image and video extraction enforce encoded-size, decoded-pixel and ffmpeg
  timeout/output limits; atomic state, cache, assignment and template writes
  use exclusively created sibling temp files instead of predictable symlink
  targets.

### Fixed

- The IPC accept loop now polls the listener with a bounded timeout instead of
  blocking forever on `accept()`, so daemon shutdown completes even when the
  wake connection fails because the socket/session directory was removed during
  teardown (previously a detached test or session cleanup could leave a stuck
  daemon process).
- An occluded workspace transition that finished behind a newer preview or
  transition never emitted `WallpaperCommitted`, so its palette/theme update
  could be lost; occluded completions now emit the commit event. Failed
  workspace targets are removed from duplicate suppression so returning to the
  workspace retries instead of being suppressed forever.
- Batch assignment timeouts now roll back the persisted monitor map instead of
  leaving the new assignments in place while reporting failure; a scheduling
  update with an empty monitor discovery no longer tears down the active outputs.
- Post-reboot static/animated 150+ MiB RSS regression was caused by the stale
  installed `lugwall-git 0.2.2.r31.gc41dc91-1` package: Hyprland autostart ran
  the old `/usr/bin/lugwall`, which still selected explicit GPU (`libLLVM`,
  `libvulkan_radeon`, FFmpeg libraries) and kept `frame_cache_bytes=49.7 MiB`
  and `preloaded_cache_bytes=8.4 MiB`. The corrected working tree avoids those
  caches and defaults `auto` to CPU/`wl_shm`; `scripts/setup_lugwall_git.sh`
  now builds the installed package from the validated local source and verifies
  the running daemon's executable, PID uniqueness and memory.
- Workspace transitions no longer lose their opening frames to preparation or
  presentation latency. The visible animation clock (`started_at`) is unset
  while media prepares, resources build and the first frame waits for a
  Wayland callback/slot; it starts only after the progress-0 frame is accepted
  by the backend. Preparation/backend delays therefore do not consume the
  configured duration, and the terminal frame is generated at progress 1.0
  from that clock. The paint loop samples wall-clock timestamps after
  synchronous construction/render/presentation work, so startup latency is
  reported separately and cannot backdate `started_at`; while a transition
  renders or presents outside the output lock its snapshot stays in
  `active_transitions`, avoiding false active gaps. Per-transition diagnostics
  report event/prepare/first-submit/first-visible timestamps and visible
  duration. Animated playback now keeps
  running during transitions that reference its source or destination instead
  of being suspended/paused, propagates decoder and presentation errors into
  diagnostics, and joins stopped decoder threads through a bounded reaper.
- An occlusion regression could strand terminal transition frames forever:
  once a transition rendered its terminal frame while waiting for a Wayland
  callback and a newer transition completed first, the older transition stayed
  in `active_transitions` with its render targets and reserved bytes (up to the
  full active budget). Occluded terminal transitions now release immediately
  and `live_frames`/`playback` entries are pruned when their last reference
  goes away. Returning to a static wallpaper after animated playback now drops
  to ≈7.7–9.1 MiB RSS after idle (PSS ≈5–6.3 MiB, USS ≈5–6.2 MiB) instead of
  growing to ≈90–100 MiB; fresh static startup is ≈6.5–7.1 MiB. FFmpeg's
  NODELETE companion libraries keep clean file pages reclaimable: after the
  last decoder closes the shim drops those clean mappings' residency and trims
  idle glibc heap pages, while reporting all mappings/PSS/USS honestly.
- Long-lived daemon memory no longer grows into hundreds of megabytes during
  ordinary switching, 4K previews or video/GIF playback. Full-resolution frame
  caches were removed, completed snapshots keep metadata only, active transitions
  reserve frames against 96 MiB per output and pending preparation against 24
  MiB, and cover-fit scaling remains a streaming row resampler. FFmpeg is opened
  with `dlopen` only on media use, MP4/MOV/M4V avoid `libavformat`, playback
  keeps one parsed BGRA frame live via a paced rendezvous channel and unloads
  FFmpeg libraries after the last decoder closes; decoders stay active while an
  active transition references the path and stop once released. The daemon
  bounds glibc to one arena and pins the mmap/trim thresholds so released
  frames are unmapped; the release binary uses fat LTO, `opt-level = "s"` and
  `panic = "abort"`. On Hyprland/RADV the auto/CPU static daemon measures
  ≈6.5–7.1 MiB fresh and ≈7.7–9.1 MiB after returning from animated playback and
  idling; continuous 1080p MP4 playback measures ≈55–63 MiB RSS; a rapid burst
  across multiple animated paths can peak near 250 MiB while those decoder and
  transition references are simultaneously alive, then returns below 10 MiB
  once they release, with zero failed transitions.
- GPU fallback now clears every reachable GPU snapshot/live frame and drops
  presentation state before switching to CPU, so a failed Vulkan device cannot
  stay pinned; texture drops release budget accounting after device loss,
  staging reservations account for the driver allocation size, and animated
  transition frame updates reuse the backend transition/blur state when only
  the destination changed.
- The live Wayland backend refuses new pool creation beyond the 256 MiB
  retired/graveyard retention budget, restores an SHM slot when a write fails,
  destroys partially created SHM pools/buffers on error, and keeps at most one
  frame callback outstanding per output (timeout pacing no longer arms new
  callbacks).
- Every started transition now renders its own animation frames independently,
  including transitions hidden below a newer opaque layer. Previously only the
  highest-sequence transition produced frames while older active transitions
  merely advanced elapsed time and were marked completed, so their animation
  work was silently skipped. Occluded transitions now render their terminal
  frame before release, transition source snapshots come from the previously
  activated destination, and `status.runtime` reports rendered, composited,
  occluded and presented frame counts plus terminal-frame state so the three
  paths are distinguishable. Circle rendering uses exact row-interval copies
  (same mask as the GPU shader) so rapid concurrent transitions stay responsive.
- Workspace switches now use the live transition effect, easing and duration
  selected at runtime (for example `circle` from Quickshell) instead of falling
  back to config-file defaults when no `[wallpaper]` entry is present.
- Rapid workspace switching no longer freezes or drops transitions, and a
  `4 → 3 → 4` sequence (or longer `1 → 2 → … → 7` traversal) always finishes
  with the last workspace's wallpaper instead of a stale destination. Running
  transitions are never cancelled or reset by newer events; preparation
  failures keep the previous display and never attach another workspace's
  media; re-assert cuts no longer interrupt an active animation; native GIF/video
  decoders remain alive while a transition references them, are never started by
  superseded requests, and stop/reap after release or shutdown.

- Explicit-sync slots now retain the timeline session they were committed on
  across surface resets and GPU-slot retirement; old slots are never checked
  against a new timeline whose points restart at 1. Explicit-sync setup failure
  falls back to implicit DMA-BUF instead of disabling GPU presentation, and
  Vulkan/DRM exported file descriptors are checked and marked `FD_CLOEXEC`.
- Vulkan device creation enables `VK_KHR_image_format_list` before
  `VK_EXT_image_drm_format_modifier` (VUID-vkCreateDevice-ppEnabledExtensionNames-
  01387), derives DRM node paths from `VK_EXT_physical_device_drm` major/minor
  values, clamps Naga shader validation to Vulkan 1.1 capabilities, and caches
  per-target framebuffers to avoid per-frame allocation.
- Wayland output removal and closed layer surfaces move in-flight SHM/GPU
  buffers to a connection graveyard reaped after release/timeline completion;
  DMA-BUF import roundtrips are deadline-bounded instead of blocking the paint
  thread.
- Theme publishing, reload/variant state and event ordering: a failed template
  or hook aborts and rolls back all outputs, reload restores the previous live
  configuration on failure, `set_variant` propagates state persistence errors,
  and a superseded queued `wallpaper.set` receives an explicit error instead of
  another request's report. Event batches are published in sequence order.
- Wayland SHM presentation never reuses an unreleased buffer (it drops the
  frame with backpressure instead), `ensure_surface` uses a real polled
  configure deadline, output lookups are re-resolved by stable id after event
  dispatch, and GPU/DMA-BUF slots are retired only after compositor release.
- Vulkan DMA-BUF layout queries use the DRM memory-plane aspect, device loss is
  latched under the device lock for destruction checks, allocation dimensions
  and aggregate GPU memory are bounded, and `VkFramebuffer`/staging cleanup and
  explicit-sync rollback are complete on error paths.
- Transitions now derive progress from elapsed wall-clock time, skip overdue
  frames when rendering falls behind, and schedule the exact incoming frame at
  the end of the configured `duration_ms` timeline instead of stretching
  progress with missed frames. `duration_ms` targets the animation timeline,
  not end-to-end completion or physical display: preparation, synchronous
  rendering/backend submission and OS scheduling add latency.
- A paint superseded during transition preparation aborts before the animation
  clock starts: no stale first frame reaches the backend, `last_frame` keeps the
  previously displayed frame, and the monitor stays marked incomplete for the
  next repaint.
- A paint on one output no longer cancels a running transition on another
  output; paint cancellation is now tracked per monitor.
- A workspace switch no longer slides the wallpaper a second time when the
  palette is regenerated after the switch. Clients must refresh colors with
  `lugwall palette generate` instead of calling `lugwall set` again.
- `lugwall palette generate` honours a persisted `lugwall theme set`
  override, so regenerating a palette cannot flip the light/dark variant the
  daemon was told to keep.
- `lugwall daemon run` now returns after the startup palette and paint have
  completed (bounded at 10 seconds), so a client that starts with the daemon
  cannot paint a fallback before the daemon's first paint.
- `--debug` now traces `set`, `preview` and `preview-clear`, so a paint coming
  from a client is visible in the log.

### Packaging

- The systemd user unit no longer deletes the live socket in `ExecStartPre`;
  stale-socket cleanup stays inside the daemon's startup lock.
- GitHub Actions are pinned to full commit SHAs (and the Arch build container to
  a digest), the docs deploy is gated to `master` pushes, checkouts disable
  credential persistence, and CI runs `spirv-val --target-env vulkan1.1` on the
  generated shader.
- The lockfile updates `serde`, `serde_core` and `serde_derive` from yanked
  1.0.229 to 1.0.230.
- `lugwall-bin` checksums are reset to `SKIP` for an unreleased tree, and the
  release-assets job names that mistake instead of failing on a missing
  download.
- The Arch packages list `vulkan-icd-loader`, `vulkan-radeon`, `vulkan-intel`,
  `vulkan-nouveau` and `nvidia-utils` as optional dependencies for GPU
  acceleration (the CPU fallback works without them);
  `packaging/config.toml.example` documents `[graphics]`.
- Packages, release assets, CI and the user unit install only `/usr/bin/lugwall`;
  the obsolete separate daemon executable is gone.
- The release documentation site now lives in `web/` and is built/deployed by the
  Docs workflow; `docs/` holds source-code documentation for contributors, and
  packaging installs release documentation sources from `web/src/content/docs/`.

## [0.2.2] - 2026-12-10

### Added

- `[wallpaper] switch_transition` (and `LUGWALL_SWITCH_TRANSITION`) to animate
  event-driven workspace repaints separately from an explicit `set`. This
  option was removed again in 0.2.3; `transition` drives every paint.

### Fixed

- CI installs the real package when `makepkg` also produces a debug split
  package.

## [0.2.1] - 2026-12-10

### Fixed

- A workspace switch no longer replays the configured slide transition after
  the compositor has already moved the workspace. Event-driven repaints cut;
  an explicit `set` keeps the configured transition. A regression test counts
  backend frames: one for a switch, many for a set.
- `lugwall-git` produces a usable version on a tag-less or shallow clone by
  falling back to the commit count instead of an empty `git describe`.

### Changed

- The release-assets job compares source trees between the tag and the tested
  commit instead of requiring the tag to point at that exact commit.

## [0.2.0] - 2026-12-10

This release restructured the project around two engines and made the CLI the
only user-facing interface. It changes configuration, packaging and the IPC
surface.

### Changed

- **Breaking:** the workspace is four crates instead of eight:
  `lugwall-core`, the independent engines `lugwall-wallpaper` and
  `lugwall-colors`, and the `lugwall` application layer.
- **Breaking:** the desktop theme-applier crate and its integrations are gone.
  Lugwall no longer applies themes itself: a `[templates.<name>]` entry declares
  the file to render and where to write it.
- **Breaking:** the `palette.get`, `palette.render`, `theme.apply`,
  `template.list` and `config.get` RPCs were removed. Palette generation, JSON
  export, template rendering and configuration reads are local CLI commands.
- **Breaking:** `[daemon] autostart_theme` and `[palette] mode` were removed.
  `[theme] variant_mode` is the single light/dark decision.
- **Breaking:** AUR packaging split into `lugwall-bin` (prebuilt release
  asset) and `lugwall-git` (builds `master`). Both provide and conflict with
  `lugwall`.
- The daemon accepted options only while `lugwall` owned the lifecycle
  (`daemon run`, `daemon restart`, `daemon status`, `daemon stop`). Since the
  unreleased single-executable change, the daemon runs as the hidden `lugwall
  __daemon` mode.

### Added

- Palette extraction from images, GIFs and video first frames, the JSON palette
  export/import, and a content-addressed palette cache.
- The template catalog with user/system precedence, seeding, restore, per-entry
  errors, hooks and a test that renders every shipped template.
- 17 default template examples installed to
  `/usr/share/lugwall/templates/`.
- A daemon startup pass that primes and paints the visible workspace, so a
  restart no longer leaves the background blank, plus a publish lock so the
  worker, startup and `theme set` cannot interleave.
- `packaging/release.sh` builds and verifies the release asset, refreshes the
  `lugwall-bin` checksum and both `.SRCINFO` files, and supports a `--dev`
  mode for CI.

## [0.1.0] - 2026-12-09

### Added

- Initial release: wallpaper assignments with animated playback, a
  layer-shell backend, palette generation and caching, theme rendering and
  application, a JSON-RPC daemon, a CLI, events, and an Arch package.
- Documentation for architecture, configuration, IPC, palette mapping,
  integrations and known limitations.

[Unreleased]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.2.2...master
[0.2.2]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.2.1...v0.2.2
[0.2.1]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Ramon-Ariel-ET12/Lugwall/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/Ramon-Ariel-ET12/Lugwall/releases/tag/v0.1.0

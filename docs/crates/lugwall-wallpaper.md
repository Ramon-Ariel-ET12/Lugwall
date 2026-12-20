# `lugwall-wallpaper`

The wallpaper engine: assignments, native FFmpeg media probing/decoding and
playback, asynchronous preparation, concurrent transitions with deterministic
per-output composition, Hyprland workspace watching, and presentation through CPU
or GPU backends.

It does not know about palettes or templates. All renderer and Wayland work
happens on the single paint thread that calls `Engine::step_presentations`.

## Modules

| Module | Responsibility |
|---|---|
| `lib.rs` | `Engine` state and core API, per-output runtime types, bounded caches and shared helpers (`SurfaceBackend`, `EngineError`, `NullBackend`). |
| `engine_admission.rs` | Ordered request admission, preparation result ingestion and byte budgets, pending prep scheduling, `step_presentations`, transition construction and failure reporting. |
| `engine_composition.rs` | Per-transition frame rendering, composition/presentation selection, terminal/release handling, GPU fallback and stall bounds. |
| `engine_playback.rs` | Native decoder session reconciliation, frame polling and update of active snapshots, playback deadlines, `next_deadline` and structured diagnostics. |
| `engine_assets.rs` | Cache warming (`preload_all`), compatibility still lookup, cover-fit lookup/insertion, `seed_shown` and `shows`. |
| `engine_controls.rs` | Output sizes, monitor retention, animation settings and assignment read helpers. |
| `engine_fallback.rs` | CPU destination reload and complete GPU-to-CPU fallback state clearing. |
| `engine_submit.rs` | Asynchronous request submission and cache-hit metadata reuse. |
| `engine_compat.rs` | Synchronous compatibility helpers used by tests and local flows (`present`, `set_wallpaper`, batch helpers, `repaint_active`). |
| `scene.rs` | Request/event/outcome types, transition lifecycle and immutable wallpaper snapshots, layered composition rule, structured events and JSON diagnostics. |
| `prep.rs` | Bounded preparation worker pool (`PrepService`, `Preparer`, `NativePreparer`, `PreparedMedia`) of two workers: native probe/first frame (still decode reuses the probe frame instead of decoding twice), native poster generation, tagged with request identity. |
| `media/` | Native FFmpeg module: C shim (`ffmpeg_shim.c`/`.h`) for open/probe/next-frame/rewind, safe `NativeDecoder`, `probe`, cached `is_animated`, native JPEG poster cache, fixture tests. `build.rs` links libavformat/libavcodec/libavutil/libswscale through pkg-config and compiles the shim. |
| `assign.rs` | Per-monitor assignment TOML persistence (`Assignments`), validation, atomic writes. |
| `decode.rs` | Still-image validation/load via the `image` crate, size caps, `Decoded`, `cover_fit` adapter delegating to `lugwall-cpu`. |
| `transition.rs` | Re-exports shared `Effect`/`Easing`/`Direction`/`TransitionSpec` from `lugwall-core` plus transition scheduling constants/helpers (`DEFAULT_DURATION_MS`, `frame_count`, `frame_period`). CPU pixel execution lives in `lugwall-cpu`; GPU in `lugwall-gpu`. |
| `pacing.rs` | Pure 60 Hz `FrameScheduler` primitives still used by transition timing tests and metrics; engine progress is elapsed-time based. |
| `render.rs` | Backend-neutral `FrameRenderer` trait (`cover_fit`, `blank`, `create_target`, `transition`, `clone_frame`, `frame_bytes`), `CpuRenderer`, `Frame`, `GraphicsInfo`, `RendererKind`. |
| `gpu_render.rs` | `GpuRenderer` adapter implementing `FrameRenderer` over `lugwall-gpu`. |
| `backend.rs` | Runtime selection: `select_graphics(preference)`, CPU/GPU/auto rules, `GraphicsRuntime`. |
| `live/` | Live Wayland layer-shell backend split into `mod.rs` (connection/state/output types), `slots.rs` (SHM/DMA-BUF slots, callbacks, reap/retention budget), `present.rs` (surface flush/pump/roundtrip), `gpu.rs` (GPU slots/explicit sync selection), `sync.rs` (DRM syncobj ioctls and explicit timeline setup), and `protocol.rs` (Wayland dispatch). |
| `player.rs` | `Player` service trait (`NativePlayer`, `NullPlayer`), per-(monitor,path) bounded decoder threads, timestamped frame queues, wake hooks, native poster helper and animated palette source selection. |
| `watch.rs` | Hyprland event socket watcher and event parser (`Switch`), reconnect backoff, `settle()`. |
| `monitor.rs` | `hyprctl monitors -j` discovery and JSON parsing (`Monitor`, including `focused`). |
| `locks.rs` | Poison-tolerant `Mutex`/`RwLock` helpers. |

## Engine API and threading

`Engine` is thread-safe for request submission, diagnostics and assignment
reads. Only one thread at a time may call `step_presentations(now)` (enforced by
an internal stepping lock); the daemon's paint thread is that owner. Renderer
and backend calls are made outside the per-output state lock.

Core types:

- `PaintRequest { sequence_id, output_id, workspace, workspace_id, path, effect,
  direction, duration_ms, easing, kind, persist_assignment, received_at }`.
  `RequestKind` is `Workspace`, `Set`, `Preview`, `Startup` or `Reassert`.
- `EngineEvent` emitted by a step: `RequestPrepared`, `TransitionStarted`,
  `TransitionCompleted`, `TransitionFailed`, `TransitionReleased`,
  `RequestFailed`, `WallpaperCommitted`.
- `WorkspaceEvent { sequence_id, output_id, workspace_id, workspace, received_at }`
  is captured at ingestion; the engine resolves the assignment from the captured
  workspace id, never from a delayed active-workspace query.
- `Engine::submit_request` / `submit_workspace_event` validate the monitor,
  enforce the per-output pending/queue limits, enqueue a bounded preparation job
  and return a monotonic sequence id. They never wait for decoding or painting.
- `Engine::step_presentations(now)`: drains completed preparation results,
  admits ready requests in sequence order, advances every active transition's
  clock, renders every due transition frame independently (visible or
  occluded), composes and presents at most one coherent frame per ready output,
  completes/releases finished transitions and returns the lifecycle events.
- `Engine::next_deadline(now)` returns the next wake time; `wait_for_wake` /
  `wait_for_request` synchronize the paint thread, worker and IPC waiters.
- Compatibility synchronous helpers (`set_wallpaper`, `present`,
  `set_wallpapers_batch`, `repaint_active`) submit requests and drive a local
  step loop. Production daemon paths use the asynchronous API.

### Ordered admission, concurrent execution

- Requests are stored in a `BTreeMap` per output keyed by sequence id. A later
  prepared request never activates ahead of an earlier blocked/failed head.
- Multiple transitions can be active on the same output simultaneously
  (`MAX_ACTIVE_TRANSITIONS_PER_OUTPUT = 16`) subject to the per-output frame
  byte budget `MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 128 MiB` (destination frame,
  render targets and blur intermediates; at 1080p five simultaneous transitions,
  at 4K one). A full active set or exhausted byte budget queues prepared
  requests in order. `MAX_PENDING_REQUESTS_PER_OUTPUT = 64` rejects excess
  unstarted requests explicitly (`EngineError::Overloaded`, diagnostic
  `overload_events`); prepared-but-unadmitted media is limited to
  `MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 64 MiB` and further preparation jobs
  are scheduled as budget frees. Preparation queue cap is 128 with 2 workers.
- Every started transition owns immutable `WallpaperSnapshot`s for source and
  destination (path, workspace, animated flag, palette path, `Arc<Frame>`),
  its own start timestamp, duration, effect/direction/easing, progress,
  private render job/scratch target and lifecycle state. No event mutates an
  already-started transition.
- Lifecycle states are `Created → Running → Completed → Released`. `Failed` is
  reserved for shutdown, output removal, unrecoverable renderer failure or a
  presentation stall bound (`MAX_PRESENTATION_STALL = 5 s`); `Failed` is
  followed by `Released`. Every started transition reaches a terminal state.
- Progress is elapsed-time based (`(now - started_at) / duration`), never
  frame-count based. Every active transition advances every step and renders
  its own due frames independently, including transitions occluded by a newer
  opaque layer. An occluded transition renders its terminal progress-1.0 frame
  before it completes and releases; it is never treated as fully animated
  merely because its clock elapsed.

### Composition semantics

A monitor has one physical presentation surface. All current effects produce
full-screen opaque frames. The deterministic composition rule is:

- Layers are ordered by monotonically increasing sequence id.
- The **highest sequence id** transition is the visible layer; an opaque layer
  covers every older layer, so the per-output compositor selects that top layer
  and produces exactly one coherent frame per output per tick. Older transitions
  continue rendering their own frames, advance their clocks, render their
  terminal frames and complete/release without being able to overwrite a newer
  destination.
- A newly admitted transition captures the immutable destination snapshot of the
  previously activated transition (or the seeded image) as its `source`
  snapshot, never a delayed global query or a partially presented frame. Its
  source workspace id is that snapshot's workspace, so direction and identity
  follow event order even while an older frame is still displayed.
- When the visible transition reaches progress 1, its destination is presented
  and promoted to `completed_top`, which remembers the newest completed
  destination. Older transitions completing later never replace it. If the
  visible transition fails, the composer falls back to the newest completed
  destination (or the next running layer if no completed destination exists).
- All due active transitions are rendered per output tick, each into its own
  private target. The composed output selects only the highest-sequence frame,
  so rendered frames from occluded layers are counted in `occluded_frames` and
  never presented over a newer layer. `composited_frames` counts frames that
  became the selected top composition, and `presented_frames` counts frames
  accepted by the backend. If a newer layer fails before completion, the next
  lower running layer can become visible with its latest independently rendered
  frame.
- Post-switch `Reassert` cuts are ordinary transitions with newer sequence ids.
  The daemon defers them while any transition is active on that output, so a
  correction cut never interrupts a running animation.

### Presentation pacing and backpressure

- `SurfaceBackend` adds `frame_ready(monitor)`. The live backend requests one
  `wl_surface.frame` callback per commit owned by the output (tagged with output
  id + callback sequence + generation), never by a transition. `frame_ready`
  pumps Wayland non-blockingly and opens after the callback fires or after
  `FRAME_CALLBACK_FALLBACK = 50 ms` if the callback is lost.
- Deadline pacing uses each transition's own next 60 Hz sample deadline; an
  overdue sample is rendered at its true elapsed-time progress instead of
  stretching the timeline. A non-ready output or transient
  `RenderError::Backpressure` schedules a presentation retry at
  `FRAME_RETRY = 2 ms` without sleeping inside the backend or stopping
  independent transition rendering/clocks. Final frames are retried until
  accepted or failed by the stall bound. Other outputs continue advancing.
- `WaylandBackend::acquire_slot` / `acquire_gpu_slot` check availability once
  and return `Backpressure` when all triple-buffered slots are still in flight;
  they never poll-sleep. Releases/events are pumped when the output is checked.

### Native media preparation and playback

- `PrepService` runs `media::probe` on worker threads: opens the real decoder,
  decodes the first frame and tests for a second frame without converting it to
  BGRA, determining animation independent of extension. That first BGRA frame is
  returned for both stills and animated media (no second image-crate decode).
  Animated media gets a natively encoded JPEG poster (image crate, atomic temp +
  rename, bounded cache) used for palette sampling. Results carry request
  sequence/output/path identity; activation ignores results whose request is gone
  and never mixes another workspace's media into a failed request.
- Preparation failure emits `RequestFailed` with the captured identity; for
  workspace switches the previous display remains, for explicit sets the RPC
  reports an error and no assignment is persisted.
- `Player` (`player.rs`) is the native playback service. `NativePlayer::play`
  starts one decoder thread per active `(monitor, path)` pair with a bounded
  `sync_channel(2)`; the worker decodes frames with FFmpeg/swscale, emits
  timestamped BGRA frames (absolute monotonic timestamps across rewound loops)
  and wakes the paint thread through the engine wake hook. `poll` drains at most
  two events per step; zero-copy Arc frames hand ownership to the engine. Stops
  set a cancel flag, drop the receiver and reap worker handles off the paint
  thread (`Drop` joins remaining workers). `NullPlayer` is a deterministic test
  double. There is no external player process.
- The engine keeps a `PlaybackRuntime` per path on each output: bounded pending
  frames (capacity 4, newest-due wins with counted drops under lag), media
  clock origin at first frame arrival, next-due deadline, error string and
  decoded/presented/dropped counters. `poll_playback` runs before composition,
  converts due frames through the active `FrameRenderer`, updates
  `live_frames` and every active transition source/destination snapshot with the
  same path, and presents live frames when the animated path is the completed
  top layer. A delayed or stalled decoder never blocks transition clocks or
  presentation; the last valid frame stays on screen.
- Media lifecycle is reference-driven: `reconcile_playback` starts a decoder for
  every animated path referenced by an active transition source/destination or
  the completed top layer and stops decoders for paths no longer referenced.
  This keeps outgoing video alive across its transition and prevents superseded
  requests that never started from creating a decoder. Active transitions retain
  immutable snapshot frames and `Arc` textures regardless of
  `frame_cache`/`preloaded` eviction. Both caches are byte-budgeted:
  `PRELOADED_CAP = 8` / `PRELOADED_BYTES_CAP = 8 MiB` and `FRAME_CACHE_CAP = 8`
  / `FRAME_CACHE_BYTES_CAP = 48 MiB`. A cache hit on the cover-fitted frame
  creates metadata-only `PreparedMedia` (no source pixels retained and no
  preparation job submitted); preparation results are not copied into the
  decoded-media cache on every admission.
- Playback and palette work are independent: `palette_path` points at the poster
  for animated media, the still file otherwise. `status.player` reports
  `"native"` and `status.animated_supported` is true when the native decoder is
  compiled and available.

### Runtime GPU fallback

`Engine` stores `GraphicsInfo`. On a GPU render/presentation error it logs the
error, increments `gpu_fallbacks`, switches to `CpuRenderer`, detaches GPU
backend state, clears cached renderer frames, replaces every reachable GPU
snapshot/live frame on all outputs with CPU equivalents (or drops it), presents
the latest accepted destination on CPU, and records `fallback_reason`. DMA-BUF
failure falls back that output to `wl_shm` readback; explicit-sync setup failure
falls back to implicit DMA-BUF.

## Assignments (`assign.rs`)

Format per monitor (`<dir>/<monitor>.toml`):

```toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/walls/forest.png"
```

- `valid_monitor` rejects empty names, `.`, `..` and names containing `/`, `\`
  or NUL.
- `load` skips malformed/unreadable monitor files with a stderr warning instead
  of refusing to start. File name `lugwall.toml` is reserved/skipped.
- `set`, `set_many`, `replace_monitor` and `remove` persist atomically
  (exclusive sibling temp + rename) and roll back in-memory state if the write
  fails.

## Decoding and cover-fit (`decode.rs`)

- Limits: `MAX_ENCODED_BYTES = 64 MiB`, `MAX_PIXELS = 64,000,000`; dimensions
  are validated before decoding (decompression-bomb guard).
- `load` decodes to BGRA; `validate` checks existence/decodability without
  keeping pixels.
- Output frame layout is ARGB8888 little-endian (`B,G,R,A` in memory), matching
  `wl_shm` `WL_SHM_FORMAT_ARGB8888`.
- `cover_fit` delegates pixel work to `lugwall_cpu::cover_fit_bgra` (central
  crop, Lanczos3 upscale, Triangle downscale, identity-copy shortcut, streaming
  two-pass resampler with only a row and weight-table scratch allocation).
- Animated paths are probed through `media::probe`; static frames decoded by
  FFmpeg are accepted even when the image crate lacks that still format.

## Transitions (`transition.rs`, `lugwall-cpu`, `lugwall-gpu`)

`Effect` values: `Slide`, `Fade`, `Cut` (alias `none`), `Zoom`, `Blur`, `Wipe`,
`Circle` (alias `circular`), `Split`. `Easing`: `Linear`, `EaseIn`, `EaseOut`
(default), `EaseInOut`. `direction_for(from, to)` derives forward/backward/flat
from workspace ids. These contract types live once in `lugwall-core::render`;
`lugwall-wallpaper::transition` re-exports them and keeps engine scheduling
constants.

CPU `Transition` (`crates/lugwall-cpu`) owns shared input frames, geometry,
direction and per-effect state. `update_shared` swaps immutable `Arc<Vec<u8>>`
inputs for live video frames without resetting the animation clock, invalidating
only old-frame-derived blur preparation. `prepare()` builds expensive resources
before the clock starts; `render(out, progress)` writes one frame using an enum
`match`, not a trait registry. The GPU backend implements the same contract with
shared `TransitionSpec`.

## Renderer abstraction and backend selection

`render.rs`:

- `FrameRenderer` exposes `kind()`, `cover_fit`, `blank`, `create_target`,
  `transition`, `clone_frame`, `frame_bytes`. The CPU implementation is the
  reference; the GPU adapter lives in `gpu_render.rs`.
- `GraphicsInfo` fields mirror the IPC `status.graphics` object: `requested`,
  `selected`, `api`, `device`, `device_type`, `vendor_id`, `device_id`,
  `driver_version`, `presentation`, `dmabuf`, `explicit_sync`, capabilities and
  `fallback_reason`.

`backend::select_graphics`:

- `cpu`: never initializes Vulkan; uses `WaylandBackend` if `live` succeeds, else
  `NullBackend` (`wl_shm`/`headless` presentation).
- `auto`: with `live`, connects to Wayland; if `zwp_linux_dmabuf_v1` is absent,
  no hardware Vulkan GPU is available, or no common format modifier exists, runs
  CPU and records the reason. With GPU+feedback it selects a DRM device via
  `VK_EXT_physical_device_drm`, honors compositor tranche order, attaches the
  GPU context and reports `dmabuf (explicit sync)` or `dmabuf (implicit sync)`.
- `gpu`: requires a hardware GPU (startup error otherwise). If the compositor
  shares no DMA-BUF format/modifier it still renders on GPU and presents through
  `wl_shm (gpu readback)`.

Software rasterizers (`llvmpipe`/`lavapipe`) are rejected as hardware devices.

## Live Wayland backend (`live/`)

The backend is split across `live/mod.rs` (connection, outputs, slot types),
`live/slots.rs` (callbacks, SHM/DMA-BUF slot acquire/release, reap and retention
budget), `live/present.rs` (surface flush/pump/roundtrip), `live/gpu.rs`
(GPU-slot setup and fallback), `live/sync.rs` (DRM syncobj ioctls/timelines) and
`live/protocol.rs` (Wayland dispatch).

- Creates one `zwlr_layer_surface_v1` per output on the calling thread, with
  single-pixel buffer scale, background layer and `exclusive_zone = -1`.
- **Frame callbacks**: each output owns a callback sequence. Every commit asks
  for a `wl_surface.frame` callback before `commit`; `frame_ready` consumes the
  matching `Done` or falls back after 50 ms. At most one callback is outstanding
  per output: after a timeout, fallback pacing continues committing without
  arming additional callbacks until the old `Done` arrives or the surface resets.
  Stale callbacks from after a reconfigure/heal are ignored by output
  id/sequence.
- **SHM path**: triple-buffered `wl_shm` slots; never reuses an unreleased
  buffer; a failed write restores the slot instead of wedging it; `acquire_slot`
  returns backpressure immediately when full; release events mark slots free;
  error paths destroy constructed buffers/pool; retired surfaces/buffers are
  reaped after release and new pool creation is refused beyond the 256 MiB
  retention budget (`MAX_RETIRED_POOL_BYTES`).
- **DMA-BUF path**: negotiates formats/modifiers from `zwp_linux_dmabuf_v1`
  v4+ default feedback (preferred devices/tranches) or legacy v1–v3 events;
  triple-buffered exported slots; non-blocking `acquire_gpu_slot`; explicit
  sync release timelines checked with non-blocking ioctl.
- **Explicit sync**: `wp_linux_drm_syncobj_manager_v1` + DRM syncobj timeline on
  the render node reported by Vulkan; acquire/release points set per commit;
  falls back to implicit DMA-BUF if setup fails.
- Buffer imports are deadline-bounded; output/wl_surface resolution tolerates
  hotplug; fd creation is `FD_CLOEXEC`.

## Native media and posters (`media/`, `player.rs`)

- `media::NativeDecoder` wraps the C shim: `lw_media_open` opens the format,
  finds the best video stream, verifies `avcodec_find_decoder`, copies stream
  parameters into a decoder context and records dimensions/duration;
  `lw_media_next_frame` drains packets, converts frames to packed BGRA with
  `sws_scale`, normalizes PTS so the first frame is at 0, synthesizes durations,
  and returns 1/0/negative for frame/EOF/error; `lw_media_rewind` seeks to start
  and flushes decoder state for looping; `lw_media_close` frees all resources.
  FFmpeg log output is suppressed (`AV_LOG_QUIET`); errors are returned through
  the shim buffer.
- `media::probe(path)` decodes the first frame and checks for a second frame
  without converting it (`lw_media_next_frame` accepts a null destination to
  discard); it returns `MediaProbe { info, first, animated }` without allocating
  a second Rust frame buffer. `NativePreparer` uses that first frame for stills
  too, avoiding a second image-crate decode. `is_animated` caches `(size, mtime)`
  hashes (bounded 128 entries) and falls back to the extension hint only for
  missing/unopenable files.
- `media::write_poster` encodes the BGRA first frame as JPEG through the image
  crate using an exclusive temp file and atomic rename; no external process is
  spawned. `player::ensure_poster` and the bounded poster cache are used by the
  palette path.
- `Player` trait (`name`, `available`, `stop`, `stop_path`, `play`, `is_running`,
  `poll`, `set_wake_hook`) is implemented by `NativePlayer` (real bounded
  decoders, per-`(monitor, path)` sessions) and `NullPlayer` (tests).
  `PlayerError::Missing` is returned when a test double is not available.
- `palette_source_for(path)` chooses `PaletteSource::Still` or
  `PosterNeeded`; animated wallpapers sample the natively generated poster.

## Watcher and monitors (`watch.rs`, `monitor.rs`)

- `socket_path()`: `$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock`
  with fallback `socket2.sock`.
- Recognized events (`parse_switch`):
  `focusedmon[v2]`, `workspace[v2]`, `moveworkspace[v2]`,
  `monitoradded/removed[v2]` (sets `monitors_changed`),
  `createworkspace/destroyworkspace[v2]` (sets `workspace_list_changed`).
  Named/special workspaces without integer ids are ignored.
- Reconnect backoff starts at 200 ms, doubles to 2 s; healthy sessions reset the
  backoff. Line length is capped at 64 KiB.
- `settle()` reads `LUGWALL_SETTLE_MS` (default 500 ms).
- `monitor::discover()` runs `hyprctl monitors -j` and parses name, size,
  `focused` and `activeWorkspace.id`.

## Diagnostics

`Engine::diagnostics()` returns serializable `EngineDiagnostics`:

- counters: started/completed/failed/released transitions, prepared/failed
  requests, stale/unmapped/overload/dropped events, max concurrent transitions,
  max pending requests, presented frames, backpressure retries, GPU fallbacks;
- cache counts/bytes (`frame_cache_entries`, `frame_cache_bytes`,
  `preloaded_cache_entries`, `preloaded_cache_bytes`) and `prep_in_flight`;
- per output: active and pending counts, last received/activated/completed
  sequence, requested/presented workspace and wallpaper, presented sequence,
  frame callback readiness, `incomplete`, playing path, active native
  `playback_paths` with decoded/presented/dropped/error counters, active peak,
  active render target count, `active_frame_bytes`, `pending_prepared_bytes`,
  `pending_prep_reserved_bytes` and `playback_pending_bytes`;
- per active transition: sequence, output, source/destination workspace,
  wallpaper paths, start time, duration, progress, lifecycle state, effect,
  easing, direction, rendered/composited/occluded/presented frame counts,
  terminal-frame state, next due time, last/max frame interval and request
  kind.

## Tests

- Unit tests under `src/tests/` (`concurrency.rs`, `lifecycle.rs`, `media.rs`,
  `memory.rs`) cover mandatory deterministic scenarios A–I, real GIF/MP4 native
  playback, rapid-switch integrity, lifecycle/cache/fallback behavior, and the
  byte-budget/cache-hit/pending-preparation memory regressions.
- Integration tests: `tests/engine_graphics.rs`,
  `tests/gpu_correctness.rs`, `tests/fallback_selection.rs`.
- Examples: `graphics_bench`, `transition_bench`, `graphics_probe`,
  `live_gpu_smoke`.
- See [Testing](../testing.md).

# `lugwall-wallpaper`

The wallpaper engine: assignments, image decoding/cover-fit, asynchronous media
preparation, concurrent transitions with deterministic per-output composition,
animated playback through `mpvpaper`, Hyprland workspace watching, and
presentation through CPU or GPU backends.

It does not know about palettes or templates. All renderer and Wayland work
happens on the single paint thread that calls `Engine::step_presentations`.

## Modules

| Module | Responsibility |
|---|---|
| `lib.rs` | `Engine` public API, per-output runtime state, transition admission/presentation, fallback, diagnostics and compatibility helpers. |
| `scene.rs` | Request/event/outcome types, transition lifecycle and immutable wallpaper snapshots, layered composition rule, structured events and JSON diagnostics. |
| `prep.rs` | Bounded preparation worker pool (`PrepService`, `Preparer`, `NativePreparer`, `PreparedMedia`): still decode and GIF/video poster extraction off the paint thread, tagged with request identity. |
| `assign.rs` | Per-monitor assignment TOML persistence (`Assignments`), validation, atomic writes. |
| `decode.rs` | Still-image validation/load, size caps, `Decoded`, CPU `cover_fit` (Lanczos3 upscale, Triangle downscale). |
| `transition.rs` | `Effect`, `Easing`, `Direction`, `Transition` pixel work, `prepare`, `render`, effect name parsing, direction from workspace order. |
| `pacing.rs` | Pure 60 Hz `FrameScheduler` primitives still used by transition timing tests and metrics; engine progress is elapsed-time based. |
| `render.rs` | Backend-neutral `FrameRenderer` trait (`cover_fit`, `blank`, `create_target`, `transition`, `clone_frame`, `frame_bytes`), `CpuRenderer`, `Frame`, `GraphicsInfo`, `RendererKind`. |
| `gpu_render.rs` | `GpuRenderer` adapter implementing `FrameRenderer` over `lugwall-gpu`. |
| `backend.rs` | Runtime selection: `select_graphics(preference)`, CPU/GPU/auto rules, `GraphicsRuntime`. |
| `live.rs` | Live Wayland layer-shell backend: outputs/surfaces, per-output `wl_surface.frame` callbacks, non-blocking SHM/DMA-BUF slot acquisition, v4 DMA-BUF feedback and legacy modifiers, explicit DRM syncobj vs implicit sync, generation/graveyard lifetime management. |
| `player.rs` | `Player`/`MpvpaperPlayer`/`NullPlayer`, poster extraction (`ensure_poster`), animated palette source selection. |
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
  clock, completes/releases finished transitions, renders/presents the visible
  layer once per ready output and returns the lifecycle events.
- `Engine::next_deadline(now)` returns the next wake time; `wait_for_wake` /
  `wait_for_request` synchronize the paint thread, worker and IPC waiters.
- Compatibility synchronous helpers (`set_wallpaper`, `present`,
  `set_wallpapers_batch`, `repaint_active`) submit requests and drive a local
  step loop. Production daemon paths use the asynchronous API.

### Ordered admission, concurrent execution

- Requests are stored in a `BTreeMap` per output keyed by sequence id. A later
  prepared request never activates ahead of an earlier blocked/failed head.
- Multiple transitions can be active on the same output simultaneously
  (`MAX_ACTIVE_TRANSITIONS_PER_OUTPUT = 16`); a full active set queues prepared
  requests in order. `MAX_PENDING_REQUESTS_PER_OUTPUT = 64` rejects excess
  unstarted requests explicitly (`EngineError::Overloaded`, diagnostic
  `overload_events`); preparation queue cap is 128 with 4 bounded workers.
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
  frame-count based. All active transitions advance every step; occluded
  transitions still reach completion and release independently.

### Composition semantics

A monitor has one physical presentation surface. All current effects produce
full-screen opaque frames. The deterministic composition rule is:

- Layers are ordered by monotonically increasing sequence id.
- The **highest sequence id** transition is the visible layer; an opaque layer
  covers every older layer, so the per-output compositor selects that top layer
  and produces exactly one coherent frame per output per tick. Older transitions
  remain logically active, advance their clocks and complete/release without
  being able to overwrite a newer destination.
- A newly admitted transition captures the output's currently presented
  composite frame as its immutable `source` snapshot (or a blank frame on first
  paint). Its source workspace id is the previously activated destination
  workspace, so direction and identity follow event order even while an older
  frame is still displayed.
- When the visible transition reaches progress 1, its destination is presented
  and promoted to `completed_top`, which remembers the newest completed
  destination. Older transitions completing later never replace it. If the
  visible transition fails, the composer falls back to the newest completed
  destination (or the next running layer if no completed destination exists).
- Only the visible running transition is rendered per output tick; occluded
  transitions are advanced logically instead of consuming full-frame render
  passes, keeping CPU/GPU cost bounded while an animation stack is deep.
- Post-switch `Reassert` cuts are ordinary transitions with newer sequence ids.
  The daemon defers them while any transition is active on that output, so a
  correction cut never interrupts a running animation.

### Presentation pacing and backpressure

- `SurfaceBackend` adds `frame_ready(monitor)`. The live backend requests one
  `wl_surface.frame` callback per commit owned by the output (tagged with output
  id + callback sequence + generation), never by a transition. `frame_ready`
  pumps Wayland non-blockingly and opens after the callback fires or after
  `FRAME_CALLBACK_FALLBACK = 50 ms` if the callback is lost.
- Deadline pacing uses the transition's next 60 Hz sample deadline; a
  non-ready output or transient `RenderError::Backpressure` schedules a retry at
  `FRAME_RETRY = 2 ms` without sleeping inside the backend. Final frames are
  retried until accepted or failed by the stall bound; intermediate frames may
  be skipped when slots are busy. Other outputs continue advancing.
- `WaylandBackend::acquire_slot` / `acquire_gpu_slot` check availability once
  and return `Backpressure` when all triple-buffered slots are still in flight;
  they never poll-sleep. Releases/events are pumped when the output is checked.

### Media preparation and players

- `PrepService` runs `decode::load` for stills and `player::ensure_poster` +
  poster decode for GIF/video on worker threads. Results carry the request
  sequence/output/path identity; activation ignores a result whose request is
  gone and never mixes another workspace's image into a failed request.
- Preparation failure emits `RequestFailed` with the captured path/workspace
  identity; for workspace switches the previous display remains, for explicit
  sets the RPC reports an error and no assignment is persisted.
- Active transitions retain their immutable source/destination frames and
  poster/still media paths regardless of `frame_cache`/`preloaded` eviction.
  `PRELOADED_CAP = 4`, `FRAME_CACHE_CAP = 3`; transition snapshots are
  reference-counted `Arc<Frame>`/`Arc<Decoded>` values.
- Player lifecycle is independent from transition lifecycle. The external player
  reflects the newest committed destination: it starts after the animated
  destination's transition completes, and stopping is deferred while any active
  transition still references that playing path. A newer video destination
  replaces the single per-output player; superseded requests never start one.
  `MpvpaperPlayer::stop` signals the child and hands reaping/kill escalation to
  its background thread instead of blocking the paint thread.

### Runtime GPU fallback

`Engine` stores `GraphicsInfo`. On a GPU render/presentation error it logs the
error, increments `gpu_fallbacks`, switches to `CpuRenderer`, detaches GPU
backend state, clears cached renderer frames, presents the latest accepted
destination on CPU, and records `fallback_reason`. DMA-BUF failure falls back
that output to `wl_shm` readback; explicit-sync setup failure falls back to
implicit DMA-BUF.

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
- `cover_fit(src, dst_w, dst_h)` crops centrally and resizes with Lanczos3 for
  upscale and Triangle for downscale (shared reference behavior).

## Transitions (`transition.rs`)

`Effect` values: `Slide`, `Fade`, `Cut` (alias `none`), `Zoom`, `Blur`, `Wipe`,
`Circle` (alias `circular`), `Split`. `Easing`: `Linear`, `EaseIn`, `EaseOut`
(default), `EaseInOut`. `direction_for(from, to)` derives forward/backward/flat
from workspace ids.

`Transition`:

- Owns shared input frames, geometry, direction and per-effect state.
- `prepare()` builds expensive resources (blur buffer, lookup tables) before the
  animation clock starts.
- `render(out, progress)` writes one frame; effects are an enum `match`, not a
  trait registry.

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

## Live Wayland backend (`live.rs`)

- Creates one `zwlr_layer_surface_v1` per output on the calling thread, with
  single-pixel buffer scale, background layer and `exclusive_zone = -1`.
- **Frame callbacks**: each output owns a callback sequence. Every commit asks
  for a `wl_surface.frame` callback before `commit`; `frame_ready` consumes the
  matching `Done` or falls back after 50 ms. Stale callbacks from after a
  reconfigure/heal are ignored by output id/sequence.
- **SHM path**: triple-buffered `wl_shm` slots; never reuses an unreleased
  buffer; `acquire_slot` returns backpressure immediately when full; release
  events mark slots free; retired surfaces/buffers are reaped after release.
- **DMA-BUF path**: negotiates formats/modifiers from `zwp_linux_dmabuf_v1`
  v4+ default feedback (preferred devices/tranches) or legacy v1–v3 events;
  triple-buffered exported slots; non-blocking `acquire_gpu_slot`; explicit
  sync release timelines checked with non-blocking ioctl.
- **Explicit sync**: `wp_linux_drm_syncobj_manager_v1` + DRM syncobj timeline on
  the render node reported by Vulkan; acquire/release points set per commit;
  falls back to implicit DMA-BUF if setup fails.
- Buffer imports are deadline-bounded; output/wl_surface resolution tolerates
  hotplug; fd creation is `FD_CLOEXEC`.

## Player and posters (`player.rs`)

- `Player` trait: `name`, `available`, `stop`, `play`, `is_running`.
- `MpvpaperPlayer` spawns `mpvpaper -o "<opts>" <monitor> <path>` per monitor;
  `stop` is asynchronous from the caller's perspective (SIGTERM, background
  reaper with SIGKILL escalation). `NullPlayer` is used when `mpvpaper` is
  absent and causes animated assignments to fail with `PlayerError::Missing`.
- `ensure_poster(cache_dir, video)` extracts a JPEG at `-ss 1` through `ffmpeg`
  (15 s timeout, process group), using a private temp file written via
  `/proc/self/fd` on Linux; returns cached path if present.
- `palette_source_for(path)` chooses `PaletteSource::Still` or
  `PosterNeeded`/`PosterPath`; GIFs are handled as animated media via the poster
  path for transitions/palette and the external player for playback.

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
- cache counts (`frame_cache_entries`, `preloaded_cache_entries`) and
  `prep_in_flight`;
- per output: active and pending counts, last received/activated/completed
  sequence, requested/presented workspace and wallpaper, presented sequence,
  frame callback readiness, `incomplete`, player path, active peak and active
  render target count;
- per active transition: sequence, output, source/destination workspace,
  wallpaper paths, start time, duration, progress, lifecycle state, effect,
  easing, direction, rendered/presented frame counts, last/max frame interval
  and request kind.

## Tests

- Unit tests in `src/tests.rs` cover mandatory scenarios A–H (4→3→4, rapid
  1..7 overlap, independent clocks, reverse preparation completion, repeated
  A/B/A/B/A final integrity, mixed media/player ownership, multi-monitor
  isolation, deterministic stress with backpressure) plus lifecycle, cache,
  player, persistence and fallback behavior.
- Integration tests: `tests/engine_graphics.rs`,
  `tests/gpu_correctness.rs`, `tests/fallback_selection.rs`.
- Examples: `graphics_bench`, `transition_bench`, `graphics_probe`,
  `live_gpu_smoke`.
- See [Testing](../testing.md).

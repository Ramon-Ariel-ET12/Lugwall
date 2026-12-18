# `wallflux-wallpaper`

The wallpaper engine: assignments, image decoding/cover-fit, transitions and
frame pacing, animated playback through `mpvpaper`, Hyprland workspace watching,
and presentation through CPU or GPU backends.

It does not know about palettes or templates. Painting happens on the thread that
created the Wayland objects; the application layer queues all work to it.

## Modules

| Module | Responsibility |
|---|---|
| `lib.rs` | Public engine: `Engine`, `SurfaceBackend`, `NullBackend`, `SetOutcome`, `EngineError`, bounded caches, paint loop and fallback logic. |
| `assign.rs` | Per-monitor assignment TOML persistence (`Assignments`), validation, atomic writes. |
| `decode.rs` | Still-image validation/load, size caps, `Decoded`, CPU `cover_fit` (Lanczos3 upscale, Triangle downscale). |
| `transition.rs` | `Effect`, `Easing`, `Direction`, `Transition` pixel work, `prepare`, `render`, effect name parsing, direction from workspace order. |
| `pacing.rs` | Private `FrameScheduler` for the 60 Hz nominal timeline (late slots skipped, exact final frame). |
| `render.rs` | Backend-neutral `FrameRenderer` trait, `CpuRenderer`, `Frame`, `GraphicsInfo`, `GraphicsCapabilities`, `RendererKind`. |
| `gpu_render.rs` | `GpuRenderer` adapter implementing `FrameRenderer` over `wallflux-gpu`. |
| `backend.rs` | Runtime selection: `select_graphics(preference)`, CPU/GPU/auto rules, `GraphicsRuntime`. |
| `live.rs` | Live Wayland layer-shell backend: outputs/surfaces, `wl_shm` slots, DMA-BUF slots, v4 DMA-BUF feedback and legacy modifiers, explicit DRM syncobj vs implicit sync, fd/graveyard lifetime management. |
| `player.rs` | `Player`/`MpvpaperPlayer`/`NullPlayer`, poster extraction (`ensure_poster`), animated palette source selection. |
| `watch.rs` | Hyprland event socket watcher and event parser (`Switch`), reconnect backoff, `settle()`. |
| `monitor.rs` | `hyprctl monitors -j` discovery and JSON parsing (`Monitor`). |
| `locks.rs` | Poison-tolerant `Mutex`/`RwLock` helpers. |

## Engine

Key types in `lib.rs`:

- `Engine::open(dir, poster_dir, player, backend)` loads assignments and prepares
  the runtime.
- `SurfaceBackend` trait: `name`, `available`, `show` (CPU bytes),
  `present_frame` (backend-native frame; live GPU backend overrides for DMA-BUF),
  `detach_gpu`.
- `NullBackend` records frames in memory; `available()` is false (degraded mode,
  tests).
- `SetOutcome { monitor, workspace, path, animated, palette_path }` is returned
  by `set_wallpaper`/`set_wallpapers_batch`. `palette_path` is the still path or
  the generated poster path for animated media.

### Caches and bounds

- `Bounded<V>` is an insertion-ordered capped cache keyed by monitor/path/size
  plus file content identity (length + mtime) so replacing an image in place
  invalidates cached pixels.
- Caps: `PRELOADED_CAP = 4` decoded images, `FRAME_CACHE_CAP = 3` cover-fitted
  frames, `POSTER_CAP = 2` video posters. `preload_all(threads)` warms decoded
  frames; `preload_threads = 0` means one per CPU.
- `malloc_trim` after a large Lanczos upscale releases temporary allocator
  retention.

### Painting and workspace switches

- `Engine::set_wallpaper(monitor, workspace, path)` validates, paints (still via
  `show_still` transition; animated via poster bridge + `player.play`), records
  `shown`/`shown_ws`, and persists the assignment.
- `Engine::set_wallpapers_batch` validates the monitor, performs one atomic
  `Assignments::set_many` for the slot set, and paints only the active workspace
  when present in the applied entries. In degraded mode no active workspace is
  known, so assignments persist without paint.
- `present_directed` begins a per-monitor paint token, checks pause/cancel tokens,
  handles video handoff (does not repaint a poster over an already-playing video;
  stops player when leaving to a still), marks `incomplete` when a transition is
  cut short/backpressured.
- `Engine::repaint_active(active, effect)`:
  - if `effect` is `None`, skips targets whose `shown` path/workspace already
    match and which are not `incomplete`;
  - if `Some(effect)`, paints unconditionally (used by post-switch re-asserts
    with `Effect::Cut` and by startup force paint;
  - paints using `effect.unwrap_or_else(|| self.effect())`, i.e. an event-driven
    pass uses the configured transition unless an explicit effect is passed.
- `shows(monitor, workspace)` checks current target to avoid duplicate events
  cancelling an animation already heading there.
- Cancellation: paint tokens are per monitor; `request_repaint()` bumps a global
  epoch for requests without a named output; `request_repaint_for(monitor)`
  cancels only one monitor's paint.
- Startup: pipeline enqueues `Job::StartupPaint`, which primes the palette and
  calls `repaint_active` with forced `Effect::Cut` so a fresh daemon paints the
  active mapping even though `shown` may be primed.

### Runtime GPU fallback

`Engine` stores `GraphicsInfo`. If a GPU render/presentation error occurs:

- engine logs the error, clears GPU frame caches and switches the renderer to
  `CpuRenderer`, updating `selected` to `cpu` and `fallback_reason`;
- DMA-BUF failure on an output falls back that output to `wl_shm` readback;
- explicit-sync setup failure falls back to implicit DMA-BUF instead of dropping
  the whole DMA-BUF path;
- allocation/unsupported-modifier failures do not abort the paint.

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
  of refusing to start. File name `wallflux.toml` is reserved/skipped.
- `set`, `set_many`, `replace_monitor` and `remove` persist atomically
  (exclusive sibling temp + rename) and roll back in-memory state if the write
  fails.

## Decoding and cover-fit (`decode.rs`)

- Limits: `MAX_ENCODED_BYTES = 64 MiB`, `MAX_PIXELS = 64,000,000`; dimensions
  are validated before decoding (decompression-bomb guard).
- `load` caches decoded BGRA/RGBA frames; `validate` checks existence/decodability
  without keeping pixels.
- Output frame layout is ARGB8888 little-endian (`B,G,R,A` in memory), matching
  `wl_shm` `WL_SHM_FORMAT_ARGB8888`.
- `cover_fit(src, dst_w, dst_h)` crops centrally and resizes with Lanczos3 for
  upscale and Triangle for downscale (shared reference behavior).

## Transitions and pacing

`Effect` values: `Slide`, `Fade`, `Cut` (alias `none`), `Zoom`, `Blur`, `Wipe`,
`Circle` (alias `circular`), `Split`. `Easing`: `Linear`, `EaseIn`, `EaseOut`
(default), `EaseInOut`. `direction_for(from, to)` derives forward/backward/flat
from workspace ids.

`Transition`:

- Owns shared input frames, geometry, direction, progress and per-effect state.
- `prepare()` builds expensive resources (blur buffer, lookup tables) before the
  animation clock starts.
- `render(out, progress)` writes one frame.
- Effects are an enum `match`, not a trait registry.

`pacing::FrameScheduler`:

- Materializes nominal 60 Hz deadlines for `duration_ms`.
- Derives progress from elapsed wall-clock time; skips overdue intermediate
  slots rather than stretching the timeline.
- Always schedules the exact incoming frame at progress 1.0.
- `duration_ms` is a timeline target; preparation and synchronous backend
  submission add wall-clock latency.

## Renderer abstraction and backend selection

`render.rs`:

- `FrameRenderer` exposes `kind()`, `graphics_info()`, `prepare_transition`,
  `render_transition`, `scale_cover`, etc. The CPU implementation is the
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
- **SHM path**: triple-buffered `wl_shm` slots; never reuses an unreleased
  buffer (drops with backpressure instead); tracks release via
  `wl_buffer.release`; dead/removed surfaces and buffers move to a graveyard
  reaped after release.
- **DMA-BUF path**: negotiates formats/modifiers from `zwp_linux_dmabuf_v1`
  v4+ default feedback (preferred devices/tranches) or legacy v1–v3 events;
  triple-buffered exported slots; slot retirement only after compositor
  release; slot tags keep their timeline session so points from a new session
  are never compared with old slots.
- **Explicit sync**: `wp_linux_drm_syncobj_manager_v1` + DRM syncobj timeline on
  the render node reported by Vulkan; acquire/release points set per commit;
  falls back to implicit DMA-BUF if setup fails.
- Buffer imports are deadline-bounded; output/wl_surface resolution tolerates
  hotplug; fd creation is `FD_CLOEXEC`.

## Player and posters (`player.rs`)

- `Player` trait: `available`, `is_running`, `play`, `stop`, `stop_all`.
- `MpvpaperPlayer` spawns `mpvpaper -o "<opts>" <monitor> <path>` per monitor;
  `NullPlayer` is used when `mpvpaper` is absent and causes animated assignments
  to fail with `PlayerError::Missing`.
- `ensure_poster(cache_dir, video)` extracts a JPEG at `-ss 1` through `ffmpeg`
  (15 s timeout, process group), using a private temp file written via
  `/proc/self/fd` on Linux; returns cached path if present.
- `palette_source_for(path)` chooses `PaletteSource::Still` or
  `PosterNeeded`/`PosterPath`; GIFs are decoded directly by the color engine,
  videos use the poster/first frame via ffmpeg.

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
- `settle()` reads `WALLFLUX_SETTLE_MS` (default 500 ms).
- `monitor::discover()` runs `hyprctl monitors -j` and parses name, size and
  `activeWorkspace.id`; `WALLFLUX_DEBUG` logs the command.

## Tests

- Unit tests inside modules cover parsing, assignments, pacing, transitions,
  watcher events and live slot bookkeeping.
- Integration tests: `tests/engine_graphics.rs`,
  `tests/gpu_correctness.rs`, `tests/fallback_selection.rs`.
- Examples: `graphics_bench`, `transition_bench`, `graphics_probe`,
  `live_gpu_smoke`.
- See [Testing](../testing.md).

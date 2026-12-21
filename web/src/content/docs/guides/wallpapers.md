---
title: Wallpapers
description: Assign, paint and preview wallpapers per monitor and workspace.
---

The wallpaper engine answers one question: *which image is on screen on this
output, and what does it look like*. It owns the layer-shell surfaces, decodes
and cover-fits still images, animates transitions, and follows workspace
switches through the compositor.

## Assignments

Every paint stores an assignment, one TOML file per monitor:

```toml
# ~/.config/lugwall/wallpapers/DP-1.toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/walls/forest.png"
```

```bash
lugwall set ~/walls/hero.jpg                 # default workspace 1, first monitor
lugwall set ~/walls/hero.jpg -m DP-1 -w 3    # a specific output and workspace
lugwall wallpaper get -m DP-1 -w 3
lugwall wallpaper list
```

A workspace with no assignment keeps whatever is already on screen. The daemon
does not guess another workspace's image, because that would flash the wrong
wallpaper during a compositor animation.

The assignment directory is `[wallpaper] dir`
(`$XDG_CONFIG_HOME/lugwall/wallpapers` by default). Writes are atomic.
Programmatic clients can update a whole monitor slot set in one operation with
the [`wallpaper.set_batch` IPC method](../../reference/ipc/#methods); the CLI
has no batch verb.

## What one `set` does

```text
paint the wallpaper
  → extract a palette
    → write palette.json
      → render every configured template
```

`lugwall set --wallpaper-only` stops after painting. `--only-if-missing` makes
the call a no-op for a workspace that already has an assignment, which is what a
seeding sweep needs.

:::caution
A second `set` is a second paint, including the transition. To refresh colors
after a workspace switch, run `lugwall palette generate`: it regenerates the
JSON and templates without painting again.
:::

## Previews

```bash
lugwall wallpaper preview ~/walls/other.jpg -m DP-1   # not persisted
lugwall wallpaper preview-clear -m DP-1               # restore the assignment
```

## Transitions

```toml
[wallpaper]
transition = "slide"   # slide | fade | zoom | blur | wipe | circle | split | none (alias: cut)
duration_ms = 600      # 50..2000
easing = "ease-in-out" # linear | ease-in | ease-out | ease-in-out
```

`transition` is the animation of every paint: an explicit `set`, a preview and a
workspace switch. `lugwall wallpaper transition [NAME]` prints or changes the
running daemon's transition; add `--easing CURVE` and/or `--duration-ms MS` to
change the progress curve or visible duration. Without options it prints all
three values. Changes are written back atomically to `config.toml` (preserving
comments and unrelated keys), so the configuration file and the running daemon
stay one source of truth across restarts.

The effects are:

- `slide`: moves the outgoing frame out while the new one enters. Direction
  follows workspace order.
- `fade`: crossfades old and new.
- `zoom`: slightly enlarges the outgoing frame around the centre while fading in
  the new one.
- `blur`: progressively blurs the outgoing frame (a coarse box blur prepared
  once per transition) and fades to the new one.
- `wipe`: reveals the new frame across a moving boundary from one edge.
  Direction follows workspace order.
- `circle`: reveals the new frame through a circle expanding from the centre.
- `split`: reveals the new frame through two moving sections from opposite
  sides; direction swaps the sides the two bands open from.
- `none` (alias `cut`): draws the new frame in one step, with no animation.

`easing` defaults to the symmetric cubic `ease-in-out`; `ease-in`, `ease-out`
(the cubic ease-out used by earlier releases) and `linear` are also available.

`duration_ms` defaults to `600` so every effect and curve stays perceptible
during normal workspace navigation. It controls the animation timeline, not a
hard end-to-end deadline:

- **Preparation:** effect setup (the blur buffer and lookup tables) runs before
  the animation clock starts and adds to total latency.
- **Animation:** progress follows elapsed wall-clock time against nominal 60 Hz
  sample deadlines. If rendering falls behind, overdue intermediate samples are
  skipped rather than stretching the timeline. The exact incoming frame is
  rendered at progress 1.0 at the final timeline point.
- **Completion:** the total time until the final backend call returns also
  includes synchronous rendering, backend submission and OS scheduling delays.
  A completed backend call is not proof of compositor presentation or vblank.

:::note
The compositor already animates a workspace switch. Lugwall animates that
switch once; the daemon's two post-switch re-asserts are forced cut repaints
(spaced by `settle / 2`) that correct a frame replaced by the compositor's
pre-switch snapshot. Duplicate event-driven repaints of a target already showing
are skipped.
:::

### Concurrent transitions

Every accepted workspace change starts its own transition as soon as its media
is ready. Workspace changes do not cancel earlier transitions, and a new
transition never restarts, resets or freezes the progress of one already
running. Transitions do not wait in a FIFO animation queue.

At most **10 transitions** are active globally by default. When a newly prepared
transition would exceed the limit, the oldest active transition is discarded and
the new one starts immediately; other active transitions keep their progress and
finish normally. A discarded transition releases its frames, render targets and
unreferenced playback state immediately. There is no unbounded transition queue.

Multiple active transitions for one monitor are composed deterministically:
the newest accepted destination is the opaque visible layer, older transitions
still advance independently but never overwrite a newer destination, and one
coherent frame is presented per available compositor frame callback. The final
workspace wallpaper and focused-monitor palette converge on the newest accepted
destination.

`status.runtime.counters` tracks `started_transitions`,
`completed_transitions`, `discarded_transitions`, `failed_transitions`,
`released_transitions` and `max_concurrent_transitions`; active transitions are
listed per output under `status.runtime.outputs.<output>.active_transitions`.

## Hardware acceleration

```toml
[graphics]
backend = "auto"   # auto | cpu | gpu
```

`LUGWALL_GRAPHICS_BACKEND` overrides the key. The packaged build includes the
GPU backend; a CPU-only build still renders every effect.

- `auto` uses the memory-efficient CPU renderer and writes frames through
  `wl_shm`. Loading a Vulkan driver costs roughly 30 MiB of shared library pages
  before any image is decoded, so Vulkan is an explicit opt-in.
- `cpu` behaves like `auto` on the renderer side and never loads Vulkan.
- `gpu` requires a hardware GPU. If initialization fails the daemon reports a
  clear error at startup instead of pretending to be accelerated. If the
  compositor lacks a shared DMA-BUF format, the GPU still renders and each
  frame is read back for `wl_shm` presentation; `graphics.presentation` says so.

The backend is selected at daemon startup. `lugwall reload` updates wallpaper,
palette and template settings but keeps the running renderer; restart the daemon
after changing `graphics.backend` or `[wallpaper] dir` (the assignments
directory is fixed when the engine opens).

### What runs on the GPU

- Cover-fit scaling: the same centre crop and filters as the CPU path
  (Lanczos3 for upscale, Triangle for downscale), done in two separable passes
  in VRAM.
- Every transition effect (`slide`, `fade`, `zoom`, `blur`, `wipe`, `circle`,
  `split`) and the one-time blur preparation, rendered from GPU textures into a
  GPU target.
- Presentation: when the compositor supports `zwp_linux_dmabuf_v1`, the rendered
  texture is copied into a triple-buffered DMA-BUF (exported with a DRM format
  modifier negotiated from the compositor's v4+ default DMA-BUF feedback and
  device tranches, or legacy format/modifier events) and attached to the
  existing layer-shell surface. Frames never return to CPU memory. The Vulkan
  physical device is matched to the compositor's preferred DRM devices when
  `VK_EXT_physical_device_drm` reports them, instead of blindly taking the first
  enumerated GPU.
- Synchronization: if `wp_linux_drm_syncobj_manager_v1` is advertised and a DRM
  syncobj timeline can be opened on the exact GPU render node reported by
  Vulkan, the client uses explicit acquire/release timeline points; otherwise
  (including if explicit-sync setup fails) it uses implicit DMA-BUF
  synchronization with `wl_buffer.release` slot tracking. Retired slots stay
  attached to the timeline session they were committed with and are reclaimed
  from that session's release points, even across surface resets.
- Image decoding and palette extraction remain on the CPU: decoding is the
  shared input stage and the palette work runs on a 160 px thumbnail, where a
  GPU transfer would cost more than the computation. Both backends therefore
  produce identical palettes.
- Cut paints present the incoming frame directly. Animated transitions render
  every frame into the work target (including the exact incoming frame at the end
  of the timeline) and then copy it into the DMA-BUF presentation buffer; there is
  no CPU readback, but each animated frame does one GPU-to-GPU copy per layer.

GPU output matches the CPU reference within rounding: scale and transition
frames differ by at most one 8-bit level in tests at up to 1080p (`max <= 1`,
mean absolute error below 0.5 on scaling and below 0.05 on transitions); endpoints
and circle masks are exact.

### Diagnostics and failures

`lugwall status --json` includes a `graphics` object:

```json
{
  "requested": "auto",
  "selected": "gpu",
  "api": "vulkan",
  "device": "AMD Radeon Graphics (RADV RENOIR)",
  "device_type": "integrated_gpu",
  "vendor_id": 4098,
  "device_id": 5688,
  "driver_version": "26.3.2",
  "presentation": "dmabuf (explicit sync)",
  "dmabuf": true,
  "explicit_sync": true,
  "capabilities": {
    "scaling": true, "transitions": true, "blur": true,
    "dmabuf_export": true, "explicit_sync": true
  },
  "fallback_reason": null
}
```

`presentation` is one of `dmabuf (explicit sync)`, `dmabuf (implicit sync)`,
`wl_shm`, `wl_shm (gpu readback)`, `headless`, or `headless (gpu readback)`.
The human-readable `lugwall status` prints `graphics: …` with the selected
renderer and presentation method.

If a GPU render fails after startup (for example device loss), the engine logs
the error, clears its cached GPU frames and repaints with the CPU renderer;
`graphics.selected` changes to `cpu` and `fallback_reason` records the error. If
DMA-BUF presentation fails on an output, that output falls back to `wl_shm`
readback and stays on it. If explicit-sync setup fails before any commit, the
connection retries implicit DMA-BUF instead of dropping the whole DMA-BUF path.
Allocation and unsupported-modifier failures never abort a paint.

### Requirements and troubleshooting

- A Vulkan loader (`libvulkan.so.1`) and a working hardware Vulkan driver
  (Mesa RADV/ANV or the vendor driver). Mesa's `llvmpipe`/`lavapipe` are rejected
  as software rasterizers.
- A wlroots compositor exposing `zwlr_layer_shell_v1`, optionally
  `zwp_linux_dmabuf_v1` (v4+ default DMA-BUF feedback preferred; legacy
  v1–v3 format/modifier events are also handled) for GPU DMA-BUF; servers with
  no common modifier fall back to the CPU backend in `auto` or to `wl_shm`
  readback in `gpu`. Explicit sync additionally needs `linux-drm-syncobj-v1`,
  DRM syncobj timeline support, and a matching DRM render node from
  `VK_EXT_physical_device_drm`.
- `graphics.backend = "gpu"` fails at startup when no hardware GPU is usable;
  use `auto` or `cpu` to keep running on CPU.
- If `status` shows `selected: "cpu"` and you requested `gpu`, read `fallback_reason`:
  common causes are a missing Vulkan driver, a software-only device, a
  compositor without `linux-dmabuf`, or no common DRM format modifier.
- Force the CPU path at any time with `LUGWALL_GRAPHICS_BACKEND=cpu`.

:::note
Measured on the development machine (Ryzen 5 5600G, Radeon Vega/RADV, Hyprland
0.57.2): cover-fit scaling is roughly 3.9–15.4× faster on GPU including source
upload, transitions range from ~1.9× for simple 4K slide/wipe/split up to ~10×
for zoom/blur, end-to-end paint is
~1.1×/1.6×/1.8× faster at 1080p/1440p/4K, and a dual 1440p+1080p switch is
~1.2× faster. Simple 1080p
slide/wipe/split frames are slightly slower per frame on GPU (about 0.7–0.9×)
because of submission/synchronisation overhead; `auto` is capability-based
(DMA-BUF availability), not a per-workload size heuristic, and `cpu` remains
available. The three benchmark examples are reproducible:

```bash
cargo run --release -p lugwall-wallpaper --features live,gpu --example graphics_bench
cargo run --release -p lugwall-wallpaper --example transition_bench
cargo run --release -p lugwall-colors --example palette_bench
```
:::

## Workspace switching

With Hyprland, the daemon watches
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` for
`focusedmon`, `workspace`, `moveworkspace`, `monitor*`, `createworkspace` and
`destroyworkspace` events, then repaints each monitor for its visible workspace.
`LUGWALL_SETTLE_MS` sets the settle window in milliseconds (default `500`); the
two post-switch re-assert passes are spaced by `settle / 2` (default 250 ms).
Monitor discovery runs `hyprctl monitors -j`, so `hyprctl` must be on `PATH`.

On another compositor, per-monitor and per-workspace assignments still work and
stay applied; only automatic following is lost. See
[Limitations](../../reference/limitations/).

## Animated wallpapers

GIF and video assignments are decoded natively by Lugwall through FFmpeg's
libraries; no external player process is started. A bounded decoder thread per
active `(monitor, path)` produces timestamped immutable frames, enters the same
concurrent transition compositor as stills, and loops when it reaches the end.
Animated media keeps decoding while an active transition references it as a
source or destination, and stops after release. The palette samples a natively
encoded poster frame (or the still image). `lugwall status --json` reports
`"player": "native"` and `runtime.outputs.<monitor>.playback_paths` /
`playback_frames_decoded/presented/dropped/errors`. Video audio is not played.

## Degraded mode

A build without the `live` feature, or a session without a supported compositor,
still stores assignments, probes/prepares media natively, generates palettes and
renders templates — nothing reaches the screen. `lugwall status` reports `degraded: true` and names the
wallpaper backend; the `graphics` block reports the selected renderer and
presentation method (for example `headless` or `headless (gpu readback)`).

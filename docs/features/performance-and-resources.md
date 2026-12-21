# Performance and resources

Lugwall is a long-lived per-user daemon, so idle memory, playback memory,
transition concurrency and resource release are product contracts rather than
best-effort optimizations.

## Memory targets

On the reference 1920×1080 Hyprland environment with `[graphics] backend =
"auto"` (CPU renderer and `wl_shm` presentation):

| State | Target |
|---|---:|
| Static wallpaper steady-state peak RSS | `< 10 MiB` (10,240 KiB) |
| Dynamic wallpaper steady-state playback peak RSS | `< 70 MiB` (71,680 KiB) |

RSS is read from `/proc/<pid>/status`. PSS, USS, CPU, thread count and available
GPU utilization/VRAM telemetry are reported separately. Wayland compositor
buffers shared with Lugwall are not daemon RSS.

Transient startup/initial loading and transition peaks are measured and reported
separately; they never replace steady-state values or hide averages. Dynamic
continuous playback is active decoding/rendering work, not idle. Idle means a
static wallpaper with no decoder, live frame, active transition or pending
preparation.

## Resource guarantees

- **Static idle:** no animation timers, no rendering loop, no decoder sessions,
  no live frames, no FFmpeg or Vulkan library mappings and no retained
  full-resolution frame cache. Released heap pages are returned once all
  outputs are idle.
- **No full-frame caches:** still images are decoded per request and released
  after use; completed layers retain metadata only.
- **Preparation:** media decoding runs asynchronously with bounded workers,
  bounded pending jobs and a bounded prepared-byte budget. Overflow is explicit
  backpressure, not an unbounded queue.
- **Playback:** each active `(monitor, path)` has at most one decoder session
  and at most one decoded frame in flight outside the decoder. Frames are
  acknowledged when consumed; stale frames are dropped rather than queued.
  Decoders and their libraries are released when the last reference ends.
- **Transitions:** at most 10 active transitions globally by default. Starting
  a new transition at the limit discards the oldest active one immediately,
  dropping its frames, render targets, renderer job and unreferenced playback
  state. There is no waiting animation queue and no unbounded intermediate
  buffer cache.
- **GPU:** `auto` deliberately selects the CPU renderer and `wl_shm` so a
  Vulkan driver is not loaded into a static idle daemon. Explicit `gpu` opts
  into Vulkan/DMA-BUF and does not meet the static budget because driver/LLVM
  pages remain mapped. Runtime GPU failures fall back to CPU and report the
  reason.
- **Configuration:** the daemon does not maintain a growing state database;
  configuration/assignment files are authoritative and derived state is bounded.

## Transition stress behavior

Rapid workspace switching can create more requests than the concurrency limit.
The guard discards the oldest active transition and starts the new one; other
active transitions keep their clocks and complete normally. The visible output
stays deterministic (newest accepted destination wins), discarded resources
are released in the same paint step, and the final workspace's wallpaper and
palette converge. `status.runtime.counters` reports active/started/completed/
discarded/released counts and peak concurrency; the production audit records
transition concurrency and discarded counts during a rapid mixed stress burst.

## Validation and reporting

The production audit runs the packaged-feature release binary against the real
user configuration and wallpapers, samples `/proc` and available GPU telemetry,
enforces both memory thresholds, reports all transient windows and writes only
the latest result into the delimited performance section of
[`README.md`](../README.md). See
[Validation and audit](validation-and-audit.md) and
[`scripts/audit/README.md`](../scripts/audit/README.md).

## Constraints and known limits

- Thresholds are validated on the reference Linux/Hyprland/`auto` configuration;
  other compositors, explicit GPU mode, multi-monitor and multiple simultaneous
  animated decoders can have higher peaks and are reported as measured rather
  than assumed compliant.
- GPU utilization and VRAM sampled from sysfs/vendor tools are host-wide and may
  include other desktop clients; unavailable telemetry is reported as
  unavailable, never zero.
- Detached daemon stderr after readiness is discarded (systemd captures logs);
  failures remain observable via status, events and `last_pipeline`.
- A malformed script or template cannot force unbounded memory, but slow hooks
  delay the next theme publication; hooks are bounded to 10 seconds.

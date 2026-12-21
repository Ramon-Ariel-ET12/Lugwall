# Performance and resources

Lugwall is a long-lived per-user daemon, so idle memory, playback memory,
transition compute and resource release are product contracts rather than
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
  after use; completed layers retain metadata only. The single active transition
  may reuse a fitted source/destination frame across consecutive requests while
  it is alive, and releases it with the transition.
- **Preparation:** media decoding runs asynchronously in a small bounded worker
  pool. Superseded preparation jobs are skipped rather than decoded, and only
  the newest pending request per output is retained; there is no unbounded job
  or transition queue.
- **Playback:** each active `(monitor, path)` has at most one decoder session
  and at most one decoded frame in flight outside the decoder. Frames are
  acknowledged when consumed; stale frames are dropped rather than queued.
  Decoders and their libraries are released when the last reference ends.
- **Transitions:** latest-request-wins keeps at most one active transition per
  output. A newer request discards an older active or pending transition
  immediately, dropping its frames, render targets and renderer job before the
  replacement starts. Only the current transition computes frames; there is no
  concurrent occluded-transition rendering or FIFO scheduler.
- **GPU:** `auto` deliberately selects the CPU renderer and `wl_shm` so a
  Vulkan driver is not loaded into a static idle daemon. Explicit `gpu` opts
  into Vulkan/DMA-BUF and does not meet the static budget because driver/LLVM
  pages remain mapped. Runtime GPU failures fall back to CPU and report the
  reason.
- **Configuration:** the daemon does not maintain a growing state database;
  configuration/assignment files are authoritative and derived state is bounded.

## Rapid switching behavior

Rapid workspace switching replaces the pending request and discards the current
transition on that output instead of computing several obsolete animations.
The newest request starts as soon as its media is ready, the final workspace’s
wallpaper and palette converge, and discarded transitions release their
resources immediately. Other outputs are independent.

`status.runtime.counters` reports active/started/completed/discarded/failed/
released counts and peak concurrency; the production audit records transition
max-active (at most one per output) and discarded counts during a rapid mixed
stress burst alongside CPU, RSS/PSS/USS and GPU telemetry.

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

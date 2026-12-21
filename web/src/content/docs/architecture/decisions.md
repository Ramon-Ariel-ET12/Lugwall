---
title: Design decisions
description: The constraints that shaped Lugwall's crate boundaries, data formats and daemon behaviour.
---

These are the decisions that explain the shape of the code. Each one lists the
reason and the consequence you will notice while using or changing Lugwall.

## Two engines that do not know each other

**Decision.** `lugwall-wallpaper` and `lugwall-colors` depend only on
`lugwall-core`. The `lugwall` application layer is the only crate that links
both.

**Why.** The color engine has no desktop knowledge: it extracts a palette and
renders text files. The wallpaper engine has no palette knowledge. Keeping the
edge out lets local commands use colors without a daemon or a compositor, and it
keeps a presentation bug from bending the color model.

**Consequence.** A feature that spans both engines (the wallpaper → palette →
templates chain) belongs in `lugwall`, not in either engine.

## Files are declared, never assumed

**Decision.** There are no built-in theme targets. A file is rendered only
because a `[templates.<name>]` entry exists, and the entry names both the source
and the destination.

**Why.** Lugwall knows how to render text for a palette; it does not know which
stylesheet a bar, terminal or compositor reads, or whether that program needs a
reload signal. A compiled-in table of GTK/KDE/Qt outputs would encode another
application's layout and go stale.

**Consequence.** An empty configuration writes nothing. `post_hook` is how a
program is told to re-read its colors, and the entry author decides it.

## Template errors are loud

**Decision.** Templates use MiniJinja with strict undefined values. An unknown
variable fails the entry with `template '<name>': undefined value`. The file
renderer and the string renderer (`lugwall palette render`) share the same
environment.

**Why.** A silently empty string produces a theme that looks broken with no
error. A typo must fail before it overwrites a working file.

**Consequence.** Theme publishing is transactional: all entries and
`palette.json` are rendered and staged first, and a parse/render/hook/publish
failure aborts the batch and rolls back already-replaced files.

## `palette.json` is the contract

**Decision.** The exported palette document is exactly the template context.
`Palette::from_json` reads it back, so templates can be regenerated without
reading the image again.

**Why.** One serialized document makes palette extraction, template rendering and
the daemon agree on what "the current palette" means. It can be inspected,
copied or edited.

**Consequence.** Changes to the document are user-visible API changes: role
names, base16 slots and their representations must be documented in
[Palette mapping](../../guides/palette/) and tested for round-trip.

## The CLI owns the daemon

**Decision.** `lugwall` is the command surface, including
`daemon run|restart|status|stop`, and it is the only executable. The daemon runs
as the same executable in a hidden `lugwall __daemon` mode that takes transport
options only and never a public command.

**Why.** One interface avoids two implementations of the same verb. A single
executable also removes a second binary to build, install and keep in sync,
while the hidden mode still makes the long-running process identifiable in `ps`,
`pgrep`, systemd and logs.

**Consequence.** `lugwall daemon run` (alias `start`) spawns the current
`lugwall` executable with `__daemon --foreground` and a readiness pipe, and
exits with the child's real startup outcome. Readiness is published after the
startup palette and paint, bounded at 10 seconds, so a client can start
immediately without repainting over the daemon. The user unit runs
`/usr/bin/lugwall __daemon --foreground` directly so systemd can supervise the
daemon process. Run one or the other, not both.

## Surfaces stay on their creating thread

**Decision.** The daemon owns one layer-shell surface per output, created and
painted on the same thread. Every paint is queued to that thread.

**Why.** Painting a Wayland surface from another thread does not reach the
screen. The workspace watcher and the pipeline worker therefore only signal; they
never paint directly.

**Consequence.** Shutdown cancels active helpers and waits up to 6 seconds for
the paint thread (covering the 5 s Vulkan fence timeout), then stops native
playback decoders and seals the event hub with the final `stopping` notice.

## Workspaces are sequential, transitions are concurrent

**Decision.** Each workspace event is captured at ingestion as an immutable
snapshot with a monotonic sequence id, output, captured workspace id and
preparation identity. Per output, activation follows event sequence order even
when asynchronous preparation finishes out of order. Once admitted, every
transition has immutable source/destination snapshots, its own elapsed clock and
an explicit `Created → Running → Completed → Released` lifecycle. Workspace
events are latest-request-wins: a newer workspace switch supersedes older
pending and running workspace transitions on that output (completing/releasing
them and dropping their resources), while explicit sets, previews, startup and
re-assert cuts remain independent. Up to 16 non-superseded transitions can run
concurrently on one output, subject to the active-frame byte budget (96 MiB;
four concurrent at 1080p, one at 4K), with up to 64 ordered pending requests and
a 24 MiB prepared-media budget.

**Why.** The reported failures came from coupling animation state to the newest
workspace request: rapid switches cancelled each other, a blocked paint thread
serialized unrelated work, and a late active-workspace query could replace the
identity of a `4 → 3 → 4` event burst. Ordered admission plus independent
lifecycles keeps the logical event order correct while letting animations
overlap. Preparation failures carry the original identity and never paint
another workspace's media.

**Consequence.** Every started transition reaches a terminal state. Multiple
animations advance every tick without waiting for one another; a full active set
or exhausted frame byte budget queues prepared requests in order and pending
overflow is an explicit counted overload error, not an unbounded queue.
Preparation uses a bounded worker pool; probing, first-frame decode and native
poster generation never run on the paint thread, and pending preparation jobs are
scheduled within the media byte budget. The daemon has a dedicated paint thread and a separate theme-sync thread
so palette/template work cannot stall animation, and the watcher submits events
directly to the engine. Post-switch cut re-asserts are deferred until the output
has no active animation.

## One output compositor with immutable opaque layers

**Decision.** A monitor has one physical presentation surface and one compositor.
Every transition owns private render state and immutable `Arc<Frame>` source and
destination snapshots. Layers are ordered by sequence id; because all current
effects produce full-screen opaque frames, the highest-sequence layer is the
visible composed frame and exactly one coherent frame is presented per output
per available compositor callback. A newer transition captures the immutable
destination snapshot of the previously activated transition (or seeded image) as
its source snapshot. `completed_top` records the newest completed destination,
so a late older completion cannot overwrite a newer final wallpaper. Every due
transition renders its own frames independently into a private target,
including occluded layers; the highest-sequence frame is selected for
composition, occluded frames are counted separately, and each transition still
generates its terminal frame before release.

**Why.** Letting many transitions each submit fullscreen frames to the same
surface would race on buffers and let an older final frame win. Opaque top-wins
composition is deterministic, requires no per-tick multi-pass blending for the
current effect set, and preserves visual continuity through the captured source
snapshot. Reference-counted frames and a private scratch target per transition
keep GPU/CPU resources alive for the transition lifecycle without aliasing.

**Consequence.** Duration remains a timeline target, not a guarantee of physical
presentation. Final frames are retried on backpressure until accepted or a 5 s
stall bound fails the transition; backpressure never stops independent clocks
or frame generation. `FrameRenderer::clone_frame`/private targets are the only
snapshot mechanisms; shared mutable targets are not allowed. Diagnostics
(`status.runtime`) identify per-output and per-transition progress, lifecycle,
rendered/composited/occluded/presented frame counts, terminal-frame state and
frame intervals.

## Memory is bounded by bytes and lifecycle

**Decision.** Full-resolution decoded frames are never cached between requests:
the `preloaded`/`frame_cache` caches are gone, completed snapshots retain
metadata only, stills decode through the `image` crate without FFmpeg, and
animated media keeps a small ≤160 px palette thumbnail in the palette chain while
the full poster remains the pixel fallback. Active transitions reserve frames
against `MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 96 MiB` (destination frame, private
targets and blur intermediates) and reuse one full-resolution target after each
presentation; pending preparation holds at most
`MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 24 MiB`. The CPU resampler is a
streaming row pass with one output allocation instead of a full-size float
intermediate. FFmpeg is never linked into the executable: the C shim `dlopen`s
it on first native decode, MP4/MOV/M4V use Lugwall's own sample-table demuxer
(`mp4_demux.c`), other containers load `libavformat` lazily, and libraries are
unloaded when the last decoder closes. Playback uses a paced rendezvous channel
plus a frame-consumed acknowledgement so at most one decoded BGRA frame is live
outside the decoder; decoders keep running while an active transition source or
 destination references their path (so transitions animate from live media) and
stop as soon as the last reference releases. Stopped workers are joined by a
bounded reaper thread, duplicate `(monitor, path)` sessions are prevented, and
terminal transitions occluded before presentation release immediately instead
of retaining their frame budgets. The daemon bounds glibc to one arena and pins
`M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` to 256 KiB so freed full-frame buffers are
unmapped instead of retained by per-worker arenas; after the last FFmpeg decoder
closes the shim drops clean file-backed pages of NODELETE companion libraries
(such as libstdc++/libglib) and trims idle heap, without hiding mappings from
PSS/USS accounting. The release binary uses size optimisation (`opt-level = "s"`,
fat LTO, `panic = "abort"`).

**Why.** Count-only limits multiplied by 4K frames, unconditional full-frame
caching, FFmpeg libraries linked at startup, default Vulkan driver pages,
per-frame queue retention, dynamic glibc mmap thresholds and per-transition
target sets produced hundreds of megabytes of resident memory during ordinary
switching, previews and playback. Static-only daemons also paid for FFmpeg and
Vulkan even when no animated wallpaper or transition was active.

**Consequence.** Measured budgets are met on Hyprland/RADV: a fresh auto/CPU
static daemon settles at ≈6.5–7.1 MiB RSS (peak ≈22 MiB during the initial
decode); after visiting animated playback, returning to static and idling it
settles at ≈7.7–9.1 MiB RSS with PSS/USS ≈5–6.3 MiB (target < 10 MiB).
Continuous 1080p MP4 playback stays at ≈55–63 MiB RSS (target < 70 MiB), with
FFmpeg libraries unloaded after the last decoder stops. A rapid burst spanning
several distinct animated paths can temporarily peak while their decoder and
transition references coexist, then returns below 10 MiB once the references
release; newer workspace events also supersede obsolete workspace transitions so
they stop consuming CPU/GPU promptly. At 1080p up to four non-superseded
transitions can animate simultaneously; at 4K the budgets admit one at a time
while queued requests remain ordered and every started transition still
completes or is explicitly superseded. The GPU fallback path clears all reachable GPU frames and
presentation state before switching to CPU, and `status.runtime` exposes byte,
per-session playback and per-transition timing diagnostics. `live/` bounds
retired and graveyard buffer pools, restores a slot on a failed SHM write, and
keeps at most one frame callback outstanding per output.

## Frame callbacks belong to outputs, not transitions

**Decision.** The live Wayland backend owns per-output `wl_surface.frame`
callbacks (tagged with output id, callback sequence and generation). Every
commit requests a callback before `commit`; the output opens for its next frame
when the matching `Done` arrives or after a 50 ms fallback. SHM/DMA-BUF slot
acquisition is non-blocking and reports backpressure; the scheduler retries at an
explicit 2 ms deadline without sleeping or polling inside the paint path. Media
lifecycle is reference-driven: one bounded native decoder session exists per
animated `(output, path)` referenced by an active transition source, active
transition destination or the completed top layer; unreferenced sessions stop
and retire workers off the paint thread.

**Why.** A transition must not own or replace callback state: losing or
attributing a callback across transition churn was a freeze source, and blocking
on a full slot ring blocked every active transition on that output. Tying
playback directly to a completed destination prematurely stopped decoders still
needed by an outgoing video transition and started stale decoders for superseded
requests.

**Consequence.** A missed callback or busy slot cannot permanently freeze all
animations; other outputs continue advancing. GPU/CPU frames remain immutable
reference-counted snapshots with per-transition targets and deferred removal
once no presentation or snapshot references them. Live video frames update the
active transition source/destination snapshots without restarting clocks; a lagging
decoder keeps the last valid frame visible and drops late frames with counters.
GPU failures still fall back to CPU and record `fallback_reason`.

## Native multimedia inside the wallpaper engine

**Decision.** GIF and video wallpapers are decoded natively through FFmpeg's
`libavformat`/`libavcodec`/`libavutil`/`libswscale` C libraries, wrapped by a
small C shim in `crates/lugwall-wallpaper/src/media` and opened with `dlopen`
only when native media is needed. MP4/MOV/M4V are indexed by a native ISO BMFF
sample-table demuxer (`mp4_demux.c`) without `libavformat`; other containers use
lazily loaded `libavformat` as a fallback. The wallpaper engine owns media
probe/first frame, native JPEG poster and palette-thumbnail generation, paced
decoder worker threads, timestamped immutable BGRA frames and looping. No
`mpvpaper` or other external player process is spawned; the paint thread only
schedules frames.

**Why.** Delegating animation to a separate compositor-level player separated
the wallpaper from Lugwall's transitions: the old video could stop during a
switch, the poster and palette depended on an external `ffmpeg` command, and
playback state did not belong to the engine's resource lifecycle. Native decoding
lets GIF/video frames enter the same concurrent transition compositor as stills,
keeps media alive while a transition references it, and makes diagnostics
report decoded/presented/dropped frames and decoder errors.

**Consequence.** Builds require `pkg-config` and FFmpeg development headers;
no FFmpeg library is linked into the executable, and libraries are unloaded when
the last decoder closes. The FFmpeg ABI is isolated behind `ffmpeg_shim.c` with
opaque handles and packed BGRA output. Each session paces decoding to its media
timeline, sends through a rendezvous `sync_channel(0)`, waits for a
`frame_consumed` acknowledgement and keeps running while active transitions
reference its path, stopping once the last reference releases, keeping one
decoded BGRA frame live at a time. Decoder and presentation errors stay visible
in logs and diagnostics; stopped workers are joined by a bounded reaper thread.
Frames that arrive late are dropped rather than delaying animation clocks.
`status.player` reports `native`; only video frames are played (no audio),
transitions use the configured effect for animated media too, and direct
`lugwall palette generate` video sampling keeps its optional `ffmpeg` CLI path.

## Transitions render, the engine schedules

**Decision.** The shared render contract (`Effect`, `Easing`, `Direction`,
`TransitionSpec`) lives once in `lugwall-core::render`. `lugwall-cpu::Transition`
owns CPU per-effect pixel work and shared frame inputs; `Engine` owns ordered
admission, independent elapsed-time clocks, lifecycle completion/release,
composition selection, backpressure retries and backend presentation. Effects
remain enum variants resolved with a `match`, and `Transition::prepare` runs
effect-specific setup before the clock starts. FrameTransition::render receives
the current immutable source/destination frames every tick so live media
updates do not restart a transition.

**Why.** Adding an effect should not duplicate admission, pacing, composition or
Wayland behaviour. Keeping clocks independent of frame count means an occluded or
backpressured transition still finishes on its own timeline.

**Consequence.** The old single-paint cancellation model and paint-generation
epochs are gone. `pacing::FrameScheduler` remains a pure 60 Hz timing helper for
tests/metrics, while live progress is computed from elapsed wall time;
duplicates are limited to consecutive identical workspace events for the same
output, and `duration_ms` is not an end-to-end display guarantee.

## Graphics backends share one pipeline

**Decision.** Rendering is split into a backend-neutral `FrameRenderer` trait
implemented by a CPU adapter over the `lugwall-cpu` crate and an optional GPU
adapter over `lugwall-gpu`, selected at daemon startup by `[graphics] backend`.
The `live` feature (Wayland layer-shell) and the `gpu` feature (Vulkan) are
independent; packaged builds enable `live,gpu`, while `live` alone presents CPU
frames through `wl_shm`. The GPU path uses direct Vulkan via `ash` (dynamically
loaded at runtime) with headless rendering and `linux-dmabuf` presentation; it
does not use `wgpu`, EGL or a swapchain.

**Why.** Loading a Vulkan driver (RADV/LLVM) maps roughly 30 MiB of shared
library pages before any image is decoded, which cannot satisfy the static
memory budget; CPU `wl_shm` presentation is the memory-bounded default. The
wayland GPU path still avoids GPU → CPU → GPU round trips when explicitly
requested, so the renderer stays coupled to presentation only for `gpu`: it
requires a negotiated DMA-BUF format modifier. `wgpu` could not export/import
external memory at the project's Rust 1.88 MSRV when this was implemented, and a
swapchain would hide modifier negotiation and explicit-sync control. Direct
Vulkan via `ash` needs no build-time system library (it loads `libvulkan.so.1`
dynamically and fails clearly when absent), exposes DRM format modifiers and
explicit sync, and keeps a small dependency footprint. All `unsafe` Vulkan calls are confined to
`lugwall-gpu/src/vk/`; the DRM syncobj ioctls for explicit presentation live in
`crates/lugwall-wallpaper/src/live/sync.rs`. Decoding and palette extraction stay on CPU: the
palette works on a 160 px thumbnail where a transfer costs more than the compute,
and decoding is the shared input stage.

**Consequence.** CPU and GPU use the same effect/easing/direction types from
`lugwall-core` and produce the same logical frames; correctness tests pin scaling
and transition tolerances (at most one 8-bit level difference for resampling and
float effects, exact endpoints, identical palettes because palette extraction is
shared CPU code). `lugwall-cpu` owns the reference effect tests and cover-fit
implementation. A GPU render failure switches the engine to CPU at runtime, a
DMA-BUF failure falls back to `wl_shm` readback per output, and
`graphics.backend` changes require a daemon restart (`daemon.reload` keeps the
active renderer). Diagnostics are additive on `status.graphics`; existing status
fields are unchanged. The benchmark examples (`graphics_bench`, `palette_bench`,
`transition_bench`) and documented tolerances support the performance claims;
`auto` deliberately selects the memory-bounded CPU renderer while `gpu` is an
explicit opt-in, and users can force `cpu` or `gpu`.

## Publishing is serialised

**Decision.** The worker, the startup pass and `theme set` share one publish
lock. Every chain gets a monotonic `seq` that is persisted with the last summary
and carried by events.

**Why.** `palette.json`, the rendered files and the daemon's in-memory palette
must never describe different wallpapers. Clients need to order notifications
across a daemon restart.

**Consequence.** A slow hook delays the next chain, and two processes (the
daemon plus a local `palette generate`) can still race because the lock cannot
cover another process. See [Limitations](../../reference/limitations/).

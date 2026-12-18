---
title: Design decisions
description: The constraints that shaped Wallflux's crate boundaries, data formats and daemon behaviour.
---

These are the decisions that explain the shape of the code. Each one lists the
reason and the consequence you will notice while using or changing Wallflux.

## Two engines that do not know each other

**Decision.** `wallflux-wallpaper` and `wallflux-colors` depend only on
`wallflux-core`. The `wallflux` application layer is the only crate that links
both.

**Why.** The color engine has no desktop knowledge: it extracts a palette and
renders text files. The wallpaper engine has no palette knowledge. Keeping the
edge out lets local commands use colors without a daemon or a compositor, and it
keeps a presentation bug from bending the color model.

**Consequence.** A feature that spans both engines (the wallpaper → palette →
templates chain) belongs in `wallflux`, not in either engine.

## Files are declared, never assumed

**Decision.** There are no built-in theme targets. A file is rendered only
because a `[templates.<name>]` entry exists, and the entry names both the source
and the destination.

**Why.** Wallflux knows how to render text for a palette; it does not know which
stylesheet a bar, terminal or compositor reads, or whether that program needs a
reload signal. A compiled-in table of GTK/KDE/Qt outputs would encode another
application's layout and go stale.

**Consequence.** An empty configuration writes nothing. `post_hook` is how a
program is told to re-read its colors, and the entry author decides it.

## Template errors are loud

**Decision.** Templates use MiniJinja with strict undefined values. An unknown
variable fails the entry with `template '<name>': undefined value`. The file
renderer and the string renderer (`wallflux palette render`) share the same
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

**Decision.** `wallflux` is the command surface, including
`daemon run|restart|status|stop`, and it is the only executable. The daemon runs
as the same executable in a hidden `wallflux __daemon` mode that takes transport
options only and never a public command.

**Why.** One interface avoids two implementations of the same verb. A single
executable also removes a second binary to build, install and keep in sync,
while the hidden mode still makes the long-running process identifiable in `ps`,
`pgrep`, systemd and logs.

**Consequence.** `wallflux daemon run` (alias `start`) spawns the current
`wallflux` executable with `__daemon --foreground` and a readiness pipe, and
exits with the child's real startup outcome. Readiness is published after the
startup palette and paint, bounded at 10 seconds, so a client can start
immediately without repainting over the daemon. The user unit runs
`/usr/bin/wallflux __daemon --foreground` directly so systemd can supervise the
daemon process. Run one or the other, not both.

## Surfaces stay on their creating thread

**Decision.** The daemon owns one layer-shell surface per output, created and
painted on the same thread. Every paint is queued to that thread.

**Why.** Painting a Wayland surface from another thread does not reach the
screen. The workspace watcher and the pipeline worker therefore only signal; they
never paint directly.

**Consequence.** Shutdown cancels active helpers and waits up to 6 seconds for
the paint thread (covering the 5 s Vulkan fence timeout), then stops external
players and seals the event hub with the final `stopping` notice.

## One animation per workspace switch

**Decision.** A switch animates once, with the configured
`[wallpaper] transition`. The daemon's two post-switch re-asserts are forced cuts
(spaced by `settle / 2`); duplicate event-driven repaints of a target already
showing are skipped.

**Why.** The compositor already animates the switch. A second full paint replays
the transition after the workspace has changed, which reads as an extra slide.
The re-asserts exist to correct a frame the compositor replaced with its
pre-switch snapshot; they must not animate.

**Consequence.** Clients that want fresh colors after a switch must call
`wallflux palette generate`, not `wallflux set`. A transition cut short by a new
request marks the monitor incomplete so the next repaint cannot skip it.

## Transitions render, the engine animates

**Decision.** `transition::Transition` owns per-effect pixel work and the shared
frame inputs, geometry, direction, progress and easing. `Engine` owns the
animation loop: scheduling, cancellation, previous-frame selection, backend
presentation and the final frame. Effects are enum variants rendered by a
`match`, not a trait hierarchy or registry. Expensive effect setup (`blur`,
`zoom`, `circle` tables and buffers) runs in `Transition::prepare` before the
clock starts.

**Why.** A new effect should add a renderer and tests without duplicating the
loop, frame pacing, cancellation or Wayland interaction. The same separation
keeps effect-specific work out of engine state.

**Consequence.** The private `pacing::FrameScheduler` is a pure function of
elapsed time: nominal 60 Hz deadlines, progress from `elapsed / duration_ms`,
overdue samples skipped instead of rendered stale, and an exact final frame
scheduled at `duration_ms`. Timing is staged: `Transition::prepare` runs before
the animation clock, and each rendered frame's synchronous render and
`SurfaceBackend::show` call delay that frame and the final completion. Thus
`duration_ms` is a timeline target, not an end-to-end or physical-display
guarantee; a completed backend call is not proof of compositor presentation.
Cancellation is checked before preparation, after preparation and before every
frame; a superseded paint never submits a stale first frame, keeps
`last_frame` on the previously submitted frame and leaves the monitor marked
incomplete. Paint cancellation is tracked per monitor, plus a global epoch for
requests that name no output; a paint on one monitor no longer cuts another
monitor's running transition short.

## Graphics backends share one pipeline

**Decision.** Rendering is split into a backend-neutral `FrameRenderer` trait
with two implementations: the CPU reference renderer in `wallflux-wallpaper` and
an optional GPU renderer in the new `wallflux-gpu` crate, selected at daemon
startup by `[graphics] backend`. The GPU path uses direct Vulkan via `ash`
(dynamically loaded at runtime) with headless rendering and `linux-dmabuf`
presentation; it does not use `wgpu`, EGL or a swapchain.

**Why.** The wayland path must avoid GPU → CPU → GPU round trips, so the renderer
cannot be independent from presentation: `auto` only selects the GPU when a
DMA-BUF format modifier can be negotiated with the compositor, otherwise CPU is
faster overall. `wgpu` could not export/import external memory at the project's
Rust 1.88 MSRV when this was implemented, and a swapchain would hide modifier
negotiation and explicit-sync control. Direct Vulkan via `ash` needs no build-time
system library (it loads `libvulkan.so.1` dynamically and falls back to CPU when
absent), exposes DRM format modifiers and explicit sync, and keeps a small
dependency footprint. All `unsafe` Vulkan calls are confined to
`wallflux-gpu/src/vk.rs`; the DRM syncobj ioctls for explicit presentation live in
one small module in `live.rs`. Decoding and palette extraction stay on CPU: the
palette works on a 160 px thumbnail where a transfer costs more than the compute,
and decoding is the shared input stage.

**Consequence.** CPU and GPU produce the same logical frames; correctness tests
pin scaling and transition tolerances (at most one 8-bit level difference for
resampling and float effects, exact endpoints, identical palettes because palette
extraction is shared CPU code). A GPU render failure switches the engine to CPU
at runtime, a DMA-BUF failure falls back to `wl_shm` readback per output, and
`graphics.backend` changes require a daemon restart (`daemon.reload` keeps the
active renderer). Diagnostics are additive on `status.graphics`; existing status
fields are unchanged. The benchmark examples (`graphics_bench`, `palette_bench`,
`transition_bench`) and documented tolerances support the performance claims;
`auto` selection is capability-based (DMA-BUF availability) rather than a
per-workload size heuristic, and users can force `cpu` or `gpu`.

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

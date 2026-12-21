# Invariants

These are behavioral and safety invariants enforced by the current code and
tests. Treat them as review checklist items when changing the implementation.

## Thread and surface affinity

- `Engine` surfaces, SHM slots, DMA-BUF slots, frame callbacks and `wl_surface`
  commits happen on the dedicated paint thread that owns
  `Engine::step_presentations`. The workspace watcher, IPC threads and
  palette/theme worker never paint; they submit requests/notices.
- Native playback decoders are owned by `lugwall-wallpaper`; there is no
  external player process. Each active `(monitor, path)` session is a bounded
  decoder thread feeding timestamped immutable frames. Sessions are reconciled
  from all animated paths referenced by active transition sources/destinations
  and the completed top layer; stopping a monitor, removing an output or
  shutting down stops its decoders and reaps workers off the paint thread.
- `locks::lock/read/write` recover from poisoned locks intentionally; do not
  introduce `unwrap()` on a lock that a paint thread can hold.

## Workspace event identity and admission

- Every workspace event is captured at ingestion as an immutable snapshot with a
  monotonically increasing sequence id, output association, captured workspace
  id/label, event timestamp and resolved wallpaper path. A delayed global
  active-workspace query is never substituted for the captured workspace id.
- Events for the output are admitted in sequence order even when asynchronous
  media preparation completes out of order. Preparation results carry the
  sequence/output/path identity; a failed preparation is reported explicitly and
  keeps the previous display instead of guessing another workspace's image.
- Only consecutive duplicate events for the same output/workspace/path are
  coalesced (Hyprland emits `workspace` and `workspacev2` for one switch).
  `4 → 3 → 4` starts both the 3 and the final 4 transitions.
- Explicit `lugwall set` paints with the configured `[wallpaper] transition` and
  persists the assignment after validation/preparation succeeds. Workspace
  switches also use the configured transition; a workspace with no assignment
  keeps what is already on screen.
- A workspace switch triggers two forced `Effect::Cut` re-assert transitions
  after the settle interval to correct a frame replaced by the compositor's own
  animation. Re-asserts are deferred while any transition is active on the
  output, have newer sequence ids, and never cancel an older transition.
- `shown` is the target intent; `incomplete` marks a failed/backpressured final
  presentation so a later correction cannot skip it. A partial blend from an
  older transition is never treated as the final destination of a newer event.

## Concurrent transitions and composition

- Every started transition has immutable source/destination snapshots (path,
  workspace, animated flag, palette path, `Arc<Frame>`), its own clock,
  progress, render job/target and lifecycle
  `Created → Running → Completed → Released`. `Failed` is only for exceptional
  shutdown, output removal, unrecoverable renderer failure or a 5 s presentation
  stall; it is followed by `Released`.
- No new event may cancel, freeze, reset, restart, replace or overwrite a
  started transition. `Engine` has no latest-state-wins cancellation generation
  for active animations.
- Multiple transitions are active concurrently per output (cap 16 active, 64
  pending per output). A full active set leaves prepared requests queued in
  sequence order; pending overflow returns an explicit overload error and is
  counted, never an unbounded queue. Every started transition reaches a terminal
  state.
- Progress is elapsed-time based: `(now - started_at) / duration`. All active
  transitions advance every scheduler step, render each due frame into their
  own target and complete independently, even when visually occluded. A
  transition only releases after its progress-1.0 terminal frame was generated;
  occluded frames are counted in `occluded_frames` and are not presented. Only
  the highest-sequence layer is visible because every current effect renders a
  full-screen opaque frame; older layers cannot overwrite a newer destination.
  `completed_top` records the newest completed destination, and late older
  completions never replace it.
- A new transition's source snapshot is the immutable destination snapshot of
  the previously activated transition (or the seeded image), never a delayed
  global query or a partially presented composite frame. Its source workspace
  is that snapshot's workspace. Newer layers never mutate the snapshots of
  older transitions.
- `duration_ms` is a timeline target, not an end-to-end display guarantee.
- Re-asserts/startup use forced cuts; an event storm cannot replay an animation
  that is already heading to the same target.

## Frame pacing, backpressure and resources

- One paint thread owns presentation for all outputs; transitions never own
  frame callbacks. The live backend keeps per-output callback sequence state,
  requests `wl_surface.frame` before each commit, and falls back to 50 ms pacing
  when a callback is lost. Independent transition frames are rendered even when
  presentation is backpressured; one composed coherent frame per output is
  presented per tick.
- Buffer/GPU slot acquisition is non-blocking and returns `Backpressure` when
  all triple-buffered slots are busy; the scheduler retries at an explicit 2 ms
  retry deadline. It never sleeps/polls inside the paint path, never reuses an
  unreleased buffer, and never waits on an unavailable GPU slot/buffer. A
  backpressured final frame is retried until presented or the 5 s stall bound
  fails the transition; other outputs continue advancing.
- `Frame`/`FrameRenderer` snapshots are immutable `Arc` frames. Each transition
  owns its mutable render scratch target; recycling an old presented frame is
  allowed only when `Arc::try_unwrap` proves no transition/snapshot still holds
  it. GPU budget/limit errors fail explicitly and trigger CPU fallback; no
  texture is destroyed while referenced by an active transition.
- `disable_gpu` drops every reachable GPU frame, detaches CPU/GPU backends and
  records `fallback_reason`/`gpu_fallbacks`; GPU fallback presents the latest
  accepted destination on CPU rather than an older layer.
- Media lifecycle is separate from transition lifecycle: preparation/decoding
  runs in a bounded worker pool off the paint thread, active transitions retain
  only the immutable frames they need while rendering, and completed snapshots
  hold metadata rather than pixels. Animated paths stay registered in
  `playback_paths` while an active transition source/destination or the
  completed top layer references them; while any transition covers the layer
  the native decoder is suspended and its FFmpeg frame pool released, and it
  resumes only if that layer becomes top again. A newer event suspends an
  outgoing animated decoder before preparing the replacement, never stops or
  removes its ownership entry before the transition releases, and never opens a
  decoder for a queued request that never starts. Playback uses a paced
  rendezvous channel plus a frame-consumed acknowledgement; at most one decoded
  BGRA frame is live outside the decoder and late frames are dropped with
  counters instead of blocking clocks or growing memory. A decoder error never
  stops transition progress or clears the last valid frame.
- Shutdown/output removal are the only lifecycle cancellation exceptions: they
  move pending/active entries to `Failed`/`Released` explicit terminal states
  and stop their players.

## Palette and template contract

- `palette.json` is the template context and the contract between extraction,
  rendering and the daemon. `Palette::from_json` must accept what
  `Palette::to_json` writes.
- Undefined template variables are errors (`UndefinedBehavior::Strict`). A
  missing role or typo must fail rather than render an empty string.
  `render_string` (`lugwall palette render`) uses the same environment and
  filters as configured template rendering.
- Template entries are ordinary UTF-8 text files; the extension is not
  interpreted. Every configured entry is compiled into one MiniJinja
  environment so `{% include %}` works between entries.
- A template entry without `output_path` is an include-only partial and is never
  written. Entries are ordered by `index` then name.
- An entry name without `input_path` is a catalog key: only letters, digits and
  `_` are allowed. Lookup is exact `<name>` then the first sorted
  `<name>.<ext>`; order is explicit `input_path` (if present) → user dir →
  system dirs. A missing explicit `input_path` falls back to catalog lookup.
- An empty configuration writes no files: Lugwall has no built-in theme targets.
- Hooks run via `sh -c` only when rendered bytes changed, from the directory
  holding `config.toml`. `{{ image }}`/`{{ wallpaper }}` are shell-safe
  environment expansions (`$LUGWALL_IMAGE`/`$LUGWALL_WALLPAPER`), never raw
  shell source. Other untrusted values use the `shell_quote` filter.
- Hook timeout is 10 s with process-group kill, stdout is drained/discarded and
  stderr is capped at 64 KiB. `kill_active` stops running hooks on daemon
  shutdown.

## Transactional theme publishing

- Resolve, compile and render all entries in memory before writing anything.
- Stage changed outputs and extra outputs (including `palette.json`) in their
  destination directories, then publish in order with pre/post hooks.
- Any resolution, render, hook or publication failure aborts the batch, rolls
  back files already replaced and reports the failed component(s). External side
  effects of hooks that already ran cannot be rolled back.
- Unchanged outputs are not rewritten and their hooks do not run; `in_place`
  rewrites keep the inode, while normal writes use atomic rename. Symlinked
  destinations are written through instead of replacing the link.
- Stale transaction temp/backup files are swept after 60 s age.

## Engine independence and data ownership

- The wallpaper and color engines must not depend on each other; glue belongs in
  `crates/lugwall/src/app.rs` or the pipeline/CLI.
- Lugwall must not encode knowledge of specific desktop technologies (GTK,
  KDE, Qt, bars, terminals). Outputs are declared as `[templates.<name>]`
  entries; defaults live in configuration examples, not compiled tables.
- Configuration paths resolve relative to the `config.toml` directory (never
  the process CWD); `~` expands against `$HOME`.
- `[wallpaper] dir` is fixed when the daemon opens the engine; `daemon.reload`
  refuses a changed directory (`changing [wallpaper] dir requires a daemon
  restart`). The graphics backend is also selected at startup; `reload` keeps
  the running renderer and only updates `requested` diagnostics.

## Persistence, events and concurrency

- One palette is published at a time inside the daemon (`publish_lock`). The
  CLI can still race a running daemon because its lock cannot cover another
  process.
- State writes are atomic and serialized; corrupt state is moved to
  `.corrupt` and reset. Assignments are persisted only by the wallpaper engine.
- `seq` values are monotonic, persisted across restarts, and shared by all
  events of one operation. Batches are delivered to subscribers in sequence
  order. `engine.status_changed` is not sequenced.
- Event subscribers get bounded queues (256); a subscriber that stops reading is
  reaped, and writes time out. Connection and subscriber counts are capped
  (64/32).
- Startup is guarded by an exclusive lock and a liveness `ping`; a second
  daemon fails without touching the running instance's state. Socket file mode
  is `0600`, peer credentials must match the UID, and non-socket/symlink paths
  are refused.
- Shutdown stops native playback decoders before sealing the event hub with
  the final `stopping` notice; after sealing, no handler may emit events.

## Resource limits and graphics correctness

- Extraction limits: 64 MiB encoded input, 64,000,000 decoded pixels, 64 MiB
  video first-frame output, 15 s ffmpeg timeout; pixels with alpha < 128 are
  ignored. Full-resolution decoded frames are never cached between requests:
  stills decode through the `image` crate, animated media keeps only its small
  palette thumbnail in the palette chain, and completed wallpapers retain
  metadata rather than pixels.
- Active transition frames are admitted against a per-output byte budget
  (`MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 96 MiB`, including render targets and
  blur intermediates) in addition to the 16-transition count cap. Prepared
  pending requests are limited to `MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 24
  MiB`; later requests stay queued and are scheduled as earlier ones are
  admitted/released. At 1080p this permits four simultaneous transitions; at
  4K it permits one instead of 16 full-frame target sets. Non-blur transitions
  reuse one full-resolution target per active transition after presentation.
- Image decoding and palette extraction stay on CPU for both CPU and GPU
  renderers, so palettes are identical across backends. Animated wallpapers
  write a ≤160×160 PNG palette thumbnail next to the full poster so palette
  extraction never decodes a full frame while playback runs. Media preparation
  runs in a bounded worker pool (queue cap 128, two workers, bounded result
  channel) and never decodes synchronously on the paint thread; stills are
  decoded once through the `image` crate and animated media reuses a cached
  poster before falling back to a single native first frame.
- FFmpeg is loaded lazily with `dlopen` on first native decode and unloaded
  when the last decoder closes; no FFmpeg library is linked into the daemon.
  MP4/MOV/M4V are demuxed by `media/mp4_demux.c` (no `libavformat`); other
  containers fall back to lazily loaded `libavformat`. Playback uses one paced
  worker per path, a rendezvous channel, one decoded BGRA frame live at a time,
  and explicit frame-consumed acknowledgements. Native decoders are suspended
  while a transition covers their layer (including before preparing the next
  wallpaper), releasing FFmpeg frame pools; transitions render from the frozen
  poster/last frame and resume only if the layer becomes top again.
- The daemon configures glibc with `M_ARENA_MAX = 1` and a fixed 256 KiB
  `M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` (`daemon/process.rs`) so released
  full-frame buffers are unmapped instead of retained in thread arenas; this is
  allocator configuration, not a leak mask.
- GPU render failures fall back to CPU at runtime and record `fallback_reason`;
  DMA-BUF presentation failure falls back to `wl_shm` readback per output;
  failed explicit-sync setup retries implicit DMA-BUF.
- GPU DMA-BUF slots are retired only after compositor release; explicit timeline
  slots stay associated with the session they were committed on; retired and
  graveyard pools are bounded (`MAX_RETIRED_POOL_BYTES = 256 MiB`) and new pool
  creation is refused beyond the cap until releases arrive. A failed SHM write
  restores slot availability; at most one frame callback per output is
  outstanding (timeout pacing keeps committing without arming extra callbacks).
  Exported FDs are `FD_CLOEXEC` and checked. All Vulkan `unsafe` stays under
  `crates/lugwall-gpu/src/vk/`; device operations serialize through one mutex
  and wait for their fences, while the engine never holds per-output/transition
  state locks across renderer/backend calls.
- Runtime fallback clears every reachable `Frame::Gpu` from outputs and drops
  GPU presentation state before switching to CPU, and `status.runtime` exposes
  byte diagnostics for active frames, pending preparation and playback queues.
- CPU and GPU frames must remain within documented tolerances: at most one
  8-bit level difference on scaling/transitions, exact endpoints and circle
  masks, identical palettes.
- Runtime diagnostics (`status.runtime`) expose per-output sequence counters,
  active/pending counts, presented state, frame callback readiness, playing
  path, active playback paths plus decoded/presented/dropped/error playback
  counters, active render target counts and per-transition
  identity/progress/lifecycle; `LUGWALL_DEBUG` logs start/completion/failure
  events, not per-frame noise.
- Backend contract types (`Effect`, `Easing`, `Direction`, `TransitionSpec`) are
  defined once in `lugwall-core::render`; CPU (`lugwall-cpu`) and GPU
  (`lugwall-gpu`) implement pixels without redefining names or easing curves.
  New transition frames (`FrameTransition::render`) accept the current immutable
  source/destination frames so live video updates do not restart clocks.

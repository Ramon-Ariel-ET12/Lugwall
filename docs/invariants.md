# Invariants

These are behavioral and safety invariants enforced by the current code and
tests. Treat them as review checklist items when changing the implementation.

## Thread and surface affinity

- `Engine` surfaces, SHM slots, DMA-BUF slots and `wl_surface` commits happen on
  the thread that created the Wayland objects. The workspace watcher and IPC
  connection threads never paint; they enqueue work to the pipeline worker.
- External players (`mpvpaper`) are owned by the daemon; stopping a monitor or
  the daemon stops its children so no player is orphaned.
- `locks::lock/read/write` recover from poisoned locks intentionally; do not
  introduce `unwrap()` on a lock that a paint thread can hold.

## Workspace switching and paint semantics

- An explicit `wallflux set` paints once with the configured `[wallpaper]
  transition`.
- A workspace switch is one paint with the configured transition. The daemon
  then runs **two forced `Effect::Cut` re-assert passes**, spaced by
  `settle / 2` (250 ms with the default `WALLFLUX_SETTLE_MS = 500`), to correct
  a frame replaced by the compositor's own workspace animation.
- `Engine::repaint_active(active, None)` (event-driven) skips a target whose
  path and workspace already match `shown` and which is not marked `incomplete`.
  Passing `Some(effect)` forces the paint regardless; that is why the re-asserts
  are forced cuts.
- A transition cut short by a newer request marks that monitor `incomplete` so
  the next repaint cannot be skipped. `shows()` records the target before
  animating, preventing duplicate compositor events from aborting their own
  switch.
- Cancellation is tracked per monitor plus a global epoch for requests without a
  named output. A paint on one monitor must not cancel another monitor's
  transition. A superseded paint aborts before submitting a stale first frame,
  keeps `last_frame` on the previously submitted frame and leaves the monitor
  incomplete.
- A workspace with no assignment keeps whatever is already on screen; the daemon
  never guesses another workspace's image.

## Transitions and timing

- `Effect`, `Easing` and `Transition` live in `wallflux-wallpaper/src/transition.rs`.
  `Engine` owns the animation loop; effects own pixel work.
- `Transition::prepare` runs before the animation clock starts. Expensive setup
  (blur buffer, circle/zoom tables) is paid outside the timeline.
- `pacing::FrameScheduler` uses nominal 60 Hz deadlines, skips overdue samples
  instead of stretching the timeline, and schedules the exact incoming frame at
  progress `1.0` at `duration_ms`.
- `duration_ms` is a timeline target, not an end-to-end or compositor
  presentation guarantee. A completed backend call is not proof of display.
- Cancellation is checked before preparation, after preparation and before each
  frame.

## Palette and template contract

- `palette.json` is the template context and the contract between extraction,
  rendering and the daemon. `Palette::from_json` must accept what
  `Palette::to_json` writes.
- Undefined template variables are errors (`UndefinedBehavior::Strict`). A
  missing role or typo must fail rather than render an empty string.
  `render_string` (`wallflux palette render`) uses the same environment and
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
- An empty configuration writes no files: Wallflux has no built-in theme targets.
- Hooks run via `sh -c` only when rendered bytes changed, from the directory
  holding `config.toml`. `{{ image }}`/`{{ wallpaper }}` are shell-safe
  environment expansions (`$WALLFLUX_IMAGE`/`$WALLFLUX_WALLPAPER`), never raw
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
  `crates/wallflux/src/app.rs` or the pipeline/CLI.
- Wallflux must not encode knowledge of specific desktop technologies (GTK,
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
- Shutdown stops players before sealing the event hub with the final
  `stopping` notice; after sealing, no handler may emit events.

## Resource limits and graphics correctness

- Extraction limits: 64 MiB encoded input, 64,000,000 decoded pixels, 64 MiB
  video first-frame output, 15 s ffmpeg timeout; pixels with alpha < 128 are
  ignored. Decoded image/preload/frame/poster caches are bounded (`Bounded`).
- Image decoding and palette extraction stay on CPU for both CPU and GPU
  renderers, so palettes are identical across backends. The palette samples a
  ≤160×160 thumbnail.
- GPU render failures fall back to CPU at runtime and record `fallback_reason`;
  DMA-BUF presentation failure falls back to `wl_shm` readback per output;
  failed explicit-sync setup retries implicit DMA-BUF.
- GPU DMA-BUF slots are retired only after compositor release; explicit timeline
  slots stay associated with the session they were committed on; exported FDs
  are `FD_CLOEXEC` and checked. All Vulkan `unsafe` stays in
  `crates/wallflux-gpu/src/vk.rs`; device calls serialize through one mutex and
  wait for their fences.
- CPU and GPU frames must remain within documented tolerances: at most one
  8-bit level difference on scaling/transitions, exact endpoints and circle
  masks, identical palettes.

# Architecture

Lugwall is one executable, `lugwall`, built from six crates: shared core and
render contract, CPU and optional GPU backends, two domain engines and the
application layer. The CLI process runs local work directly and spawns the same
executable in the hidden `lugwall __daemon` mode for work that must outlive a
command.

## Runtime chain

```text
lugwall set IMAGE
  └─ CLI (cli.rs) ── JSON-RPC ── daemon (daemon.rs)
                                   └─ Pipeline worker (pipeline.rs)
                                        ├─ Engine::set_wallpaper (wallpaper crate)
                                        │    paints layer surface / starts native media decoders
                                        │    returns SetOutcome { palette_path }
                                        ├─ app::generate (colors crate)
                                        │    palette.json context + cache
                                        └─ app::publish (theme transaction)
                                             palette.json + template outputs + hooks
                                   ├─ EventOperation: wallpaper/palette/theme changed
                                   └─ AppliedState update (state.json)
```

Local commands (`lugwall palette generate|show|render`,
`lugwall template list|render|init|restore`, `lugwall config get|path`) run in
the caller's process without a daemon or compositor.

## Crate boundaries

| Crate | Owns | Must not know |
|---|---|---|
| `lugwall-core` | `Config`, XDG path helpers, shared render types (`Effect`/`Easing`/`Direction`/`TransitionSpec`), media hints, cancellation flag | engines, Wayland, templates |
| `lugwall-cpu` | Cover-fit scaling and CPU transition pixel execution | Wayland, media decoding, palettes, config |
| `lugwall-colors` | `Rgb`, extraction, `Palette`, cache, template compilation/rendering/catalog/hooks | wallpapers, monitors, desktop applications |
| `lugwall-wallpaper` | Assignments, `Engine`, native FFmpeg decode/playback, cover-fit, transitions, pacing, watcher, live backend | palettes, templates |
| `lugwall-gpu` | Vulkan device/textures/transitions/DMA-BUF export | Wayland, media decoding, palettes, configuration |
| `lugwall` | Workflow glue, pipeline worker, daemon, IPC, state, CLI | low-level pixel/color algorithms |

The engines return plain values. `SetOutcome.palette_path` tells the application
layer which image the color engine should sample (the still file or the video
poster); `Palette` is serialized and passed to the template renderer.

## Threading model

### CLI process

Local commands are synchronous functions. Daemon commands open a short-lived
JSON-RPC connection (`ipc::Client`) with a 60 s reply timeout.

### Daemon process

- **IPC accept loop** (`ipc::Server::run`): binds the Unix socket and spawns one
  thread per connection (bounded at `MAX_CONNECTIONS = 64`).
- **Pipeline worker thread** (`pipeline.rs`): handles CLI/RPC jobs (`Set`,
  `SetBatch`, `Preview`, `Startup`, `ApplyCurrent`/`Reconcile`, reload/variant
  work), persists state, and runs palette/template chains. It submits paint
  requests to the engine and waits only for preparation/admission; it never
  drives transition frames.
- **Theme sync thread** (`pipeline.rs`): consumes the latest-wins `ThemeQueue`
  notice for the focused monitor's newest committed workspace and regenerates
  the palette/theme without blocking animation. Older pending notices are
  replaced by newer ones; a generation that became obsolete before publishing
  is discarded, and the global `palette.json` policy is the focused monitor's
  active wallpaper.
- **Paint thread** (`pipeline.rs`): the single presentation owner. It owns
  `Engine::step_presentations`, checks backend `frame_ready`, advances and
  renders every active transition independently (including occluded layers),
  presents at most one coherent composed frame per output per available
  compositor callback, and schedules deferred `Reassert` cuts once an output is
  idle. All Wayland surfaces, SHM/DMA-BUF slots and GPU renderer calls happen
  here; watcher/worker/IPC threads never paint.
- **Preparation workers** (`prep.rs`): a bounded pool of two workers decodes
  stills through the `image` crate, decodes a single native first frame for
  animated media when no cached poster exists, writes the full JPEG poster plus
  a ≤160 px palette thumbnail, and reports into a bounded result channel. Every
  result carries the sequence/output/path identity of its request; pending
  preparation work is admitted within byte budgets.
- **Native media decoders** (`media/`, `player.rs`): one paced worker thread
  per active `(monitor, path)` pair decodes GIF/video frames with lazily loaded
  FFmpeg/swscale. MP4/MOV/M4V use the native ISO BMFF demuxer; other containers
  load `libavformat` only on fallback. Frames are sent through a rendezvous
  channel and acknowledged when the engine consumes them, so at most one
  decoded BGRA frame is live outside the decoder; decoders keep running while
  an active transition references their path and stop once the last reference
  releases. A bounded reaper thread joins stopped workers; FFmpeg libraries are
  unloaded when the last decoder closes and idle heap is trimmed. No `mpvpaper`
  or external player process exists.
- **Workspace watcher thread** (`watch::watch`): reads the Hyprland event socket
  and enqueues `Switch` values in a bounded mailbox; reconnects with bounded
  backoff. It never forks `hyprctl` itself.
- **Workspace switch thread** (`pipeline.rs`): drains that mailbox, resolves the
  captured workspace id/output association (discovering monitors only for bare
  multi-monitor events), submits the engine request (which allocates the
  monotonic sequence atomically under `submit_lock`), and applies
  latest-request-wins cancellation to older pending/running workspace
  transitions on that output. A delayed global active-workspace query is never
  substituted for the captured workspace id.
- **Signal thread** (`daemon.rs`): SIGHUP calls `Daemon::reload`; SIGTERM/SIGINT
  run the orderly shutdown path.
- **Event hub dispatcher** (`ipc::EventHub`): serializes sequenced event batches
  and per-subscriber queues; subscribers are connection threads.

Locks in `lugwall-wallpaper/src/locks.rs` ignore poisoning (`unwrap_or_else`)
so one panicking paint does not wedge the daemon. `Pipeline` adds:

- `publish_lock`: serializes palette generation + JSON/template publication
  across the worker, startup pass, theme sync thread and `theme set`.
- `stopping`: checked by the worker, paint thread and theme thread before
  starting new work.

### Coalescing and ordering

The pipeline job queue is bounded (`JOB_QUEUE_CAP = 64`). Explicit queued RPC
jobs are drained into an ordered plan (`DRAIN_BATCH_MAX = 64`):

- a newer queued `Set` for the same `(monitor, workspace)` supersedes an older
  queued waiter (which receives `"superseded by a newer wallpaper request"`);
- queued previews are newest-per-monitor and superseded waiters get an error;
- workspace events are **not** queued through the worker: the watcher enqueues a
  `Switch` on a bounded mailbox and the dedicated switch thread resolves and
  submits `WorkspaceEvent { output_id, workspace_id, workspace, received_at }`
  to the async engine; the engine assigns the sequence id atomically with
  pending insertion (no stale-sequence race between submitters);
- only consecutive duplicate events for the same output/workspace/path are
  dropped (Hyprland emits both `workspace` and `workspacev2` for one switch);
- workspace events are latest-request-wins: submitting a newer workspace request
  removes older pending workspace requests and releases older pending/active
  workspace transitions on that output as completed/released, so no obsolete
  workspace animation keeps consuming CPU/GPU. Explicit `Set`, `Preview`,
  `Startup` and `Reassert` requests keep their independent lifecycles. The
  general per-output caps (16 active, 64 pending, frame/preparation byte
  budgets) still bound all work.

Each worker operation allocates an `EventOperation` sequence (`seq`) when it
starts. Events belonging to one operation share that sequence; the hub
dispatcher delivers batches in sequence order. Persisted `last_pipeline.seq`
keeps the counter monotonic across restarts. Workspace transitions reach the
theme thread through the engine's `WallpaperCommitted` event for the newest
visible sequence, so an older transition completing late cannot reorder
palette/theme updates.

## Data ownership

| Data | Owner | Path / storage |
|---|---|---|
| Assignments (`[workspaces]` TOML per monitor) | `lugwall-wallpaper::assign::Assignments` | `$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml` |
| Exported palette document | `lugwall-colors::Palette::export` / template publish | `$XDG_CACHE_HOME/lugwall/palette.json` |
| Palette cache entries | `lugwall-colors::PaletteCache` | `$XDG_CACHE_HOME/lugwall/palette/<digest>.json` |
| Video/GIF poster frames and palette thumbnails | `lugwall-wallpaper::media::{write_poster, write_palette_thumb}` / `player::ensure_poster` | `$XDG_CACHE_HOME/lugwall/posters/` |
| Durable applied state | `lugwall::state::AppliedState` | `$XDG_CACHE_HOME/lugwall/state.json` |
| User template copies | `lugwall_colors::template::Catalog` | configurable, default `$XDG_CONFIG_HOME/lugwall/templates/` |
| System default templates | package install | `$XDG_DATA_DIRS`/lugwall/templates (default `/usr/share/lugwall/templates/`) |
| Rendered outputs | `[templates.<name>]` entries | `output_path` in `config.toml` |

State deliberately does **not** store assignments: the wallpaper engine owns
them, so there is no second copy to drift. Corrupt state is moved to
`state.corrupt` and reset to defaults rather than preventing startup.

## Feature flags and degradation

- `lugwall-wallpaper` has optional `live` (Wayland layer-shell) and `gpu`
  (Vulkan) features.
- `lugwall` has independent `live` (enables `lugwall-wallpaper/live`, CPU or
  `gpu` renderer may be selected) and `gpu` (Vulkan renderer/readback without a
  live compositor connection).
- Packaged builds use `--features live,gpu`; a `--features live` build runs CPU
  rendering and `wl_shm` presentation without Vulkan.
- Without `live` or without a compositor, the engine uses `NullBackend` and
  reports `degraded: true`. Assignments, palettes, `palette.json` and templates
  still work; presentation is skipped.
- `[graphics] backend = "auto" | "cpu" | "gpu"` selects the renderer at daemon
  startup. `auto` chooses the memory-efficient CPU renderer; explicit `gpu`
  opts into Vulkan/DMA-BUF (loading a driver costs ~30 MiB of shared pages).
  `reload` updates configuration but never swaps the live renderer.

## Startup and shutdown

Startup (`daemon::serve`):

1. Acquire an exclusive startup lock derived from the socket path.
2. Refuse to continue if a live daemon already answers `ping` on the socket.
3. Load configuration and state; seed system templates once when the user
   template directory does not exist.
4. Create the engine/pipeline, install signal handlers, start the watcher.
5. Bind the socket (`0600`), run the startup chain (forced first paint first so
   animated poster/thumbnail files exist, then palette priming; waited up to
   10 s), publish `{daemon, ready}` and report readiness to the parent launcher
   (`READY_TIMEOUT = 15 s`).

Shutdown (`Daemon::perform_shutdown` + `Pipeline::stop_players`):

1. `daemon.quit` reply is sent before shutdown side effects run.
2. Request stop, cancel helpers/hooks, call `Engine::request_stop`
   (which fails/releases every pending/active transition into its terminal
   state), enqueue `Job::Stop`, wake and join the paint/theme threads, wait up
   to 6 s for the worker thread (covering the 5 s Vulkan fence timeout), kill
   any remaining hooks.
3. Stop all native playback decoders and join/reap their workers.
4. Seal the event hub with `engine.status_changed{daemon,stopping}`.
5. Unlink the socket while still holding the startup lock, then release it.

See [lugwall crate](crates/lugwall.md) for IPC details and
[Invariants](invariants.md) for the rules these steps preserve.

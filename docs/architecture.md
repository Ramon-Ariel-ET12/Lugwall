# Architecture

Wallflux is one executable, `wallflux`, built from five crates. The CLI process
runs local work directly and spawns the same executable in the hidden
`wallflux __daemon` mode for work that must outlive a command.

## Runtime chain

```text
wallflux set IMAGE
  └─ CLI (cli.rs) ── JSON-RPC ── daemon (daemon.rs)
                                   └─ Pipeline worker (pipeline.rs)
                                        ├─ Engine::set_wallpaper (wallpaper crate)
                                        │    paints layer surface / starts mpvpaper
                                        │    returns SetOutcome { palette_path }
                                        ├─ app::generate (colors crate)
                                        │    palette.json context + cache
                                        └─ app::publish (theme transaction)
                                             palette.json + template outputs + hooks
                                   ├─ EventOperation: wallpaper/palette/theme changed
                                   └─ AppliedState update (state.json)
```

Local commands (`wallflux palette generate|show|render`,
`wallflux template list|render|init|restore`, `wallflux config get|path`) run in
the caller's process without a daemon or compositor.

## Crate boundaries

| Crate | Owns | Must not know |
|---|---|---|
| `wallflux-core` | `Config`, XDG path helpers, `MediaKind`, cancellation flag | engines, Wayland, templates |
| `wallflux-colors` | `Rgb`, extraction, `Palette`, cache, template compilation/rendering/catalog/hooks | wallpapers, monitors, desktop applications |
| `wallflux-wallpaper` | Assignments, `Engine`, decode/cover-fit, transitions, pacing, player, watcher, live backend | palettes, templates |
| `wallflux-gpu` | Vulkan device/textures/transitions/DMA-BUF export | Wayland, palettes, configuration |
| `wallflux` | Workflow glue, pipeline worker, daemon, IPC, state, CLI | low-level pixel/color algorithms |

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
- **Pipeline worker thread** (`pipeline.rs`): the only thread that calls
  `Engine::set_wallpaper`, previews, repaints and the palette/template chain.
  Painting must happen on the thread that created the Wayland surfaces; the
  watcher and RPC threads only enqueue jobs or signal the worker.
- **Wayland event dispatch**: surfaces, SHM/DMA-BUF slots and layer-shell state
  are created and driven on the engine/paint thread.
- **Workspace watcher thread** (`watch::watch`): reads the Hyprland event socket
  and sends `Switch` values to the pipeline; reconnects with bounded backoff.
- **Signal thread** (`daemon.rs`): SIGHUP calls `Daemon::reload`; SIGTERM/SIGINT
  run the orderly shutdown path.
- **Event hub dispatcher** (`ipc::EventHub`): serializes sequenced event batches
  and per-subscriber queues; subscribers are connection threads.

Locks in `wallflux-wallpaper/src/locks.rs` ignore poisoning (`unwrap_or_else`)
so one panicking paint does not wedge the daemon. `Pipeline` adds:

- `publish_lock`: serializes palette generation + JSON/template publication
  across the worker, startup pass and `theme set`.
- `pending_switch`: coalesces workspace switches when the bounded job queue is
  full, so the watcher never blocks.
- `stopping`: checked by the worker before starting new paints.

### Coalescing and ordering

The pipeline queue is bounded (`JOB_QUEUE_CAP = 64`). The worker drains up to
`DRAIN_BATCH_MAX = 64` jobs and compiles an ordered plan:

- a newer `Set` for the same `(monitor, workspace)` supersedes the older waiter,
  which receives an explicit `"superseded by a newer wallpaper request"` error;
- previews are newest-per-monitor and superseded waiters get an error;
- repaint switches are applied in arrival order; one batch produces at most one
  paint per named target, plus discovery when a monitor list changed.

Each worker operation allocates an `EventOperation` sequence (`seq`) when it
starts. Events belonging to one operation share that sequence; the hub
dispatcher delivers batches in sequence order. Persisted `last_pipeline.seq`
keeps the counter monotonic across restarts.

## Data ownership

| Data | Owner | Path / storage |
|---|---|---|
| Assignments (`[workspaces]` TOML per monitor) | `wallflux-wallpaper::assign::Assignments` | `$XDG_CONFIG_HOME/wallflux/wallpapers/<monitor>.toml` |
| Exported palette document | `wallflux-colors::Palette::export` / template publish | `$XDG_CACHE_HOME/wallflux/palette.json` |
| Palette cache entries | `wallflux-colors::PaletteCache` | `$XDG_CACHE_HOME/wallflux/palette/<digest>.json` |
| Video/GIF poster frames | `wallflux-wallpaper::player::ensure_poster` | `$XDG_CACHE_HOME/wallflux/posters/` |
| Durable applied state | `wallflux::state::AppliedState` | `$XDG_CACHE_HOME/wallflux/state.json` |
| User template copies | `wallflux_colors::template::Catalog` | configurable, default `$XDG_CONFIG_HOME/wallflux/templates/` |
| System default templates | package install | `$XDG_DATA_DIRS`/wallflux/templates (default `/usr/share/wallflux/templates/`) |
| Rendered outputs | `[templates.<name>]` entries | `output_path` in `config.toml` |

State deliberately does **not** store assignments: the wallpaper engine owns
them, so there is no second copy to drift. Corrupt state is moved to
`state.corrupt` and reset to defaults rather than preventing startup.

## Feature flags and degradation

- `wallflux-wallpaper` has optional `live` (Wayland layer-shell) and `gpu`
  (Vulkan) features.
- `wallflux` has `live` (enables `wallflux-wallpaper/live` + `gpu`) and `gpu`
  (GPU renderer/readback without a live compositor connection).
- Packaged builds use `--features live`.
- Without `live` or without a compositor, the engine uses `NullBackend` and
  reports `degraded: true`. Assignments, palettes, `palette.json` and templates
  still work; presentation is skipped.
- `[graphics] backend = "auto" | "cpu" | "gpu"` selects the renderer at daemon
  startup. `reload` updates configuration but never swaps the live renderer.

## Startup and shutdown

Startup (`daemon::serve`):

1. Acquire an exclusive startup lock derived from the socket path.
2. Refuse to continue if a live daemon already answers `ping` on the socket.
3. Load configuration and state; seed system templates once when the user
   template directory does not exist.
4. Create the engine/pipeline, install signal handlers, start the watcher.
5. Bind the socket (`0600`), run the startup chain (palette priming + forced
   first paint, waited up to 10 s), publish `{daemon, ready}` and report
   readiness to the parent launcher (`READY_TIMEOUT = 15 s`).

Shutdown (`Daemon::perform_shutdown` + `Pipeline::stop_players`):

1. `daemon.quit` reply is sent before shutdown side effects run.
2. Request stop, cancel helpers/hooks/ffmpeg, enqueue `Job::Stop`, wait up to
   6 s for the worker thread (covering the 5 s Vulkan fence timeout), kill any
   remaining hooks.
3. Stop all `mpvpaper` children.
4. Seal the event hub with `engine.status_changed{daemon,stopping}`.
5. Unlink the socket while still holding the startup lock, then release it.

See [wallflux crate](crates/wallflux.md) for IPC details and
[Invariants](invariants.md) for the rules these steps preserve.

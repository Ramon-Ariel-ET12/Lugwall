# `lugwall`

Application layer: the only crate that links both engines. It owns the CLI, the
daemon process, JSON-RPC IPC, the pipeline worker and durable state.

## Modules

| Module | Responsibility |
|---|---|
| `app.rs` | Engine glue: build `Catalog`/`TemplateEntry` from config, call `lugwall_colors::generate`, render/publish, read `palette.json`, seed user templates, ensure wallpapers dir. |
| `pipeline.rs` | `Pipeline` threads and queues: async engine requests, paint thread (transition stepping/presentation/re-asserts), theme sync thread, RPC/worker jobs, coalescing, chain execution, palette publication, event emission, reload, animation updates, variant override, shutdown. |
| `daemon.rs` | Hidden `__daemon` entry point, `Daemon` RPC handler, status JSON, reload, theme get/set, startup readiness pipe, signals, startup/shutdown orchestration. |
| `ipc.rs` | JSON-RPC framing, `Client`, `Server`, `Handler` trait, `EventHub`/`EventOperation`, connection/subscriber limits, socket path and startup lock, peer credential checks, method/event constants. |
| `state.rs` | `AppliedState` (`state.json`): variant, override, last pipeline summary/seq, atomic serialized updates, corrupt-file recovery. |
| `cli.rs` | Clap CLI definition, local command implementations, daemon lifecycle launcher, human/JSON output rendering, exit codes. |
| `lib.rs` | Module exports. |

`src/bin/lugwall.rs` only calls `lugwall::cli::main()`.

## CLI (`cli.rs`)

Global flags: `--json`, `--config PATH`, `--socket PATH`.

Local commands (no daemon): `palette generate|show|render`, `template
list|render|init|restore`, `config get|path`. Daemon commands:
`set`/`wallpaper set`, `wallpaper get|list|preview|preview-clear|transition`,
`theme get|set`, `status`, `daemon status|stop`, `cache info|clear`, `reload`,
`events`. `daemon run`/`daemon start` and `daemon restart` are process lifecycle
commands handled before RPC dispatch: they spawn the current executable with the
hidden `__daemon` mode and pass through transport options. The hidden mode takes
`--foreground`, `--socket`, `--config`, `--state` and bypasses clap.

Exit codes: `0` success, `1` engine error, `2` usage error, `3` daemon
unreachable. `--json` prints raw JSON results (events always print one
notification per line and suppress the subscribe ack). Local `palette generate`
shares the same `app::generate`/`app::publish` code as the daemon; it publishes
`palette.json` plus templates as one transaction unless `--no-templates` (JSON
only).

## Pipeline (`pipeline.rs`)

`Pipeline::new(config, state_path, hub, variant_override)` selects the graphics
runtime via `backend::select_graphics`, opens `Arc<Engine>`, refreshes monitor
sizes, applies transition/easing settings (no full-frame preloading), creates the
poster dir, and starts four threads: the application worker, the paint thread
(`paint_loop`), the coalescing workspace theme-sync thread (`theme_loop`) and
the workspace switch thread (`switch_loop`).

### Jobs

`Job` variants: `Set`, `SetBatch`, `ApplyCurrent { switch }`, `Reconcile`,
`StartupPaint { done }`, `Preview`, `Stop`. Queue capacity is 64.

Application worker loop:

- drains up to 64 queued RPC/legacy jobs and builds a `Drain` plan;
- coalesces repeated queued `Set`s per `(monitor, workspace)` (older waiter
  receives `"superseded by a newer wallpaper request"`), keeps newest queued
  preview per monitor (`"preview superseded by a newer request"`);
- runs operations in arrival order;
- submits startup cut transitions first and waits for their preparation so an
  animated poster/palette thumbnail exists, then calls `prime_palette()` before
  completing startup so readiness covers palette generation; both waits are
  bounded by the startup timeout;
- on `Job::Stop`/stopping, breaks; final sweep calls `stop_all_players()`.

Workspace events bypass this queue: `Pipeline::request_switch` enqueues a
`Switch` in a bounded mailbox and the dedicated `switch_loop` thread resolves
and submits a `WorkspaceEvent` (engine assigns the sequence atomically under
`submit_lock`), then calls `Engine::supersede_workspace_requests` for
latest-request-wins cancellation. A slow palette/template chain never blocks
event ingestion and the watcher never forks `hyprctl`.

Paint loop (`paint_loop`):

- loops on `Engine::step_presentations(Instant::now())`; wakes on engine condvar
  notifications or the earliest `next_deadline`/re-assert due time;
- forwards `WallpaperCommitted` events for workspace and re-assert transitions
  to the focused-monitor theme queue (occluded workspace commits are included);
- schedules two deferred `Effect::Cut` re-asserts (`RequestKind::Reassert`)
  after `settle / 2` for workspace/startup transitions; re-asserts are deferred
  while any transition is pending/active on that output and are ordinary new
  transitions (newer workspace events may supersede workspace work, but
  re-assert cuts themselves are not cancelled);
- on stop, calls `abort_for_shutdown("daemon stopping")` so every pending/active
  transition reaches an explicit terminal state.

Theme loop (`theme_loop`):

- consumes `ThemeQueue` notices latest-wins (offering a newer notice replaces
  any pending older one) and runs `colors_then_templates` under `publish_lock`,
  emitting `wallpaper.changed`, `palette.changed`, `theme.changed` for the final
  destination. Notices from an unfocused monitor are ignored; a focus change
  enqueues the newly focused monitor's committed target. Before publishing, the
  worker checks the notice is still current and skips obsolete generations. It
  never touches the paint thread or Wayland surfaces.

### Set and batch

- `set_wallpaper_with` enqueues `Job::Set`, waits for a reply. `run_chain`
  validates the path, submits a `RequestKind::Set` paint request, waits for
  `Prepared`/`Failed` from the paint thread (never driving frames), then runs
  the palette/template chain.
- `set_wallpapers_batch` enqueues `Job::SetBatch`; `run_batch` validates
  workspaces (non-empty, unique), validates skipped entries, discovers the active
  workspace unless degraded, calls `Engine::set_wallpapers_batch_async` (one
  atomic per-monitor persistence, active slot submitted asynchronously), waits
  for the preparation result, rolls back assignments on failure, then runs
  palette/templates at most once for the active workspace.
- `run_preview` submits a `Preview` request (or stops the player when there is
  nothing to restore), waits for terminal completion, and never persists
  assignments.
- `run_chain`: wallpaper stage (async prepare/admit) → persist stage outcome →
  optional palette stage (`app::generate` using persisted variant override or
  config variant mode) → JSON + template publish (`app::publish`, transactional)
  → persist state. `wallpaper_only` stops after painting and reports
  `palette_ran = false`.

### Publication and reload

- `publish_lock` serializes every palette/template publication in the daemon.
- `reload_config(config)`:
  - rejects `[wallpaper] dir` changes before touching state (daemon returns
    `changing [wallpaper] dir requires a daemon restart`);
  - reconfigures live settings; if `palette.scheme`, `palette.contrast` or
    `theme.variant_mode` changed, regenerates the palette from the last origin
    (with cache enabled); otherwise republishes templates with the last palette;
  - if palette generation or publish fails, restores the previous live config
    and leaves the previous palette active; returns error.
  - does not swap the renderer; `graphics.requested` follows new config while
    `selected`/`presentation` describe the running runtime until restart.
- `set_variant(variant)`: `"auto"` clears the persisted override; dark/light
  regenerate the palette for the last source and publish templates, persist the
  override after successful apply.

### Events

The pipeline emits via `EventOperation`:

- `wallpaper.set`: `wallpaper.changed`; on color/theme failure
  `pipeline.failed{stage,detail}`; on full success `palette.changed`,
  `theme.changed` (`partial` true if theme failed). `wallpaper_only` or skipped
  `only_if_missing` suppresses palette/theme events (skipped emits
  `wallpaper.changed` with a `skipped` reason).
- `wallpaper.set_batch`: one `wallpaper.changed` per applied and skipped slot,
  then palette/theme events if the active slot ran the chain, dedicated
  operation sequence.
- `theme.set`: `theme.changed`.
- `engine.status_changed` publishes `{daemon, ready|reloaded|stopping}` and
  `{wallpaper, ready|degraded}` on availability transitions (unsequenced).

### Animation and status helpers

`set_animation(name, easing, duration_ms)` validates all three values atomically
and updates the engine, config snapshot and `applied_anim` for future
transitions; active transitions keep the duration/easing sealed in their request.
Unknown names/curves and durations outside 50..=2000 return an error
(`wallpaper.transition` maps this to `-32602`). `transition()`, `easing()`,
`transition_ms()` and `animation()` read the effective values. The daemon's
`wallpaper.transition` RPC persists changed values with
`Config::persist_wallpaper_animation`; if persistence fails it reverts the
runtime change. `graphics_info()` overlays live
`requested` backend from config onto engine runtime info. `monitors`,
`workspaces_for`, `wallpaper_for`, `known_monitors`, `first_monitor`,
`player_name`, `wallpaper_backend_name`, cache stats/clear, `preview`,
`preview_clear`, `apply_current`, `request_switch` wrap engine state.

## Daemon (`daemon.rs`)

- `main(args)` parses hidden mode options; background/default path re-spawns
  itself with `--foreground` and a readiness pipe (`LUGWALL_READY=1`), waiting
  up to `READY_TIMEOUT = 15 s` for one line (`ready`/`error <msg>`); child exit
  status becomes the launcher's status.
- `serve`:
  1. `acquire_startup_lock(&socket_path)` (exclusive lock beside the socket);
  2. `is_live(&socket_path)` → error if another daemon answers `ping`;
  3. load config and `AppliedState`;
  4. `app::seed_user_templates` when user template dir is missing;
  5. build `Daemon`/pipeline; install signal thread (SIGHUP reload, SIGTERM/SIGINT
     shutdown);
  6. start workspace watcher;
  7. `Server::bind_with_lock`, chmod socket `0600`;
  8. wait for `pipeline.startup_chain()` up to `STARTUP_PAINT_TIMEOUT = 10 s`
     (logs a warning on timeout);
  9. publish ready and run server loop.
- RPC methods (`Handler::handle`): `ping`, `status`, `wallpaper.set`,
  `wallpaper.set_batch`, `wallpaper.get`, `wallpaper.list`,
  `wallpaper.transition`, `wallpaper.preview`, `wallpaper.preview_clear`,
  `theme.get`, `theme.set`, `cache.info`, `cache.clear`, `daemon.reload`,
  `daemon.quit`. `events.subscribe` is handled by `Server::serve_conn`.
- `status` reports version, state (`running`/`stopping`), `uptime_s`,
  `degraded`, `animated_supported`, `player`, `engines { wallpaper,
  wallpaper_backend, color, theme }` (wallpaper is `degraded (no compositor)`
  when degraded; stages report ready/failed/skipped from persisted detail),
  `graphics` (see `graphics_json`, same fields as IPC reference),
  `runtime` (additive per-output/transition diagnostics and counters from
  `Engine::diagnostics`) and `last_pipeline` (`seq` plus per-stage
  `ok/detail/elapsed_ms`).
- `reload()` returns config load or publish failures as engine failures
  (`-32000`); invalid method parameters and unknown transition/easing/scope
  return `-32602`. Successful reload publishes `{daemon, reloaded}`.
- Shutdown: `on_shutdown` calls `perform_shutdown` once: stop pipeline/players
  (`stop_players` cancels the global cancel flag, calls
  `Engine::request_stop`/`abort_for_shutdown`, kills active hooks, wakes/joins
  paint, worker and theme threads within the 6 s window), seal hub with
  `stopping`, wake accept loop; `Server` waits for shutdown side effects and
  unlinks socket before dropping startup lock. `daemon.quit` returns `{ok:true}`
  before side effects.

## IPC (`ipc.rs`)

- `socket_path`: absolute `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`, fallback
  `$HOME/.cache/lugwall/lugwall.sock` if HOME absolute, else
  `/run/user/<uid>/lugwall/lugwall.sock`.
- Framing: UTF-8 newline-delimited JSON-RPC 2.0; one request per line. Limits:
  request line 1 MiB (`MAX_LINE`), reply/notification line 16 MiB
  (`MAX_REPLY_BYTES`), client reply timeout 60 s (`REPLY_TIMEOUT`), probe
  timeout 2 s. Errors: `-32700` parse, `-32601` unknown method, `-32602` invalid
  params, `-32000` engine failure.
- Security: socket mode `0600`; `SO_PEERCRED` UID check; startup lock (flock on a
  sibling lock path); stale socket cleanup only for owned socket when not live;
  non-socket/symlink paths refused; connection idle timeout 300 s; write timeout
  10 s; `MAX_CONNECTIONS = 64`, `MAX_SUBSCRIBERS = 32`, per-subscriber queue 256
  events; disconnected subscribers reaped via `poll`.
- `EventHub`: `begin_operation()` reserves next `seq` (persisted monotonic);
  `EventOperation::emit` attaches `seq` and queues; `finish`/Drop hands batch to
  a serialized dispatcher which delivers whole batches in sequence order.
  `publish` is for unsequenced events (`engine.status_changed`);
  `seal_with_event` delivers a final event then rejects further emits.
- `Client`: connect, `call(method, params)` with line read/timeout; parses
  result/error; rejects oversized replies and protocol errors.
- `Handler` trait: `handle(method, params)`, `stopping()`, `on_shutdown()`,
  `wait_for_shutdown()`; request params helpers `opt_str`/`req_str`.
- Constants in `methods` and `events` modules are the public names.

## State (`state.rs`)

`AppliedState` (JSON, version 1, `#[serde(default)]`):

- `variant` (resolved variant string), `variant_override: Option<String>`,
  `last_pipeline: PipelineSummary { wallpaper, palette, theme: StageOutcome
  { ok, detail, elapsed_ms }, seq, finished_ms }`.
- `load`: missing file → `new()` (`variant: "dark"`); unparseable → rename to
  `.corrupt`, warn, reset; version mismatch resets.
- `update`: process-wide `SAVE_LOCK`, load → mutate → atomic write via temp +
  rename; unchanged content is not rewritten; read failure aborts update
  instead of resetting.

## Tests

`crates/lugwall/tests/integration.rs` drives real daemon/CLI processes in a
sandboxed environment (temp HOME/XDG, stub PATH, fake compositor env, fake
event socket) including rapid overlapping workspace switches and final theme
sync. Unit tests inside modules cover CLI parsing, IPC framing/event ordering,
pipeline drain/coalescing, state, startup arguments and config. The wallpaper
engine carries mandatory deterministic concurrency tests A–H in
`crates/lugwall-wallpaper/src/tests/`. See [Testing](../testing.md).

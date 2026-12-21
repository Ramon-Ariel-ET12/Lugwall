# Daemon and clients

Lugwall is one executable with a CLI and a per-user daemon. Local commands work
while the daemon is stopped; the daemon owns surfaces, animated playback,
workspace following, runtime transitions and asynchronous palette/theme updates.

## Daemon lifecycle

```bash
lugwall daemon run        # start detached (alias: start)
lugwall daemon status
lugwall daemon restart
lugwall daemon stop
```

- One daemon runs per user/session socket. `daemon run` spawns the same
  executable in its internal daemon mode, waits for readiness and returns the
  child's real startup outcome. Readiness is published after configuration and
  state load, socket bind and the startup paint/palette prime (bounded at 10 s).
- `--foreground` keeps the process attached for systemd; `lugwall.service` runs
  the executable directly. Detached mode relies on systemd or the compositor
  autostart for later logs.
- Startup reconstructs assignments from disk, seeds missing user template
  copies only when the user template directory is absent, paints the active
  workspace mapping and primes the focused palette. An invalid configuration,
  unreadable state, occupied socket or startup paint failure reaches the
  caller's exit code and stderr.
- Shutdown via `daemon.quit`, SIGTERM or SIGINT answers the caller, stops
  accepting work, rejects or terminates active transitions with explicit failure
  states, stops and reaps native playback, publishes a final stopping status
  event, unlinks the socket and exits. `daemon restart` waits for the old
  process to release the startup lock before launching a replacement.
- SIGHUP and `daemon.reload` reload configuration that can change at runtime.
  The graphics backend and `[wallpaper] dir` are fixed for the lifetime of a
  daemon instance and require a restart.

## Local versus daemon operations

Run locally without a daemon:

- `lugwall palette generate|show|render`
- `lugwall template list|render|init|restore`
- `lugwall config get|path`

Local palette/template/config reads and generation do not require a daemon.
Runtime animation changes (`wallpaper.transition`) and theme variant changes
(`theme get/set`) use the daemon so they reach the running session.

Require the daemon:

- painting, previews, workspace following, animated playback and transitions;
- `status`, `reload`, `daemon.*`, cache dispatch and event subscriptions;
- theme variant changes (`theme get/set`) and runtime transition changes
  (`wallpaper.transition`) while a daemon is active.

## IPC contract

Transport: JSON-RPC 2.0, one UTF-8 JSON object per line over
`$XDG_RUNTIME_DIR/lugwall/lugwall.sock` (fallbacks:
`$HOME/.cache/lugwall/lugwall.sock`, then `/run/user/<uid>/lugwall/lugwall.sock`),
mode `0600`, same-user peers only, bounded request line, reply size,
connections, subscribers and subscriber queues.

Core methods:

- `ping` and `status` — liveness and full status snapshot.
- `wallpaper.set`, `wallpaper.set_batch`, `wallpaper.get`, `wallpaper.list`,
  `wallpaper.preview`, `wallpaper.preview_clear`.
- `wallpaper.transition {name?, easing?, duration_ms?}` — validate, apply to
  future transitions, persist atomically to `config.toml`, return effective
  values and supported lists/defaults.
- `theme.get`, `theme.set {variant: "dark"|"light"|"auto"}`.
- `cache.info`, `cache.clear {scope: "palette"|"posters"|"all"}`.
- `daemon.reload`, `daemon.quit`.
- `events.subscribe {events?: [...]}` — stream lifecycle and change events.

Errors follow JSON-RPC: `-32700` parse error, `-32601` unknown method,
`-32602` invalid parameters, `-32000` engine/application failure with
`data.stage = "wallpaper"|"theme"|"color"|"config"`. Configuration changes are
validated before they mutate runtime state or files.

## Events and reconnect semantics

Events include `wallpaper.changed`, `palette.changed`, `theme.changed`,
`pipeline.failed` and `engine.status_changed`. Operation events carry a
monotonic `seq` persisted across restarts; events in one operation share its
sequence and are delivered in sequence order. `engine.status_changed` is a
readiness/degraded signal and does not carry an operation sequence.

External clients must:

1. Call `ping`/`status` for liveness and initial state.
2. Subscribe to events after the initial status snapshot.
3. Treat events as invalidations/updates, not as full snapshots for every
   field; for example re-read `status` or `theme.get` after reconnect.
4. Reconnect with bounded backoff on EOF/error and re-query `status`; events
   missed while disconnected are not replayed.
5. Never assume the daemon is running for local CLI operations, and never call
   `daemon.quit` except on explicit user action.

## Status and diagnostics

`status` reports daemon state, version, uptime, degraded reason, animation
settings, graphics renderer/presentation mode, player availability, runtime
outputs, counters, active transitions and the last pipeline outcome. Runtime
diagnostics distinguish:

- active transitions and their progress, lifecycle state, frame counts and
  timing;
- pending media preparation;
- active/completed/discarded/failed/released transition counters, with
  `started = completed + discarded + failed` and `released = started` at rest;
- playback paths/sessions, live frames and decoder errors;
- presentation callback state and pool ownership.

`degraded: true` means no compositor backend is available (headless); local
palette/template features still work and painting is skipped. A GPU failure
falls back to the CPU renderer and reports the reason in `graphics`.

## Interactions and guarantees

- Workspace events are captured by identity at ingestion; monitor attribution
  for bare multi-monitor events uses discovery rather than assuming focus.
- A newer paint request on an output supersedes older pending preparation and
  the active transition on that output; other outputs keep progressing. See
  [Transitions](transitions.md).
- The daemon remains responsive for status/IPC while transitions and palette
  work run; palette/template work does not block animation frames.
- The daemon owns no persistent assignment database and never overwrites user
  configuration. See [Configuration and paths](configuration-and-paths.md).
- For Quickshell or other external clients, the contract above is sufficient:
  use the JSON-RPC socket, focused-monitor palette policy, `status.animation`
  settings and restart-safe non-destructive assignment updates
  (`only_if_missing`).

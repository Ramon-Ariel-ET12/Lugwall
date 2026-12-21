# Lugwall engineering guide

This repository is the Lugwall Rust workspace, its contributor documentation in
`docs/`, and its release documentation site in `web/`. Read this file before
changing code, scripts, packaging or either documentation tree.

## Repository map

- `crates/lugwall-core` — configuration, XDG paths, media classification and the
  shared render contract (`Effect`/`Easing`/`Direction`/`TransitionSpec`).
- `crates/lugwall-wallpaper` — per-monitor/per-workspace assignments, decoding,
  async preparation, transitions, native GIF/video playback, Hyprland workspace
  watcher, renderer abstraction and layer-shell backend. Media lives under
  `src/media/` (`ffmpeg_shim.c` lazy `dlopen`, `mp4_demux.c` native ISO BMFF);
  engine logic is split across `engine_*.rs`; live backend under `src/live/`;
  tests under `src/tests/`.
- `crates/lugwall-cpu` — CPU cover-fit scaling and transition pixel execution.
- `crates/lugwall-gpu` — optional Vulkan renderer (`ash`, loaded at runtime).
- `crates/lugwall-colors` — extraction, Material-style palette schemes, base16,
  palette JSON, content-addressed cache, MiniJinja template engine, hooks and
  template catalog.
- `crates/lugwall` — application layer: workflow glue (`app.rs`), pipeline
  worker/threads (`pipeline*`), daemon (`daemon/`), JSON-RPC IPC/events
  (`ipc.rs`), durable state (`state.rs`), CLI (`cli*`) and the single
  `lugwall` executable.
- `assets/templates/` — shipped default template examples installed to
  `/usr/share/lugwall/templates/`.
- `scripts/` — production audit (`scripts/audit/`), setup deployment
  (`scripts/setup.sh`), live memory regression (`scripts/memory_regression.py`)
  and local working-tree package install (`scripts/setup_lugwall_git.sh`).
- `docs/` — plain Markdown contributor documentation (architecture, invariants,
  crate internals, testing, extension recipes, fixes).
- `web/` — Astro Starlight release documentation. English content lives in
  `web/src/content/docs/`, Spanish mirrors it in
  `web/src/content/docs/es/`. Generated `web/dist/`, `web/.astro/` and
  `web/src/content/docs/changelog.md` are never edited by hand.
- `CHANGELOG.md` — changelog source of truth; keep
  `web/src/content/docs/es/changelog.md` in sync. `/changelog/` is generated from
  the root file by `web/scripts/sync-changelog.ts`.
- `packaging/` — `config.toml.example`, `lugwall.service`, `release.sh` and the
  two AUR package definitions `aur/lugwall-bin` and `aur/lugwall-git`.

## Architecture and responsibilities

The daemon is a small persistent runtime: it listens to compositor workspace
events, resolves the active monitor/workspace assignment, presents static or
dynamic wallpapers, manages transitions, triggers palette/template updates for
the focused monitor, exposes minimal IPC and reports runtime diagnostics.
Configuration and assignment files are the source of truth; the daemon
reconstructs its state from disk at startup and uses no database. It must not
become a general-purpose framework.

- The wallpaper subsystem owns media loading, decoding, rendering, playback,
  transition lifecycles, buffers and the Wayland layer-shell backend.
- The color subsystem owns extraction, palette generation, `palette.json`,
  content-addressed cache and template rendering/hooks.
- The CLI remains the administration interface. Local commands work without the
  daemon; only painting/state/theme override/cache-dispatch/events/status talk
  to it.

### Daemon lifecycle

- One executable: `lugwall`. The hidden `lugwall __daemon` mode is spawned by
  `lugwall daemon run|restart` or directly by the systemd unit as
  `__daemon --foreground`.
- Startup (`daemon/process.rs::serve`) acquires the per-socket `flock` startup
  lock, refuses a live socket, loads config/state, seeds missing user templates
  when the user template directory is absent, initializes the engine/pipeline,
  installs signal handlers, starts the watcher, binds the `0600` socket, runs
  the first forced paint and palette priming (bounded at 10 s), then reports
  readiness (`READY_TIMEOUT = 15 s` for the detached parent).
- Signals: `SIGHUP` reloads configuration; `SIGTERM`/`SIGINT` trigger orderly
  shutdown. Shutdown answers `daemon.quit` first, stops the worker/paint/theme/
  switch threads, cancels hooks, aborts pending transitions into terminal
  states, stops/reaps native decoders, seals the event hub with the final
  `stopping` event, unlinks the socket and releases the lock.
- `daemon restart` sends `daemon.quit` and waits on the startup lock before
  launching the new process.

### IPC contract and compatibility

Transport: JSON-RPC 2.0, one UTF-8 JSON object per line over
`$XDG_RUNTIME_DIR/lugwall/lugwall.sock` (fallbacks: absolute
`$HOME/.cache/lugwall/lugwall.sock`, then `/run/user/<uid>/lugwall/lugwall.sock`),
mode `0600`, same-UID peers only, 1 MiB request line, 16 MiB reply limit,
bounded connections (64), subscribers (32) and subscriber queues (256 events).
Subscribers that fall behind are dropped and may reconnect; a client must
reconnect on EOF/error and re-read `status` instead of trusting stale events.
Read and write timeouts bound hung peers.

Methods (`crates/lugwall/src/ipc.rs` / `daemon/rpc.rs`):

- `wallpaper.set {path, monitor?, workspace?="1", wallpaper_only?,
  only_if_missing?}`
- `wallpaper.set_batch {monitor, assignments:[{workspace,path}],
  wallpaper_only?, only_if_missing?}`
- `wallpaper.get {monitor?, workspace?}` / `wallpaper.list`
- `wallpaper.transition {name?, easing?, duration_ms?}` — returns effective
  values, supported lists/defaults; validates `duration_ms` in 50..=2000;
  persists atomically to `config.toml`.
- `wallpaper.preview {monitor?, path}` / `wallpaper.preview_clear {monitor?}`
- `theme.get`, `theme.set {variant:"dark"|"light"|"auto"}`
- `status` — version, state, uptime, degraded, animated_supported, player,
  animation, engines, graphics, runtime diagnostics, last_pipeline.
- `cache.info`, `cache.clear {scope:"palette"|"posters"|"all"}`
- `daemon.reload`, `daemon.quit`, `events.subscribe {events?:[...]}`, `ping`.

Events: `wallpaper.changed`, `palette.changed`, `theme.changed`,
`pipeline.failed`, `engine.status_changed`. Chain events carry monotonic `seq`;
`engine.status_changed` does not. Error codes: `-32700` parse, `-32601` unknown
method, `-32602` invalid params, `-32000` engine failure with
`data.stage = "wallpaper"|"theme"|"color"|"config"`. Changes to methods, params,
result shapes or error semantics are public API changes: update
`web/src/content/docs/reference/ipc.md` and its Spanish mirror, add changelog
entries and keep additive compatibility where practical.

A client should: connect to the socket path, call `status`/`ping` for liveness,
subscribe to events after an initial `status`, treat events as invalidations
rather than full snapshots where possible, tolerate reconnect/EOF, and never
assume a daemon is running for local commands.

### Configuration, XDG paths and persistent state

- Config: `$XDG_CONFIG_HOME/lugwall/config.toml` (default
  `~/.config/lugwall/config.toml`; `$LUGWALL_CONFIG` overrides the file).
- Assignments: `$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml`
  (`[workspaces]` map, atomic writes) or `[wallpaper] dir`.
- Cache: `$XDG_CACHE_HOME/lugwall` — `palette.json` exported palette/template
  context, `palette/<digest>.json` content-addressed cache,
  `posters/` native posters/≤160 px palette thumbnails, optional
  `theme/` outputs configured by user templates, `state.json` durable applied
  state/sequence/variant override.
- Templates: user copies `$XDG_CONFIG_HOME/lugwall/templates/`
  (`$LUGWALL_TEMPLATES_DIR` override), system examples in
  `$XDG_DATA_DIRS/lugwall/templates` (`$LUGWALL_SYSTEM_TEMPLATES_DIR`
  override). Shipped examples are in `assets/templates/`.
- Runtime socket: `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`.
- Configuration and assignments are not duplicated in state; the engine owns
  assignments, state records outcomes/sequence/variant override.
- Palette cache key: SHA-256 of source bytes + engine version + canonical variant
  + contrast. Writes are atomic, corrupt entries are misses, failed extraction
  never stores, stale versions/pruning are bounded (cap 64). `cache info`/`clear`
  reports/cleans palette/poster caches (`all` does not remove `palette.json` or
  state).
- **Global palette policy:** `palette.json` and rendered templates follow the
  focused monitor's active wallpaper. Commits from other outputs are ignored
  until focus moves there; a `focusedmon` event enqueues the new focused
  output's current target. Theme notices are coalesced latest-wins in
  `ThemeQueue` and an obsolete generation is skipped before publishing. Inside
  the daemon all publication serializes on `publish_lock`; `lugwall palette
  generate` publishes JSON+templates transactionally.

### Workspace events and transitions

- The watcher thread only reads the Hyprland event socket
  (`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock`, also
  `socket2.sock`), parses `Switch` values and enqueues them in a bounded mailbox.
  It never calls `hyprctl`.
- The dedicated switch thread resolves the captured workspace id/output
  association (one discovery call only for bare multi-monitor events), submits
  the request to the engine (sequence allocation + pending insertion are atomic
  under `Engine::submit_lock`, so concurrent submitters cannot regress), and
  calls `supersede_workspace_requests` for latest-request-wins. Only consecutive
  duplicate `(output, workspace, path)` events are suppressed; a failed target is
  removed from suppression so returning to that workspace retries.
- Workspace events are latest-request-wins: newer workspace requests remove older
  pending workspace requests and release older pending/running workspace
  transitions on that output (completed/released, resources dropped). Explicit
  `Set`, `Preview`, `Startup` and `Reassert` requests keep independent
  lifecycles. Per-output caps: 16 active transitions, 64 pending, 96 MiB active
  frame reservation, 24 MiB pending prepared bytes. Every started transition
  reaches a terminal state.
- Two forced `Effect::Cut` re-asserts are scheduled after the settle interval
  (`LUGWALL_SETTLE_MS`, default 500 ms) for workspace/startup transitions,
  deferred while the output has activity.
- Transitions use immutable source/destination snapshots, independent elapsed
  clocks that start only after the progress-0 frame is accepted by the backend,
  and a deterministic newest-opaque compositor. Do not couple animation state to
  global active-workspace queries.
- Bare multi-monitor attribution and special workspaces are the fragile parts;
  verify with tests before changing `watch.rs`, `pipeline.rs` or
  `engine_submit.rs`.

### Static and dynamic rendering lifecycle

- The paint thread is the only thread that steps presentations and touches
  Wayland surfaces, SHM/DMA-BUF slots and GPU renderers.
- Stills decode through the `image` crate and a streaming CPU cover-fit resampler;
  no full-frame caches or persistent preloaded frames exist. Completed snapshots
  keep metadata only; release frames after transitions.
- Native GIF/video decoding uses lazily `dlopen`ed FFmpeg libraries unloaded when
  the last decoder stops; MP4/MOV/M4V use the native ISO BMFF demuxer. Each
  active `(monitor, path)` has one paced decoder thread sending through a
  one-slot channel (publish then wake, ack when consumed), so at most one decoded
  frame is live outside the decoder. Decoders are reference-counted by active
  transition sources/destinations and the completed top layer, stopped promptly,
  and joined by a bounded reaper thread. Decoder death/rewind errors surface as
  explicit playback errors; playback must never freeze silently or poll at 8 ms.
- Idle static behavior: no timers, no rendering loop, no FFmpeg/Vulkan mappings,
  no retained decoder/frames; `malloc_trim` runs only when all outputs are idle.
- `auto` graphics selects CPU + `wl_shm` because explicit Vulkan maps ~30 MiB of
  driver/LLVM pages. Explicit `graphics.backend="gpu"` remains hardware Vulkan/
  DMA-BUF and does not meet the static budget.

### Performance requirements

Mandatory production targets on the reference machine (1920×1080, Hyprland,
`auto`/CPU):

| Scenario | Limit |
|---|---:|
| Static wallpaper steady-state peak RSS | `< 10 MiB` (10,240 KiB) |
| Dynamic wallpaper steady-state playback peak RSS | `< 70 MiB` (71,680 KiB) |

RSS is the threshold metric from `/proc/<pid>/status`; report PSS/USS separately.
Report startup/initial-loading and transition peaks separately too — never hide
them behind averages. Dynamic playback is active work, not idle; idle means
static with no decoder/frames/transitions. Resource regressions are release
blockers: build the release binary with `live,gpu`, run the audit on real
configuration/wallpapers, and never claim compliance from a debug build or
synthetic mock. Background growth without explanation or retained inactive
resources is a failure. Measure actual GPU telemetry when available; unavailable
telemetry must be reported, never fabricated.

## Scripts organization and production workflow

- `scripts/audit/` — Python production audit:
  - `config.py` config/assignment parsing, binary verification, monitor/hardware
    discovery; `daemon.py` process identity/start/stop + JSON-RPC; `workspace.py`
    Hyprland focus/restore and presentation checks; `metrics.py` continuous
    `/proc` + GPU sampling and summaries; `gpu.py` vendor-neutral telemetry
    (nvidia-smi, amdgpu sysfs, intel_gpu_top; unavailable explicit);
    `scenarios.py` static/dynamic/mixed/idle + acceptance checks; `report.py`
    renders the delimited README section; `main.py` CLI/cleanup/signals;
    `test_audit.py` pure unit tests; `README.md` usage.
  - Run: `python3 scripts/audit/main.py` (default binary
    `./target/release/lugwall`). It stops existing daemons via `daemon.quit`,
    launches the release daemon with production args/config, collects metrics,
    restores the original workspace, updates only the
    `<!-- performance-audit:start -->`/`end` block of `README.md`, and exits
    nonzero on any failure/threshold violation. No historical audit logs are
    committed; temporary files are removed. On failure the audit daemon is
    stopped; on success it is left running healthy unless `--leave-stopped`.
- `scripts/setup.sh bin|git` — production setup:
  - Requires exactly one argument and an existing valid
    `$XDG_CONFIG_HOME/lugwall/config.toml` (never creates/overwrites config).
  - Builds the selected AUR package with `makepkg` **without installing it**,
    extracts the package's exact `/usr/bin/lugwall` to `./target/release/lugwall`,
    runs the production audit before installation, and only after a pass stops
    the audit daemon, installs with `pacman -U`, verifies package ownership and
    byte-identical binary, then starts/verifies the installed daemon using the
    enabled systemd user unit or `/usr/bin/lugwall daemon run`. On audit failure
    the package is not installed; old package/config remain recoverable.
  - `bin`: uses `packaging/aur/lugwall-bin` (prebuilt release asset, no compile).
  - `git`: uses `packaging/aur/lugwall-git` (release build only through the
    PKGBUILD; fetches upstream master as defined there).
- `scripts/setup_lugwall_git.sh` — local working-tree package snapshot build/install
  (useful for uncommitted changes); `scripts/memory_regression.py` — strict live
  memory regression probe.
- Production build requirement: `cargo build --release --locked -p lugwall
  --features live,gpu` (packaged features). Debug builds are never production.

## Testing and validation

Run from the repository root:

```bash
cargo fmt --all -- --check
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo build --release --locked -p lugwall --features live,gpu
python3 -m unittest discover -s scripts/audit -p 'test_*.py'
bash -n scripts/setup.sh scripts/setup_lugwall_git.sh
# Production audit (uses real config/wallpapers; requires live Hyprland):
python3 scripts/audit/main.py
```

Tests are hermetic (temp HOME/XDG roots, fake `PATH`, fake compositor socket)
except the explicit live audit/memory scripts. Do not silently skip failures;
report environment limitations. Packaging validation: `makepkg --noconfirm` on a
copy of the relevant PKGBUILD (without installing) and `bash -n` scripts.
Documentation must build with `bun run docs:build` after changing `web/` or
`CHANGELOG.md`; sidebar/locale rules below apply.

## Coding conventions and constraints

- Be direct and concise. Prefer simple, explicit ownership and bounded queues.
- Defaults belong in `config.toml`/`packaging/config.toml.example`, not compiled
  tables in Rust; Lugwall must not know other services (Quickshell, kitty, gtk,
  zellij, etc.) — express integrations as `[templates.<name>]` entries/hooks.
- No databases or additional persistent state without a concrete requirement;
  no decoded frames/decoder state persisted; no unbounded queues or background
  threads left unjoined/unbounded; all Wayland/GPU calls on the paint thread.
- Prefer reusing existing engines/app modules over parallel implementations.
- Locks ignore poisoning via `lugwall_wallpaper::locks`; do not add `.unwrap()` on
  shared locks.
- CLI changes stay minimal and preserve local operations while daemon stopped.
- Never document unimplemented behavior, placeholders or TODO prose. Keep EN/ES
  release pages in sync, add pages to `web/astro.config.mjs` in both languages,
  use relative links, keep generated files unedited, and update `docs/` when
  module boundaries/invariants/tests/extension points change. User-visible fixes
  and features need changelog entries in English + Spanish and matching reference
  pages (`cli.md`, `configuration.md`, `ipc.md`) in both languages.
- Never commit with a placeholder Git identity; use repository identity and
  verify before pushing.

### Before changing critical subsystems

- Wallpaper engine/transitions/playback: read `docs/invariants.md`,
  `docs/architecture.md`, `crates/lugwall-wallpaper/src/tests/{concurrency,
  lifecycle,media,memory}.rs`; run all workspace tests and the production audit.
- Daemon/pipeline/IPC/CLI: read `docs/crates/lugwall.md`, IPC reference and
  integration tests; keep event sequence ordering, last-wins cancellation and
  focused-monitor palette policy intact; validate with `daemon`/workspace
  integration tests and live audit.
- Palette/cache/templates: read `docs/crates/lugwall-colors.md`, palette/cache
  tests, transactional publish behavior and cache key invariants.
- Packaging/deployment/docs: read the PKGBUILDs, `packaging/release.sh`,
  `web/astro.config.mjs` and existing scripts; validate build, package layout,
  `bun run docs:build`, README audit markers and EN/ES parity.

## Current known limitations and remaining work

- `dynamic→dynamic` workspace switching and multi-monitor scenarios in the audit
  are skipped when the real configuration only has one existing animated
  wallpaper or one monitor; they are reported as skipped, never passed. The live
  interface is verified on Hyprland 0.57.2 with one monitor and AMD RADV; other
  compositors/hybrid GPU/multi-monitor setups share the code paths but are not
  manually verified here.
- Static startup/initial loading has a transient peak above 10 MiB (image decode
  and fit staging) while steady-state static idle is ~7–8 MiB; startup and
  transition peaks are reported separately in the README audit and are not
  hidden. Explicit GPU mode exceeds both budgets because of driver/LLVM pages.
- The daemon in `daemon run` detached mode discards subsequent stderr (startup
  errors use the readiness pipe; systemd captures logs); palette/theme failures
  remain visible through `status.last_pipeline`/events. Background hooks are
  bounded to 10 s and serialized under `publish_lock`, so a slow hook delays
  the next theme chain.
- Cross-process CLI vs daemon palette writes are not locked against each other
  (use one while a chain is in flight); `cache all` clears palette/poster caches
  but leaves `palette.json` and state.
- `packaging/aur/lugwall-bin` requires the published release asset for its
  `pkgver`; if that asset is absent, `setup.sh bin` fails before install.
- Quickshell integration is intentionally out of scope for this refactor and has
  **not** been adapted or tested against the finalized interface yet.

## Next Tasks / Handoff

Priority 1: adapt **Quickshell** (external client, not part of this repository)
to the finalized Lugwall daemon and IPC contract. Do not implement it here.
The next agent must:

1. Read `web/src/content/docs/reference/ipc.md` (and the ES mirror) and verify the
   contract against `crates/lugwall/src/ipc.rs` / `daemon/rpc.rs` before coding.
2. Use the production socket path `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`
   (fallback `$HOME/.cache/lugwall/lugwall.sock` if necessary); connect with
   JSON-RPC 2.0 newline-delimited requests, not a custom control protocol.
3. On startup call `status` (and `ping` for liveness) and subscribe with
   `events.subscribe`; treat `wallpaper.changed`, `palette.changed`,
   `theme.changed`, `pipeline.failed` and `engine.status_changed` as
   invalidations/updates, carrying monotonic `seq` ordering for chain events.
   Reconnect on EOF/error with bounded backoff and re-query `status` after
   reconnect; never assume events missed while disconnected are delivered.
4. Read effective animation settings from `status.animation` (or the
   `wallpaper.transition` reply) instead of maintaining a second transition
   table. Use `theme.get`/`theme.set` for light/dark override and
   `wallpaper.get/list` for assignments. Use `wallpaper.set`/`set_batch` for
   changes; treat `-32602` as bad input and `-32000`/`pipeline.failed` as engine
   failures with `data.stage`. `daemon.quit` shuts down the daemon — never send
   it from Quickshell except on an explicit user action.
5. Expect the global palette/templates to follow the **focused monitor's**
   active wallpaper; do not overwrite global palette JSON from an unfocused
   monitor or assume multi-monitor per-output palettes exist.
6. Keep the integration restart-safe: the daemon reconstructs state from
   `config.toml` and assignments, and a fresh daemon paints the active mapping at
   startup. Quickshell must not seed/overwrite existing assignments
   destructively (`only_if_missing` + successful assignment read first).
7. Validate the Quickshell change against the running daemon on this machine
   (workspace switches, static/dynamic wallpapers, light/dark toggle, daemon
   restart/connection loss) and document any client-visible contract additions
   in both EN/ES docs + changelog; do not claim adaptation without testing it.

Priority 2 (after Quickshell): add a live multi-monitor/multi-dynamic audit
configuration and exercise palette-focus behavior; consider a cap on detached
daemon stderr logging if diagnostics need to survive without systemd; keep
running the production audit before any deployment (`scripts/setup.sh ...`).

## Documentation rules

- Every new user-visible feature/fix gets documentation in the same change;
  public CLI/config/IPC changes update the matching reference page in both
  `web/src/content/docs/` and `web/src/content/docs/es/` (and
  `packaging/config.toml.example` for config keys).
- Internal changes altering module boundaries, invariants, tests or extension
  points update `docs/`; record only verified behavior and never document
  unimplemented functionality.
- `README.md` is public presentation plus only the latest delimited performance
  audit section; internal instructions belong in this file/`scripts/audit/README.md`.
- Changelog: Keep a Changelog sections under `## [Unreleased]`; keep EN/ES in
  sync; mark breaking changes; record only verified facts.
- Release docs: every page exists in EN and ES; add new pages to
  `web/astro.config.mjs` in both locales; use relative links; import images from
  `web/src/assets/` in MDX; never edit generated `web/dist/`, `web/.astro/` or
  generated `changelog.md`. `packaging/release.sh` and
  `packaging/aur/lugwall-git/PKGBUILD` install docs from
  `web/src/content/docs/`; keep them aligned. `bun run docs:build` must pass.

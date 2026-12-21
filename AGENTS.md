# Lugwall engineering guide

This repository contains the Lugwall Rust workspace, feature documentation in
`docs/`, and the public release documentation site in `web/`. Read this file
before changing code, scripts, packaging or documentation.

## Repository map

- `crates/lugwall-core` — configuration/XDG paths, shared render types
  (`Effect`, `Easing`, `Direction`, `TransitionSpec`), media hints.
- `crates/lugwall-wallpaper` — assignments, decoding/preparation, latest-wins
  transitions, native GIF/video playback, Hyprland workspace following and
  layer-shell presentation (CPU/`wl_shm` or optional Vulkan/DMA-BUF).
- `crates/lugwall-cpu` — CPU cover-fit and transition rendering.
- `crates/lugwall-gpu` — optional dynamically loaded Vulkan renderer.
- `crates/lugwall-colors` — palette extraction/JSON/cache, template engine,
  hooks and template catalog.
- `crates/lugwall` — application layer: workflow, daemon, IPC/events, state,
  pipeline, CLI and the single `lugwall` executable.
- `assets/templates/` — shipped example templates installed system-wide.
- `docs/` — feature-oriented contracts and expected behavior; see
  [docs/README.md](docs/README.md).
- `web/` — Astro Starlight release documentation (EN
  `web/src/content/docs/`, ES `web/src/content/docs/es/`).
- `scripts/audit/` — Python production audit against the real configuration and
  release binary; `scripts/setup.sh bin|git` — package build/audit/install/start;
  `scripts/setup_lugwall_git.sh` — local working-tree package deployment;
  `scripts/memory_regression.py` — strict live memory/playback probe.
- `packaging/` — `config.toml.example`, systemd unit, release script and
  `aur/lugwall-bin` / `aur/lugwall-git` PKGBUILDs.
- `CHANGELOG.md` — changelog source of truth; keep the Spanish translation in
  sync.

## Architectural principles and invariants

- Configuration and per-monitor assignment files are the source of truth. The
  daemon reconstructs state from them at startup; no assignment database or
  hidden state is added. Derived state is bounded (`state.json`, palette/cache/
  poster files).
- One `lugwall` executable: local CLI operations must keep working while the
  daemon is stopped; painting, playback, workspace following, runtime theme/
  animation changes and events require the daemon.
- The wallpaper subsystem owns media, transitions, buffers and presentation;
  the color subsystem owns extraction, palette JSON/cache and templates; the
  application layer wires them without adding desktop-specific knowledge.
  Integrations are `[templates.<name>]` entries/hooks — Lugwall must not know
  Quickshell, GTK, KDE, kitty, zellij, etc.
- Latest request wins per output. A new paint supersedes older pending media
  preparation and any active transition on that output; at most one active and
  one pending transition exist per output, with no FIFO animation queue and no
  concurrent occluded transition rendering. Other outputs progress
  independently.
- A superseded transition is discarded immediately and its frames, render
  targets, renderer job and stale playback references are released. Only the
  current transition computes frames; source/destination fitted frames may be
  reused across consecutive requests for that output. Track
  active/completed/discarded/failed/released counts and keep
  `started = completed + discarded + failed`, `released = started` at rest.
- Rendering has one presentation owner per output with one active transition;
  no competing presenters, framebuffer races, stale-transition resurrection or
  unbounded intermediate buffers.
- CLI/config owns user-facing animation settings (effect, duration, easing); the
  daemon applies the requested transition to future paints; the renderer
  executes it; latest-request-wins bounds transition work. Do not hardcode user
  choices/durations in daemon orchestration.
- Static idle must remain timer-free/no-render-loop, with no decoders, live
  frames, FFmpeg/Vulkan mappings or retained full frames. Full-frame caches are
  forbidden; decoded frames are released after use. `malloc_trim` runs only when
  all outputs are idle.
- Native GIF/video playback never spawns external players; decoder sessions are
  reference-counted by active transitions and the completed top layer, bounded
  to one in-flight frame, stopped promptly and joined off the paint path.
  Decoder/rewind/death errors surface explicitly and never freeze silently.
- `auto` graphics selects CPU/`wl_shm` for memory budgets; explicit `gpu` is
  opt-in and reports honest fallback/failure.
- Global `palette.json`/templates follow the focused monitor's committed
  wallpaper. Theme notices are coalesced latest-wins and obsolete generations
  are skipped before publish. Palette JSON + template outputs publish as one
  rollback-capable transaction; CLI local publish uses the same transaction.
- Shutdown/restart must always terminate active/pending transitions into
  terminal states, stop/reap playback, seal events, unlink the socket, and
  release the startup lock. `daemon restart` and `daemon quit` must not hang.
- Never leave a transition active after completion, discard or failure; all
  lifecycle counters must balance at rest.

## Configuration, paths and prefs

- Config `$XDG_CONFIG_HOME/lugwall/config.toml` (`~/.config/lugwall`);
  assignments `$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml`; cache
  `$XDG_CACHE_HOME/lugwall` (`palette.json`, `palette/`, `posters/`,
  `state.json`, optional `theme/`); runtime socket
  `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`.
- Shipped templates live in `assets/templates/`; user copies in
  `$XDG_CONFIG_HOME/lugwall/templates/`, system fallback via `$XDG_DATA_DIRS`.
  Seeding only happens when the user directory is absent and never overwrites.
- Prefer direct, simple ownership and bounded queues; locks ignore poisoning via
  `lugwall_wallpaper::locks` (no `.unwrap()` on shared locks).
- CLI changes stay minimal and preserve local commands. No new persistent
  database/state without a concrete requirement and docs.
- Never commit with a placeholder Git identity. Use the repository identity
  (`Ramon-Ariel-ET12 <128050805+Ramon-Ariel-ET12@users.noreply.github.com>`) and
  verify `git log --format='%an <%ae> | %cn <%ce>'` before pushing.
- User preference: after applying changes, build/install the latest
  `lugwall-git` package from the current working tree rather than leaving stale
  installed/target binaries running.

## Feature documentation rules

- `docs/` is organized around features and expected behavior, not internal
  implementation. Update the matching page under `docs/features/` when a
  feature contract or observable behavior changes (configuration, CLI/IPC,
  limits, interactions, failures, guarantees).
- Do **not** update feature docs merely because an internal function, struct,
  module, thread or file was renamed or reorganized. Source-code comments and
  Git history cover internal changes.
- Never document unimplemented behavior, placeholders or TODO prose.
- Public CLI/config/IPC changes also update the matching release reference in
  `web/src/content/docs/` and `web/src/content/docs/es/`, plus changelog
  entries in both languages and `packaging/config.toml.example` for config keys.
- Keep `README.md` focused on public presentation, installation, usage and only
  the latest delimited production audit section. Keep `AGENTS.md` concise and
  general, not a copy of the feature documentation.
- Release docs: every EN page needs an ES counterpart; add pages to
  `web/astro.config.mjs` in both locales; use relative links; never edit
  generated `web/dist/`, `web/.astro/` or generated `changelog.md`; run
  `bun run docs:build` before declaring documentation changes complete.
- Remove obsolete historical reports/implementation diaries rather than
  maintaining duplicate changelogs.

## Validation requirements

```bash
cargo fmt --all -- --check
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo build --release --locked -p lugwall --features live,gpu
python3 -m unittest discover -s scripts/audit -p 'test_*.py'
bash -n scripts/setup.sh scripts/setup_lugwall_git.sh
python3 scripts/audit/main.py          # production audit; needs live Hyprland
bun run docs:build                     # after web/ or changelog changes
```

Tests are hermetic except explicit live audit/memory scripts. Never silently
skip failures; report environment limitations. Packaging changes require
`makepkg --noconfirm` validation in an isolated directory without installing.

Performance acceptance on the reference 1920×1080 Hyprland/`auto` environment:
static steady-state peak RSS `< 10 MiB` (10,240 KiB), dynamic playback peak RSS
`< 70 MiB` (71,680 KiB). Report startup/transition peaks separately and never
hide them behind averages; dynamic playback is active work, not idle. Measure
GPU telemetry honestly and mark unavailable telemetry unavailable, never zero.
Production audit must use `./target/release/lugwall`, real config/wallpapers,
verify one daemon identity/health, restore the original workspace, and write
only the latest delimited README section.

Deployment: `scripts/setup.sh bin|git` validates the existing config, builds
the selected AUR package without installing, audits its exact candidate binary
first, then installs/verifies the installed binary and starts/verifies the
daemon. Never restart production with an unvalidated candidate; never overwrite
user configuration. On the developer machine the external `arch-setup` Hyprland
Lua config starts the daemon at session start with `exec-once` theme
`hl.exec_cmd("lugwall daemon run")`; keep that as the single autostart path
(systemd user unit disabled) rather than adding a competing autostart.

## Current limitations

- Static startup/initial-load and transition peaks exceed steady budgets
  transiently and are reported separately; static steady idle passes.
- Explicit GPU mode exceeds the memory budgets due to driver/LLVM pages.
- Live audit verification is on one Hyprland monitor with one animated
  wallpaper and AMD RADV; multi-monitor and multiple dynamic wallpapers are
  covered by deterministic tests but skipped/reported in the live audit when
  absent from the real configuration.
- Detached daemon stderr after readiness is discarded (systemd captures logs);
  failures remain observable through status/events/last_pipeline.
- Cross-process CLI vs daemon palette writes are not mutually locked.
- `lugwall-bin` requires the matching published release asset; `setup.sh bin`
  fails safely before install if it is absent.

## Next Tasks / Handoff

1. **Priority 1 — Quickshell client adaptation (external repository, not this
   one).** Adapt Quickshell to the finalized contract in
   [Daemon and clients](docs/features/daemon-and-clients.md) and the IPC
   reference (`web/src/content/docs/reference/ipc.md` + ES mirror):
   - connect to `$XDG_RUNTIME_DIR/lugwall/lugwall.sock` using newline JSON-RPC
     2.0, verify liveness with `ping`/`status`, subscribe after initial status;
   - reconnect with bounded backoff on EOF/error and re-query `status`; treat
     `wallpaper.changed`/`palette.changed`/`theme.changed`/`pipeline.failed` as
     invalidations with monotonic `seq`; never assume missed events replay;
   - read effective animation settings from `status.animation` or
     `wallpaper.transition`; use `theme.get/set`, `wallpaper.get/list/set/
     set_batch`; never send `daemon.quit` except on explicit user action;
   - follow focused-monitor palette policy and restart-safe, non-destructive
     assignment seeding (`only_if_missing` after a successful assignment read);
   - validate against the running daemon (radpid/concurrent workspace switches,
     static/dynamic wallpapers, light/dark toggle, daemon restart/connection
     loss) and update EN/ES docs + changelog for any public contract additions.
     Do not claim adaptation without live testing.
2. **Priority 2 — Multi-monitor/multi-dynamic audit coverage.** Extend the real
   audit configuration/run to exercise focused-monitor palette switching,
   per-output latest-wins transitions and dynamic→dynamic transitions with at
   least two animated wallpapers; verify transition stress metrics (max active
   per output and discarded counts) remain bounded.
3. **Priority 3 — Diagnostics hardening.** Consider persistent/bounded daemon
   stderr capture for detached mode and cross-process palette publication
   locking if observed failures justify them; always rerun the production audit
   before deployment.

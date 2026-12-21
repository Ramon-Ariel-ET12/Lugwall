# Production performance audit

This audit drives the release executable (`./target/release/lugwall`) against the
developer's real `~/.config/lugwall/config.toml` and configured wallpapers. It
never substitutes mock backends, generated fixtures, debug builds or a separate
benchmark binary.

## Run

```bash
# Build the production executable first (the packaged feature set):
cargo build --release --locked -p lugwall --features live,gpu

# The audit stops a running daemon, starts the release daemon, runs the
# scenarios, restores the original workspace and leaves a healthy daemon
# running only when the audit passes.
python3 scripts/audit/main.py
```

Useful options:

```bash
python3 scripts/audit/main.py --no-readme                 # do not update README.md
python3 scripts/audit/main.py --leave-stopped             # stop the daemon afterwards
python3 scripts/audit/main.py --static-idle-seconds 30
python3 scripts/audit/main.py --dynamic-seconds 20
python3 scripts/audit/main.py --binary /path/to/target/release/lugwall
```

The run requires a live Hyprland session (`hyprctl`), the configured wallpapers
to exist on disk, Python 3.11+, and no other Lugwall daemon left running (the
script stops one safely through the production IPC `daemon.quit` call).

## Acceptance criteria

| Scenario | Threshold |
|---|---:|
| Static wallpaper steady-state peak RSS | `< 10 MiB` (10,240 KiB) |
| Dynamic wallpaper steady-state playback peak RSS | `< 70 MiB` (71,680 KiB) |

RSS is read from `/proc/<pid>/status`; PSS and USS are sampled from
`smaps_rollup` and reported separately. Every sample window checks peak and
growth, never averages. Static startup and transition peaks are reported
separately from steady-state windows (and never hidden). The audit fails on
threshold violations, daemon crashes/unreachable IPC, wrong presented wallpaper
after a switch, stale transitions, resource retention after returning to static,
or config/assignment files changed by the audit.

## Scenarios

- **A. Static** — fresh daemon startup on a configured static wallpaper
  (startup loss recorded from process appearance), steady-state idle, switches
  through several configured static workspaces, then static idle again.
- **B. Dynamic** — activates a configured GIF/video, verifies real advancing
  playback (decoder sessions, decoded/presented frames, screen change when
  `grim` is available), continuous playback window, dynamic/static switches,
  decoder/FFmpeg release back to static, and leaves the dynamic wallpaper active.
- **C. Mixed** — static→static, static→dynamic, dynamic→static, dynamic→dynamic
  when more than one animated wallpaper is configured, a rapid mixed burst of
  more than 10 workspace requests exercising concurrent transitions and
  oldest-active eviction under the global limit of 10 (reporting max active,
  completed, discarded, released and failed transition counts), and cleanup back
  to static.
- **D. Idle** — static idle after the mixed workload with no decoder, live frame,
  FFmpeg/Vulkan mapping or active transition retained; active dynamic playback is
  reported separately as a non-idle state.

Unsupported sub-scenarios (for example multi-monitor when only one monitor has
assignments, or dynamic→dynamic with one animated wallpaper) are listed
explicitly in the report as skipped.

## Modules

- `config.py` — config/assignment parsing, binary verification, monitor and
  hardware discovery.
- `daemon.py` — process discovery/identity, production daemon start/stop and
  JSON-RPC client.
- `workspace.py` — Hyprland workspace focus/restore and presentation checks.
- `metrics.py` — continuous `/proc/<pid>` CPU/RSS/PSS/USS/mapping sampling and
  window aggregation.
- `gpu.py` — vendor-neutral GPU telemetry detection (nvidia-smi, amdgpu sysfs,
  intel_gpu_top; unavailable telemetry is reported, never fabricated).
- `scenarios.py` — the static/dynamic/mixed/idle scenarios and acceptance checks.
- `report.py` — renders the latest result into the delimited section in
  `README.md` (`<!-- performance-audit:start -->` / `end`); no historical result
  files are kept.
- `main.py` — CLI, safe cleanup, signal handling and README update.

Unit tests for pure parsing/metrics/report helpers run without a compositor:

```bash
python3 -m unittest discover -s scripts/audit -p 'test_*.py'
```

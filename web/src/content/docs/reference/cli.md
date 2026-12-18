---
title: CLI
description: Local palette and template commands, plus the daemon commands served over JSON-RPC.
---

`wallflux` has two kinds of commands: **local** ones that run in your process and
need no daemon (palette generation, JSON export, template rendering and the
template catalog, configuration reads), and **daemon** ones that speak JSON-RPC
to the daemon (painting, previews, the light/dark override, status, cache and
events).

`wallflux` is the interface, including the daemon's lifecycle. There is no second
executable: the daemon is `wallflux` running in its hidden `wallflux __daemon`
mode, as an independent process with no public commands of its own. You never need
to call that mode directly: `wallflux daemon run` starts it, `wallflux daemon
restart` replaces it, `wallflux daemon stop` ends it.

Exit codes: `0` success, `1` engine error, `2` usage error, `3` daemon
unreachable. `--json` prints raw JSON replies for commands (streaming `events`
always prints one notification per line).

## Wallpapers (daemon)

```bash
wallflux set ~/walls/hero.jpg                # paint + palette + JSON + templates
wallflux set ~/walls/hero.jpg -m DP-1 -w 3   # a specific output and workspace
wallflux set ~/walls/hero.jpg --wallpaper-only   # paint only, no palette
wallflux wallpaper set …                     # the same, explicit form
wallflux wallpaper get [-m DP-1] [-w 3]
wallflux wallpaper list
wallflux wallpaper preview ~/walls/other.jpg [-m DP-1]
wallflux wallpaper preview-clear [-m DP-1]
wallflux wallpaper transition [NAME] [--easing CURVE]   # no arguments: print both
```

`--only-if-missing` makes `set` a no-op for a workspace that already has an
assignment, which is what a seeding sweep needs. The CLI has no batch verb;
programmatic clients update a monitor's full slot set with the
[`wallpaper.set_batch` IPC method](../../reference/ipc/#methods).

`wallpaper transition` accepts `slide`, `fade`, `zoom`, `blur`, `wipe`, `circle`,
`split` or `none` (alias `cut`), and `--easing` accepts `linear`, `ease-in`,
`ease-out` or `ease-in-out`. Either option can be passed alone.

## Palette (local)

```bash
wallflux palette generate ~/walls/hero.jpg    # extract, export JSON, render
wallflux palette generate --color '#4a7ebb'   # from a color, no image
wallflux palette generate ~/walls/hero.jpg --mode light --no-cache --no-templates
wallflux palette show                          # the exported palette
wallflux palette show --mode light             # the other assignment
wallflux palette show --path /tmp/palette.json
wallflux palette render 'bg={{ colors.background.hex }}'
```

`palette generate` writes `~/.cache/wallflux/palette.json` and then renders every
configured template. `--no-templates` stops after the export.

## Templates (local)

```bash
wallflux template list                  # what renders where, and from which file
wallflux template list --defaults       # + the available system examples
wallflux template render                # re-render from palette.json
wallflux template render gtk3 waybar    # only those entries
wallflux template render --palette /tmp/palette.json
wallflux template init                  # copy the defaults (never overwrites)
wallflux template init --force
wallflux template restore gtk3          # put one default back (entry or file name)
```

## Theme (daemon)

```bash
wallflux theme get            # variant, override, variant_mode
wallflux theme set dark       # explicit, persisted across restarts
wallflux theme set light
wallflux theme set auto       # back to [theme] variant_mode
```

## Daemon

```bash
wallflux daemon run            # start detached; exits once the daemon reports ready
wallflux daemon start          # alias of run
wallflux daemon run --foreground   # stay attached (the user unit, debugging)
wallflux daemon restart        # stop if running, then start
wallflux daemon status
wallflux daemon stop
wallflux status                # engines, graphics backend, degraded state, last chain
wallflux reload                # re-read config.toml and repaint
wallflux events [--event palette.changed]
```

Why a separate process at all: the wallpaper has to outlive the command that set
it, animate its transitions, own one layer-shell surface per output on the thread
that created them, and keep `mpvpaper` children. Everything else runs in your
process. There is only one executable: the daemon is `wallflux` running in its
hidden `__daemon` mode, so the process is still identifiable —
`pgrep -af 'wallflux __daemon'`, `systemctl --user status wallflux`. That internal
mode takes transport options only (`--foreground`, `--socket`, `--config`,
`--state`); the CLI is the command surface, and the user unit invokes
`/usr/bin/wallflux __daemon --foreground` directly.

## Cache and configuration (daemon / local)

```bash
wallflux cache info
wallflux cache clear palette|posters|all
wallflux config get            # every key with its origin
wallflux config get palette.scheme
wallflux config path           # the configuration file in use
```

`wallflux status` also prints the wallpaper backend (`wayland` or `null`) and a
`graphics:` line with the selected renderer,
device and presentation method; `--json` returns the full `graphics` object
documented in the [IPC reference](../../reference/ipc/#methods).

## Global flags

```bash
wallflux --json …              # raw JSON replies
wallflux --config /path/config.toml …
wallflux --socket /path/wallflux.sock …
```

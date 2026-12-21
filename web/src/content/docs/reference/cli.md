---
title: CLI
description: Local palette and template commands, plus the daemon commands served over JSON-RPC.
---

`lugwall` has two kinds of commands: **local** ones that run in your process and
need no daemon (palette generation, JSON export, template rendering and the
template catalog, configuration reads), and **daemon** ones that speak JSON-RPC
to the daemon (painting, previews, the light/dark override, status, cache and
events).

`lugwall` is the interface, including the daemon's lifecycle. There is no second
executable: the daemon is `lugwall` running in its hidden `lugwall __daemon`
mode, as an independent process with no public commands of its own. You never need
to call that mode directly: `lugwall daemon run` starts it, `lugwall daemon
restart` replaces it, `lugwall daemon stop` ends it.

Exit codes: `0` success, `1` engine error, `2` usage error, `3` daemon
unreachable. `--json` prints raw JSON replies for commands (streaming `events`
always prints one notification per line).

## Wallpapers (daemon)

```bash
lugwall set ~/walls/hero.jpg                # paint + palette + JSON + templates
lugwall set ~/walls/hero.jpg -m DP-1 -w 3   # a specific output and workspace
lugwall set ~/walls/hero.jpg --wallpaper-only   # paint only, no palette
lugwall wallpaper set …                     # the same, explicit form
lugwall wallpaper get [-m DP-1] [-w 3]
lugwall wallpaper list
lugwall wallpaper preview ~/walls/other.jpg [-m DP-1]
lugwall wallpaper preview-clear [-m DP-1]
lugwall wallpaper transition [NAME] [--easing CURVE] [--duration-ms MS]   # no arguments: print all
```

`--only-if-missing` makes `set` a no-op for a workspace that already has an
assignment, which is what a seeding sweep needs. The CLI has no batch verb;
programmatic clients update a monitor's full slot set with the
[`wallpaper.set_batch` IPC method](../../reference/ipc/#methods).

`wallpaper transition` accepts `slide`, `fade`, `zoom`, `blur`, `wipe`, `circle`,
`split` or `none` (alias `cut`), `--easing` accepts `linear`, `ease-in`,
`ease-out` or `ease-in-out`, and `--duration-ms`/`--duration` accepts an integer
`50..=2000`. Any option can be passed alone; the daemon validates all values
atomically, applies them to future transitions, persists them to `config.toml`,
and returns `{transition, easing, duration_ms}`.

## Palette (local)

```bash
lugwall palette generate ~/walls/hero.jpg    # extract, export JSON, render
lugwall palette generate --color '#4a7ebb'   # from a color, no image
lugwall palette generate ~/walls/hero.jpg --mode light --no-cache --no-templates
lugwall palette show                          # the exported palette
lugwall palette show --mode light             # the other assignment
lugwall palette show --path /tmp/palette.json
lugwall palette render 'bg={{ colors.background.hex }}'
```

`palette generate` writes `~/.cache/lugwall/palette.json` and then renders every
configured template. `--no-templates` stops after the export.

## Templates (local)

```bash
lugwall template list                  # what renders where, and from which file
lugwall template list --defaults       # + the available system examples
lugwall template render                # re-render from palette.json
lugwall template render gtk3 waybar    # only those entries
lugwall template render --palette /tmp/palette.json
lugwall template init                  # copy the defaults (never overwrites)
lugwall template init --force
lugwall template restore gtk3          # put one default back (entry or file name)
```

## Theme (daemon)

```bash
lugwall theme get            # variant, override, variant_mode
lugwall theme set dark       # explicit, persisted across restarts
lugwall theme set light
lugwall theme set auto       # back to [theme] variant_mode
```

## Daemon

```bash
lugwall daemon run            # start detached; exits once the daemon reports ready
lugwall daemon start          # alias of run
lugwall daemon run --foreground   # stay attached (the user unit, debugging)
lugwall daemon restart        # stop if running, then start
lugwall daemon status
lugwall daemon stop
lugwall status                # engines, graphics backend, degraded state, last chain
lugwall reload                # re-read config.toml and repaint
lugwall events [--event palette.changed]
```

Why a separate process at all: the wallpaper has to outlive the command that set
it, animate its transitions, own one layer-shell surface per output on the thread
that created them, and keep native playback decoder threads. Everything else runs in your
process. There is only one executable: the daemon is `lugwall` running in its
hidden `__daemon` mode, so the process is still identifiable —
`pgrep -af 'lugwall __daemon'`, `systemctl --user status lugwall`. That internal
mode takes transport options only (`--foreground`, `--socket`, `--config`,
`--state`); the CLI is the command surface, and the user unit invokes
`/usr/bin/lugwall __daemon --foreground` directly.

## Cache and configuration (daemon / local)

```bash
lugwall cache info
lugwall cache clear palette|posters|all
lugwall config get            # every key with its origin
lugwall config get palette.scheme
lugwall config path           # the configuration file in use
```

`lugwall status` also prints the wallpaper backend (`wayland` or `null`) and a
`graphics:` line with the selected renderer,
device and presentation method; `--json` returns the full `graphics` object
documented in the [IPC reference](../../reference/ipc/#methods).

## Global flags

```bash
lugwall --json …              # raw JSON replies
lugwall --config /path/config.toml …
lugwall --socket /path/lugwall.sock …
```

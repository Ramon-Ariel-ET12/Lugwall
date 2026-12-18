---
title: Configuration
description: Every config.toml key, its default, and the environment variables that override it.
---

One file: `$XDG_CONFIG_HOME/wallflux/config.toml` (default
`~/.config/wallflux/config.toml`). `$WALLFLUX_CONFIG` overrides the path. A
missing file means the documented defaults, so a two-line configuration is
valid.

Paths: a leading `~` is expanded against `$HOME`, an absolute path is kept, and a
relative path is resolved against the directory holding `config.toml`.

:::note
Unknown keys are ignored so an old configuration keeps loading. Values the
loader validates (for example `palette.contrast`) are errors, and
`duration_ms` is clamped to 50..2000. A template name without `input_path` may
only contain letters, digits and `_` because it is also the catalog lookup key;
a path-like name requires `input_path`. Use `wallflux config get <key>` to see
the effective value and where it came from.
:::

`wallflux config get [key]` prints every effective value with its origin
(`file:…`, `env`, `default`); an unknown key is an error (exit 2).
`WALLFLUX_TEMPLATES_DIR` changes the effective `theme.templates_dir` value, but
that override is shown with `default` or `file:…` origin rather than `env`.

## Reference

```toml
[wallpaper]
# dir = "~/.config/wallflux/wallpapers"   # assignment files, one per monitor
preload_threads = 0                       # 0 = one per CPU
transition = "slide"                      # slide | fade | zoom | blur | wipe | circle | split | none
                                           # none accepts the alias cut
duration_ms = 200                         # 50..2000 ms
easing = "ease-out"                       # linear | ease-in | ease-out | ease-in-out

[graphics]
backend = "auto"                          # auto | cpu | gpu

[palette]
scheme = ""                               # "" = default; vibrant | expressive
                                          # | neutral | monochrome
contrast = 0.0                            # -1.0 .. 1.0
cache = true                              # content-addressed palette cache

[theme]
variant_mode = "auto"                     # auto | dark | light
# templates_dir = "~/.config/wallflux/templates"

[templates.<name>]
input_path = "…"   # optional; by default the name is looked up in the catalog
output_path = "…"  # optional; omitted = include-only partial
index = 0          # render order, lower first, ties by name
in_place = false   # keep the inode so a file watcher keeps its watch
pre_hook = "…"     # sh -c, before the write, when the bytes changed
post_hook = "…"    # sh -c, after the write, when the bytes changed
```

`variant_mode` decides which assignment the palette uses:

- `auto` follows the image: a bright image yields the light assignment, a dark
  one the dark assignment.
- `dark` / `light` force one assignment regardless of the image.

An explicit `wallflux theme set dark|light` (served by the daemon) overrides
`variant_mode` until `wallflux theme set auto`; it is persisted in
`~/.cache/wallflux/state.json`.

## Environment overrides

| Variable | Effect |
|---|---|
| `WALLFLUX_CONFIG` | Configuration file path. |
| `WALLFLUX_TRANSITION` | `slide` \| `fade` \| `zoom` \| `blur` \| `wipe` \| `circle` \| `split` \| `none` (alias `cut`). |
| `WALLFLUX_EASING` | `linear` \| `ease-in` \| `ease-out` \| `ease-in-out`. |
| `WALLFLUX_GRAPHICS_BACKEND` | `auto` \| `cpu` \| `gpu`. |
| `WALLFLUX_VARIANT_MODE` | `auto` \| `dark` \| `light`. |
| `WALLFLUX_WALLPAPER_DIR` | Wallpapers directory. |
| `WALLFLUX_TEMPLATES_DIR` | User template directory. |
| `WALLFLUX_SYSTEM_TEMPLATES_DIR` | Colon-separated list that replaces the system template directories (for unpackaged installs). |
| `WALLFLUX_SETTLE_MS` | Settle window in milliseconds for post-switch re-asserts (default `500`); passes are spaced by half this value. |
| `WALLFLUX_DEBUG` | Trace engine decisions and animation metrics on stderr. |

`WALLFLUX_IMAGE` and `WALLFLUX_WALLPAPER` are not configuration inputs: Wallflux
sets them for hook processes to the palette source path or color.

`transition` is the animation of every paint: an explicit `wallflux set`, a
preview, and a workspace switch. One switch is one paint — a client that
re-applies the palette by calling `set` again would replay the animation after
the workspace had changed, so the palette has to be regenerated with
`wallflux palette generate`, which writes the JSON and templates without
painting.

`easing` is applied to the normalized progress before any effect renders a
frame. `ease-out` (the default) is the cubic ease-out used by earlier releases;
`ease-in-out` is symmetric, and `linear` disables the curve.

`duration_ms` controls the animation timeline only; effect preparation and
synchronous backend submission add to completion latency. See
[Transitions](../../guides/wallpapers/#transitions) for the timing model.

`graphics.backend` selects wallpaper rendering and presentation:

- `auto` (default) uses the GPU backend only when hardware rendering **and**
  DMA-BUF presentation without a CPU round trip are available. Otherwise it uses the CPU
  backend and records why in `wallflux status --json` (`graphics.fallback_reason`).
- `cpu` forces the CPU renderer and never initializes Vulkan.
- `gpu` requires a hardware GPU; initialization failure is a startup error.
  When the compositor shares no usable DMA-BUF format it still renders on the
  GPU and presents through `wl_shm` readback, reported in `graphics.presentation`.

Palette extraction and image decoding stay on the CPU for both backends. The
graphics backend is chosen when the daemon starts; `wallflux reload` does not
replace it and refuses a changed `[wallpaper] dir` ("changing [wallpaper] dir
requires a daemon restart"). Restart the daemon after changing either key. See
[Hardware acceleration](../../guides/wallpapers/#hardware-acceleration).

:::caution
`pre_hook` and `post_hook` run with `sh -c` from the directory holding
`config.toml` and time out after 10 seconds; timed-out hooks have their process
group killed. `{{ image }}`/`{{ wallpaper }}` are passed via
`$WALLFLUX_IMAGE`/`$WALLFLUX_WALLPAPER` environment expansions, not spliced
into shell source. Hook stdout is discarded and stderr is bounded to 64 KiB; a
`shell_quote` filter is available for other untrusted values. Hooks fire only
when the rendered bytes change, but a slow hook delays the next publish.
:::

`XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_DIRS` and `XDG_RUNTIME_DIR` are
honoured as usual (the system template directories come from `XDG_DATA_DIRS`,
default `/usr/local/share:/usr/share`).

Wallpaper dir, per-monitor assignment files, the palette cache, the palette JSON,
the state file and the template directories can all be overridden through these
variables or the keys above; nothing is hard-coded to `/usr/share`.

## Files Wallflux writes

| Path | Content |
|---|---|
| `$XDG_CONFIG_HOME/wallflux/wallpapers/<monitor>.toml` | Workspace → wallpaper path. |
| `$XDG_CACHE_HOME/wallflux/palette.json` | The exported palette document. |
| `$XDG_CACHE_HOME/wallflux/palette/<digest>.json` | Palette cache entries. |
| `$XDG_CACHE_HOME/wallflux/posters/` | First frames of animated wallpapers. |
| `$XDG_CACHE_HOME/wallflux/state.json` | Variant, explicit override, event sequence, last chain. |
| `$XDG_CONFIG_HOME/wallflux/templates/` | First-run copies of the default templates (`wallflux template init` or daemon seeding). |
| Paths of your `[templates.<name>]` entries | The rendered files. |

Nothing is written outside the user's own XDG directories, except the
`output_path`s in the configuration.

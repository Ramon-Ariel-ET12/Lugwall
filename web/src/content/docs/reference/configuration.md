---
title: Configuration
description: Every config.toml key, its default, and the environment variables that override it.
---

One file: `$XDG_CONFIG_HOME/lugwall/config.toml` (default
`~/.config/lugwall/config.toml`). `$LUGWALL_CONFIG` overrides the path. A
missing file means the documented defaults, so a two-line configuration is
valid.

Paths: a leading `~` is expanded against `$HOME`, an absolute path is kept, and a
relative path is resolved against the directory holding `config.toml`.

:::note
Unknown keys are ignored so an old configuration keeps loading. Values the
loader validates (for example `palette.contrast`) are errors, and
`duration_ms` is clamped to 50..2000. A template name without `input_path` may
only contain letters, digits and `_` because it is also the catalog lookup key;
a path-like name requires `input_path`. Use `lugwall config get <key>` to see
the effective value and where it came from.
:::

`lugwall config get [key]` prints every effective value with its origin
(`file:…`, `env`, `default`); an unknown key is an error (exit 2).
`LUGWALL_TEMPLATES_DIR` changes the effective `theme.templates_dir` value, but
that override is shown with `default` or `file:…` origin rather than `env`.

## Reference

```toml
[wallpaper]
# dir = "~/.config/lugwall/wallpapers"   # assignment files, one per monitor
preload_threads = 0                       # accepted for compatibility; pixel preloading disabled
transition = "slide"                      # slide | fade | zoom | blur | wipe | circle | split | none
                                           # none accepts the alias cut
duration_ms = 600                         # 50..2000 ms
easing = "ease-in-out"                    # linear | ease-in | ease-out | ease-in-out

[graphics]
backend = "auto"                          # auto | cpu | gpu

[palette]
scheme = ""                               # "" = default; vibrant | expressive
                                          # | neutral | monochrome
contrast = 0.0                            # -1.0 .. 1.0
cache = true                              # content-addressed palette cache

[theme]
variant_mode = "auto"                     # auto | dark | light
# templates_dir = "~/.config/lugwall/templates"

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

An explicit `lugwall theme set dark|light` (served by the daemon) overrides
`variant_mode` until `lugwall theme set auto`; it is persisted in
`~/.cache/lugwall/state.json`.

## Environment overrides

| Variable | Effect |
|---|---|
| `LUGWALL_CONFIG` | Configuration file path. |
| `LUGWALL_TRANSITION` | `slide` \| `fade` \| `zoom` \| `blur` \| `wipe` \| `circle` \| `split` \| `none` (alias `cut`). |
| `LUGWALL_EASING` | `linear` \| `ease-in` \| `ease-out` \| `ease-in-out`. |
| `LUGWALL_DURATION_MS` | Visible animation duration in milliseconds, integer `50`..`2000`. |
| `LUGWALL_GRAPHICS_BACKEND` | `auto` \| `cpu` \| `gpu`. |
| `LUGWALL_VARIANT_MODE` | `auto` \| `dark` \| `light`. |
| `LUGWALL_WALLPAPER_DIR` | Wallpapers directory. |
| `LUGWALL_TEMPLATES_DIR` | User template directory. |
| `LUGWALL_SYSTEM_TEMPLATES_DIR` | Colon-separated list that replaces the system template directories (for unpackaged installs). |
| `LUGWALL_SETTLE_MS` | Settle window in milliseconds for post-switch re-asserts (default `500`); passes are spaced by half this value. |
| `LUGWALL_DEBUG` | Trace engine decisions and animation metrics on stderr. |

`LUGWALL_IMAGE` and `LUGWALL_WALLPAPER` are not configuration inputs: Lugwall
sets them for hook processes to the palette source path or color.

`transition` is the animation of every paint: an explicit `lugwall set`, a
preview, and a workspace switch. One switch is one paint — a client that
re-applies the palette by calling `set` again would replay the animation after
the workspace had changed, so the palette has to be regenerated with
`lugwall palette generate`, which writes the JSON and templates without
painting.

Every accepted workspace change starts its own transition as soon as its media
is ready; a newer change does not cancel, restart or reset a previously started
transition. Up to 10 transitions are active globally by default. At that limit
the oldest active transition is discarded immediately and the new one starts;
other active transitions keep progressing and release their resources on
completion. There is no FIFO animation queue. See
[Concurrent transitions](../../guides/wallpapers/#concurrent-transitions).

`easing` is applied to the normalized progress before any effect renders a
frame. The default is the symmetric cubic `ease-in-out`; `ease-out` keeps the
cubic ease-out used by earlier releases, `ease-in` accelerates, and `linear`
disables the curve. Existing explicit `easing`/`duration_ms` values in
`config.toml` are preserved.

`duration_ms` controls the animation timeline only; effect preparation and
synchronous backend submission add to completion latency. The default is
`600 ms` so every effect and easing curve remains visible during workspace
navigation. `wallpaper.transition` at runtime persists `transition`, `easing`
and `duration_ms` back to `config.toml` atomically, preserving comments and
unrelated keys. See [Transitions](../../guides/wallpapers/#transitions) for the
timing model.

`graphics.backend` selects wallpaper rendering and presentation:

- `auto` (default) uses the memory-efficient CPU renderer and presents through
  `wl_shm`. Loading a Vulkan driver costs roughly 30 MiB of shared library pages
  before any image is decoded, which would break the static memory budget;
  hardware Vulkan is an explicit opt-in.
- `cpu` forces the CPU renderer and never initializes Vulkan.
- `gpu` requires a build with the `gpu` feature and a hardware GPU;
  initialization failure is a startup error. When the compositor shares no
  usable DMA-BUF format it still renders on the GPU and presents through
  `wl_shm` readback, reported in `graphics.presentation`. A build with only
  `--features live` presents CPU frames through `wl_shm`; packaged builds use
  `live,gpu`.

Palette extraction and image decoding stay on the CPU for both backends. The
graphics backend is chosen when the daemon starts; `lugwall reload` does not
replace it and refuses a changed `[wallpaper] dir` ("changing [wallpaper] dir
requires a daemon restart"). Restart the daemon after changing either key. See
[Hardware acceleration](../../guides/wallpapers/#hardware-acceleration).

:::caution
`pre_hook` and `post_hook` run with `sh -c` from the directory holding
`config.toml` and time out after 10 seconds; timed-out hooks have their process
group killed. `{{ image }}`/`{{ wallpaper }}` are passed via
`$LUGWALL_IMAGE`/`$LUGWALL_WALLPAPER` environment expansions, not spliced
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

## Files Lugwall writes

| Path | Content |
|---|---|
| `$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml` | Workspace → wallpaper path. |
| `$XDG_CACHE_HOME/lugwall/palette.json` | The exported palette document. |
| `$XDG_CACHE_HOME/lugwall/palette/<digest>.json` | Palette cache entries. |
| `$XDG_CACHE_HOME/lugwall/posters/` | First frames of animated wallpapers. |
| `$XDG_CACHE_HOME/lugwall/state.json` | Variant, explicit override, event sequence, last chain. |
| `$XDG_CONFIG_HOME/lugwall/templates/` | First-run copies of the default templates (`lugwall template init` or daemon seeding). |
| Paths of your `[templates.<name>]` entries | The rendered files. |

Nothing is written outside the user's own XDG directories, except the
`output_path`s in the configuration.

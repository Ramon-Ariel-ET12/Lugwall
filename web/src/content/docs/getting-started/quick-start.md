---
title: Quick start
description: Paint a wallpaper, generate a palette and render your first template.
---

This walkthrough assumes Wallflux is installed and you are in a Wayland session.
Live pixels need Hyprland (or another wlroots compositor with
`zwlr_layer_shell_v1`); everything else works without a compositor.

## 1. Start the daemon

```bash
wallflux daemon run     # returns once the daemon reports ready
wallflux status
```

```text
wallflux 0.2.3 · daemon up 12s · degraded: false
wallpaper: ready (wayland)
graphics: cpu · presentation: wl_shm
color: ready
theme: ready
last pipeline seq: 0
```

`daemon run` (alias `start`) starts the daemon detached from the same `wallflux`
executable. `wallflux status` reports `degraded: true` when no compositor is
available, the selected wallpaper backend in parentheses (`wayland` or `null`),
and a `graphics:` line with the active renderer and presentation method (on a
hardware GPU it can read `gpu (...) · presentation: dmabuf (explicit sync)`).

## 2. Paint a wallpaper

```bash
wallflux set ~/walls/hero.jpg
```

One call paints the image, extracts a palette, writes
`~/.cache/wallflux/palette.json` and renders every configured template. A fresh
configuration has no template entries, so the first run only paints and exports
the palette.

Assign a specific output or workspace with `-m` and `-w`:

```bash
wallflux set ~/walls/hero.jpg -m DP-1 -w 3
wallflux wallpaper get -m DP-1
```

## 3. Render a template

`config.toml` starts empty. Declare the files you want Wallflux to write:

```toml
[templates.gtk3]
output_path = "~/.config/gtk-3.0/gtk.css"
```

```bash
wallflux template init          # copy the default examples, never overwrites
wallflux template list          # entries, resolved source, destination
wallflux template render        # re-render from the current palette.json
```

:::tip
`wallflux template init` copies the shipped examples into
`~/.config/wallflux/templates/`. Edit or delete your copies freely; a missing
copy falls back to the installed default.
:::

## 4. Work without the daemon

Palette generation, JSON export and template rendering are local commands:

```bash
wallflux palette generate ~/walls/hero.jpg   # extract + export + render
wallflux palette show                        # print the exported palette
wallflux palette render 'bg={{ colors.background.hex }}'
wallflux palette generate --color '#4a7ebb' --no-templates
```

## Next steps

- [Wallpapers](../../guides/wallpapers/) — assignments, transitions, animated
  wallpapers and workspace switching.
- [Templates](../../guides/templates/) — context, filters, hooks and the lookup
  order.
- [Configuration reference](../../reference/configuration/) — every key,
  default and environment override.

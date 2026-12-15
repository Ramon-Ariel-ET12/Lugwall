---
title: Wallpapers
description: Assign, paint and preview wallpapers per monitor and workspace.
---

The wallpaper engine answers one question: *which image is on screen on this
output, and what does it look like*. It owns the layer-shell surfaces, decodes
and cover-fits still images, animates transitions, and follows workspace
switches through the compositor.

## Assignments

Every paint stores an assignment, one TOML file per monitor:

```toml
# ~/.config/wallflux/wallpapers/DP-1.toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/walls/forest.png"
```

```bash
wallflux set ~/walls/hero.jpg                 # default workspace 1, first monitor
wallflux set ~/walls/hero.jpg -m DP-1 -w 3    # a specific output and workspace
wallflux wallpaper get -m DP-1 -w 3
wallflux wallpaper list
```

A workspace with no assignment keeps whatever is already on screen. The daemon
does not guess another workspace's image, because that would flash the wrong
wallpaper during a compositor animation.

The assignment directory is `[wallpaper] dir`
(`$XDG_CONFIG_HOME/wallflux/wallpapers` by default). Writes are atomic.

## What one `set` does

```text
paint the wallpaper
  → extract a palette
    → write palette.json
      → render every configured template
```

`wallflux set --wallpaper-only` stops after painting. `--only-if-missing` makes
the call a no-op for a workspace that already has an assignment, which is what a
seeding sweep needs.

:::caution
A second `set` is a second paint, including the transition. To refresh colors
after a workspace switch, run `wallflux palette generate`: it regenerates the
JSON and templates without painting again.
:::

## Previews

```bash
wallflux wallpaper preview ~/walls/other.jpg -m DP-1   # not persisted
wallflux wallpaper preview-clear -m DP-1               # restore the assignment
```

## Transitions

```toml
[wallpaper]
transition = "slide"   # slide | fade | zoom | blur | wipe | circle | split | none (alias: cut)
duration_ms = 200      # 50..2000
easing = "ease-out"    # linear | ease-in | ease-out | ease-in-out
```

`transition` is the animation of every paint: an explicit `set`, a preview and a
workspace switch. `wallflux wallpaper transition [NAME]` prints or changes the
running daemon's transition; add `--easing CURVE` (or pass only `--easing`) to
change the progress curve. Without either option it prints both values, and the
configuration file is the persistent source.

The effects are:

- `slide`: moves the outgoing frame out while the new one enters. Direction
  follows workspace order.
- `fade`: crossfades old and new.
- `zoom`: slightly enlarges the outgoing frame around the centre while fading in
  the new one.
- `blur`: progressively blurs the outgoing frame (a coarse box blur prepared
  once per transition) and fades to the new one.
- `wipe`: reveals the new frame across a moving boundary from one edge.
  Direction follows workspace order.
- `circle`: reveals the new frame through a circle expanding from the centre.
- `split`: reveals the new frame through two moving sections from opposite
  sides; direction swaps the sides the two bands open from.
- `none` (alias `cut`): draws the new frame in one step, with no animation.

`easing` defaults to the cubic `ease-out` used by earlier releases; `ease-in`,
`ease-in-out` and `linear` are also available.

`duration_ms` controls the animation timeline, not a hard end-to-end deadline:

- **Preparation:** effect setup (the blur buffer and lookup tables) runs before
  the animation clock starts and adds to total latency.
- **Animation:** progress follows elapsed wall-clock time against nominal 60 Hz
  sample deadlines. If rendering falls behind, overdue intermediate samples are
  skipped rather than stretching the timeline. The exact incoming frame is
  rendered at progress 1.0 at the final timeline point.
- **Completion:** the total time until the final backend call returns also
  includes synchronous rendering, backend submission and OS scheduling delays.
  A completed backend call is not proof of compositor presentation or vblank.

:::note
The compositor already animates a workspace switch. Wallflux animates that
switch once; the daemon's post-switch re-asserts use a cut and are skipped when
the monitor already shows the target.
:::

## Workspace switching

With Hyprland, the daemon watches
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` for
`focusedmon`, `workspace`, `moveworkspace`, `monitor*` and `createworkspace`
events, then repaints each monitor for its visible workspace.

On another compositor, per-monitor and per-workspace assignments still work and
stay applied; only automatic following is lost. See
[Limitations](../../reference/limitations/).

## Animated wallpapers

GIF and video assignments are handed to `mpvpaper`, one instance per monitor.
Wallflux does not decode video itself. A poster frame bridges the switch, and
the palette is extracted from that poster (or the still image).

Without `mpvpaper`, an animated assignment is reported as a wallpaper error;
still wallpapers are unaffected.

## Degraded mode

A build without the `live` feature, or a session without a supported compositor,
still stores assignments, generates palettes and renders templates — nothing
reaches the screen. `wallflux status` reports `degraded: true` and names the
wallpaper backend.

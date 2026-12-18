# Wallflux — wallpaper, palette and template engine

[![CI](https://github.com/Ramon-Ariel-ET12/Wallflux/actions/workflows/ci.yml/badge.svg)](https://github.com/Ramon-Ariel-ET12/Wallflux)
[![Docs](https://github.com/Ramon-Ariel-ET12/Wallflux/actions/workflows/docs.yml/badge.svg)](https://github.com/Ramon-Ariel-ET12/Wallflux/actions/workflows/docs.yml)

Wallflux paints wallpapers, derives a color palette from them, exports it as
JSON, and renders your text templates with it. It is two engines and a thin
application layer:

```text
wallpaper engine  →  a color palette  →  palette.json  →  your templates
```

There are no built-in theme targets. A file is written only because you declared
a `[templates.<name>]` entry for it, and the template it renders is ordinary text
you can edit, delete or restore.

## Documentation

The full documentation is published at
<https://ramon-ariel-et12.github.io/Wallflux/> in English and
[Spanish](https://ramon-ariel-et12.github.io/Wallflux/es/):

- [Installation](https://ramon-ariel-et12.github.io/Wallflux/getting-started/installation/)
- [Quick start](https://ramon-ariel-et12.github.io/Wallflux/getting-started/quick-start/)
- [Wallpapers](https://ramon-ariel-et12.github.io/Wallflux/guides/wallpapers/), [Palette](https://ramon-ariel-et12.github.io/Wallflux/guides/palette/), [Templates](https://ramon-ariel-et12.github.io/Wallflux/guides/templates/)
- [Architecture](https://ramon-ariel-et12.github.io/Wallflux/architecture/overview/), [Design decisions](https://ramon-ariel-et12.github.io/Wallflux/architecture/decisions/)
- [Configuration reference](https://ramon-ariel-et12.github.io/Wallflux/reference/configuration/), [CLI](https://ramon-ariel-et12.github.io/Wallflux/reference/cli/), [IPC](https://ramon-ariel-et12.github.io/Wallflux/reference/ipc/)
- [Changelog](https://ramon-ariel-et12.github.io/Wallflux/changelog/)

The release documentation site lives in `web/`; every page is under
`web/src/content/docs/` (English) and `web/src/content/docs/es/` (Spanish).
Source-code documentation for contributors is in `docs/`. The site is built with
Astro/Starlight and Bun; see [Build the documentation](#build-the-documentation).

## Status

Working end to end: per-monitor and per-workspace wallpapers with animated
playback, palette extraction (image, GIF and video first frames), the JSON palette
export, content-addressed caching, the template engine with hooks, the template
catalog (system defaults, user copies, seeding, restore, fallback), the daemon
with its IPC and events, and the CLI.

Known boundaries are documented in [Limitations](https://ramon-ariel-et12.github.io/Wallflux/reference/limitations/):
live pixels need Hyprland with the `live` feature, animated wallpapers need
`mpvpaper`, and a video's first frame needs `ffmpeg`.

## Layout

```text
crates/
  wallflux-core        configuration, XDG paths, media classification
  wallflux-wallpaper   assignments, decode/cover-fit, transitions, player,
                       workspace watcher, renderer abstraction, layer-shell
                       backend (wl_shm + DMA-BUF)
  wallflux-gpu         optional Vulkan renderer (ash): GPU textures, scaling,
                       transitions, blur, readback, DMA-BUF export
  wallflux-colors      extraction, palettes, JSON export, cache,
                       template engine + template catalog
  wallflux             application layer: workflow, daemon, IPC, state, CLI
assets/templates/      the default template examples (installed system-wide)
web/                   Astro Starlight release documentation site (this site)
  src/content/docs/    documentation pages (Markdown and MDX, EN and ES)
docs/                  source-code documentation for contributors (Markdown)
```

## Install on Arch Linux

Two AUR packages build from this repository:

```bash
paru -S wallflux-bin     # prebuilt executable from the release
paru -S wallflux-git     # builds the latest master with cargo
```

The package builds the single `wallflux` executable with the live layer-shell
and GPU backends and installs the default templates to
`/usr/share/wallflux/templates/`. Optional
dependencies (`mpvpaper`, `ffmpeg`, `hyprland`, and a Vulkan driver such as
`vulkan-radeon`/`vulkan-intel`/`vulkan-nouveau`) enable animated wallpapers,
video palettes, workspace-following and hardware acceleration; a missing one is
reported and falls back to CPU; an explicit `graphics.backend = "gpu"` selection
fails at startup if Vulkan is unavailable, and animated assignments require
`mpvpaper`.

See [Installation](https://ramon-ariel-et12.github.io/Wallflux/getting-started/installation/) for building from source and the
systemd user unit.

## Quick start

```bash
wallflux template init                       # copy the default templates
$EDITOR ~/.config/wallflux/config.toml       # declare the files you want
wallflux daemon run                          # start the daemon
wallflux set ~/walls/hero.jpg                # paint + palette + JSON + templates
wallflux status
```

`wallflux palette generate` works without the daemon:

```bash
wallflux palette generate ~/walls/hero.jpg   # ~/.cache/wallflux/palette.json + templates
wallflux palette show
wallflux palette render 'bg={{ colors.background.hex }}'
wallflux template render                     # re-render from palette.json, no image read
```

## Configuration

`$XDG_CONFIG_HOME/wallflux/config.toml` (default `~/.config/wallflux/config.toml`;
`$WALLFLUX_CONFIG` overrides the path). Every key is optional:

```toml
[wallpaper]
transition = "slide"   # slide | fade | zoom | blur | wipe | circle | split | none
duration_ms = 200
easing = "ease-out"    # linear | ease-in | ease-out | ease-in-out

[palette]
scheme = ""            # "" | vibrant | expressive | neutral | monochrome
contrast = 0.0
cache = true

[theme]
variant_mode = "auto"  # auto (follow the image) | dark | light

# Every rendered file is an entry. Nothing about GTK/kitty/waybar is built in.
[templates.gtk3]
output_path = "~/.config/gtk-3.0/gtk.css"

[templates.hypr_lua]
output_path = "~/.config/hypr/generated/color.lua"
post_hook = "hyprctl reload"
```

Full reference: [Configuration](https://ramon-ariel-et12.github.io/Wallflux/reference/configuration/). Examples for GTK,
Qt, KDE, Hyprland, Waybar, kitty, foot, alacritty, zellij, tmux, a shell palette
and a JSON palette ship in `assets/templates/`. `assets/templates/hypr_lua.lua` is
the Lua palette-table example for Hyprland 0.5x.

## Templates

A template is a text file with `{{ … }}` keywords; the extension is irrelevant:

```text
@define-color background {{ colors.background.hex }};
@define-color primary    {{ colors.primary.hex }};
@define-color accent_fg  {{ colors.primary.hex | text_on }};
```

Every color offers `hex`, `hex_stripped`, `rgb`, `rgba`, `hsl` and the raw
`red`/`green`/`blue`, plus `.default`/`.dark`/`.light` to pick an assignment
explicitly. `base16.base00` … `base16.base0F` use the same shape; `source` has
the same formats without the `.default`/`.dark`/`.light` nesting.
An undefined variable is an error, so a typo cannot produce a broken theme file.

Lookup order for a template with no `input_path`:

```text
~/.config/wallflux/templates/<name>       your copy
/usr/share/wallflux/templates/<name>      the installed default
                                          ↓ else a clear error
```

Your copies are never overwritten; deleting one falls back to the default;
`wallflux template init` seeds the defaults and `wallflux template restore <file>`
puts one back. See [Templates](https://ramon-ariel-et12.github.io/Wallflux/guides/templates/).

## Palette JSON

Every chain writes `~/.cache/wallflux/palette.json` — the same document templates
render against, containing `mode`, `is_dark_mode`, `scheme`, `image`, every
`colors.<role>` in all representations (both assignments) and `base16`. Read it,
copy it, edit it; `wallflux palette render` and `wallflux template render` can use
any of it without touching the wallpaper again.

## Build and test

```bash
cargo build --workspace                     # single wallflux executable (degraded-capable)
cargo build -p wallflux --features live     # + live layer-shell and GPU backends
cargo build -p wallflux --features gpu      # headless GPU rendering build
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Requirements: Rust 1.88+. No system Wayland or Vulkan library is linked at build
time: `wayland-client` is pure Rust and `ash` loads `libvulkan.so.1` dynamically
at runtime (a missing loader or GPU makes the GPU backend fall back to CPU in
`auto` mode).

### Build the documentation

The release site in `web/` uses [Astro](https://astro.build) with
[Starlight](https://starlight.astro.build) and Bun. English content lives in
`web/src/content/docs/` and Spanish in `web/src/content/docs/es/`; the sidebar
and its translations are declared in `web/astro.config.mjs`.

```bash
bun install
bun run docs:dev       # local server with live reload
bun run docs:build     # static site in web/dist/
bun run docs:preview   # serve the built site
```

A pull request that touches the documentation runs the same build; pushes to
`master` deploy it to GitHub Pages.

## Daemon

`wallflux` is the only executable. It contains the CLI and a hidden `__daemon`
mode that runs the daemon as a separate process. `wallflux daemon run` (alias
`start`) starts it detached and returns once the daemon reports ready (after the
startup palette and first paint, bounded at 10 s); `--foreground`
stays attached for systemd. `wallflux` is the whole interface — `daemon
run|restart|status|stop`, `status`, `reload` — and the daemon process is the same
executable running in its internal mode. The daemon owns the layer-shell
surfaces, drives animated wallpapers and follows workspace switches, so the
visible workspace's colors are the ones published. Everything else (palette
generation, JSON, templates, configuration reads) runs in your process.

IPC: JSON-RPC 2.0 over `$XDG_RUNTIME_DIR/wallflux/wallflux.sock` — see
[IPC](https://ramon-ariel-et12.github.io/Wallflux/reference/ipc/).

## Inspiration and acknowledgments

The project draws inspiration from WallEclipse, ColorEclipse and Matugen: one
application for wallpapers, dynamic colors and desktop color application. The
implementation is independently developed and is not a fork or a redistribution
of their source code. No endorsement, affiliation or code contribution by those
projects is claimed.

## License

MIT — see `LICENSE-MIT`. Third-party crates are checked by `cargo deny check`
(`deny.toml`).

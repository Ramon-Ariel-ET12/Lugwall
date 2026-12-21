# Lugwall — wallpaper, palette and template engine

[![CI](https://github.com/Ramon-Ariel-ET12/Lugwall/actions/workflows/ci.yml/badge.svg)](https://github.com/Ramon-Ariel-ET12/Lugwall)
[![Docs](https://github.com/Ramon-Ariel-ET12/Lugwall/actions/workflows/docs.yml/badge.svg)](https://github.com/Ramon-Ariel-ET12/Lugwall/actions/workflows/docs.yml)

Lugwall paints wallpapers, derives a color palette from them, exports it as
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
<https://ramon-ariel-et12.github.io/Lugwall/> in English and
[Spanish](https://ramon-ariel-et12.github.io/Lugwall/es/):

- [Installation](https://ramon-ariel-et12.github.io/Lugwall/getting-started/installation/)
- [Quick start](https://ramon-ariel-et12.github.io/Lugwall/getting-started/quick-start/)
- [Wallpapers](https://ramon-ariel-et12.github.io/Lugwall/guides/wallpapers/), [Palette](https://ramon-ariel-et12.github.io/Lugwall/guides/palette/), [Templates](https://ramon-ariel-et12.github.io/Lugwall/guides/templates/)
- [Architecture](https://ramon-ariel-et12.github.io/Lugwall/architecture/overview/), [Design decisions](https://ramon-ariel-et12.github.io/Lugwall/architecture/decisions/)
- [Configuration reference](https://ramon-ariel-et12.github.io/Lugwall/reference/configuration/), [CLI](https://ramon-ariel-et12.github.io/Lugwall/reference/cli/), [IPC](https://ramon-ariel-et12.github.io/Lugwall/reference/ipc/)
- [Changelog](https://ramon-ariel-et12.github.io/Lugwall/changelog/)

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

Known boundaries are documented in [Limitations](https://ramon-ariel-et12.github.io/Lugwall/reference/limitations/):
live pixels need Hyprland with the `live` feature; animated GIF/video wallpapers
are decoded natively by Lugwall through the FFmpeg libraries, with no external
player process (`ffmpeg` is still used by the palette CLI when sampling a video
file directly).

## Layout

```text
crates/
  lugwall-core        configuration, XDG paths, shared render contract, media hints
  lugwall-cpu         CPU renderer: cover-fit and transition pixel execution
  lugwall-wallpaper   assignments, native FFmpeg decode/playback, cover-fit,
                       transitions, workspace watcher, renderer abstraction,
                       layer-shell backend (wl_shm + DMA-BUF)
  lugwall-gpu         optional Vulkan renderer (ash): GPU textures, scaling,
                       transitions, blur, readback, DMA-BUF export
  lugwall-colors      extraction, palettes, JSON export, cache,
                       template engine + template catalog
  lugwall             application layer: workflow, daemon, IPC, state, CLI
assets/templates/      the default template examples (installed system-wide)
web/                   Astro Starlight release documentation site (this site)
  src/content/docs/    documentation pages (Markdown and MDX, EN and ES)
docs/                  source-code documentation for contributors (Markdown)
```

## Install on Arch Linux

Two AUR packages build from this repository:

```bash
paru -S lugwall-bin     # prebuilt executable from the release
paru -S lugwall-git     # builds the latest master with cargo
```

The package builds the single `lugwall` executable with the live layer-shell
and GPU features (`--features live,gpu`) and installs the default templates to
`/usr/share/lugwall/templates/`. `ffmpeg` is a runtime dependency because native
GIF/video decoding opens the FFmpeg libraries lazily with `dlopen` and unloads
them when playback stops; MP4/MOV/M4V use Lugwall's own sample-table demuxer.
Optional dependencies (`hyprland`, and a Vulkan loader plus a driver such as
`vulkan-radeon`/`vulkan-intel`/`vulkan-nouveau`) enable workspace following and
explicit `graphics.backend = "gpu"` hardware acceleration. `auto` deliberately
selects the memory-bounded CPU renderer; explicit `gpu` fails at startup if
Vulkan is unavailable. Building from source needs Rust 1.88+, `pkg-config` and
the FFmpeg development headers (`libavformat`, `libavcodec`, `libavutil`,
`libswscale`) for compilation; no FFmpeg library is linked into the binary.

See [Installation](https://ramon-ariel-et12.github.io/Lugwall/getting-started/installation/) for building from source and the
systemd user unit.

## Quick start

```bash
lugwall template init                       # copy the default templates
$EDITOR ~/.config/lugwall/config.toml       # declare the files you want
lugwall daemon run                          # start the daemon
lugwall set ~/walls/hero.jpg                # paint + palette + JSON + templates
lugwall status
```

`lugwall palette generate` works without the daemon:

```bash
lugwall palette generate ~/walls/hero.jpg   # ~/.cache/lugwall/palette.json + templates
lugwall palette show
lugwall palette render 'bg={{ colors.background.hex }}'
lugwall template render                     # re-render from palette.json, no image read
```

## Configuration

`$XDG_CONFIG_HOME/lugwall/config.toml` (default `~/.config/lugwall/config.toml`;
`$LUGWALL_CONFIG` overrides the path). Every key is optional:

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

Full reference: [Configuration](https://ramon-ariel-et12.github.io/Lugwall/reference/configuration/). Examples for GTK,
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
~/.config/lugwall/templates/<name>       your copy
/usr/share/lugwall/templates/<name>      the installed default
                                          ↓ else a clear error
```

Your copies are never overwritten; deleting one falls back to the default;
`lugwall template init` seeds the defaults and `lugwall template restore <file>`
puts one back. See [Templates](https://ramon-ariel-et12.github.io/Lugwall/guides/templates/).

## Palette JSON

Every chain writes `~/.cache/lugwall/palette.json` — the same document templates
render against, containing `mode`, `is_dark_mode`, `scheme`, `image`, every
`colors.<role>` in all representations (both assignments) and `base16`. Read it,
copy it, edit it; `lugwall palette render` and `lugwall template render` can use
any of it without touching the wallpaper again.

## Build and test

```bash
cargo build --workspace                        # single lugwall executable (degraded-capable)
cargo build -p lugwall --features live         # + live layer-shell, CPU presentation
cargo build -p lugwall --features live,gpu     # + GPU renderer (packaged build)
cargo build -p lugwall --features gpu          # headless GPU rendering build
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Requirements: Rust 1.88+, `pkg-config` and the FFmpeg development libraries
(`libavformat`, `libavcodec`, `libavutil`, `libswscale`) for headers only; the
shim opens the shared libraries with `dlopen` at runtime. No system Wayland or
Vulkan library is linked at build time: `wayland-client` is pure Rust and `ash`
loads `libvulkan.so.1` dynamically at runtime for explicit `gpu`
(`auto` selects the CPU renderer). Runtime needs the FFmpeg shared libraries
(`ffmpeg` package) for animated wallpapers.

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

`lugwall` is the only executable. It contains the CLI and a hidden `__daemon`
mode that runs the daemon as a separate process. `lugwall daemon run` (alias
`start`) starts it detached and returns once the daemon reports ready (after the
startup palette and first paint, bounded at 10 s); `--foreground`
stays attached for systemd. `lugwall` is the whole interface — `daemon
run|restart|status|stop`, `status`, `reload` — and the daemon process is the same
executable running in its internal mode. The daemon owns the layer-shell
surfaces, drives animated wallpapers and follows workspace switches, so the
visible workspace's colors are the ones published. Everything else (palette
generation, JSON, templates, configuration reads) runs in your process.

IPC: JSON-RPC 2.0 over `$XDG_RUNTIME_DIR/lugwall/lugwall.sock` — see
[IPC](https://ramon-ariel-et12.github.io/Lugwall/reference/ipc/).

## Inspiration and acknowledgments

The project draws inspiration from WallEclipse, ColorEclipse and Matugen: one
application for wallpapers, dynamic colors and desktop color application. The
implementation is independently developed and is not a fork or a redistribution
of their source code. No endorsement, affiliation or code contribution by those
projects is claimed.

## License

MIT — see `LICENSE-MIT`. Third-party crates are checked by `cargo deny check`
(`deny.toml`).

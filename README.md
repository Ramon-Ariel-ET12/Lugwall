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
Feature documentation for contributors is in `docs/`. The site is built with
Astro/Starlight and Bun; see [Build the documentation](#build-the-documentation).

## Status

Working end to end: per-monitor and per-workspace wallpapers with animated
playback, latest-request-wins transitions (one active animation per output;
newer requests discard superseded transitions immediately),
palette extraction (image, GIF and video first frames), the JSON palette export,
content-addressed caching, the template engine with hooks, the template catalog
(system defaults, user copies, seeding, restore, fallback), the daemon with its
IPC and events, and the CLI.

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
docs/                  feature documentation for contributors (Markdown)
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

### Production setup and audit

Use the production setup script to build the selected package, validate the exact
candidate release binary with the performance audit, then install it and start
the installed daemon:

```bash
scripts/setup.sh bin   # published binary package (lugwall-bin)
scripts/setup.sh git   # upstream master release build (lugwall-git)
```

The script requires an existing `~/.config/lugwall/config.toml`, never creates
or overwrites configuration, refuses to install or restart a failing candidate,
and leaves the validated daemon running only after the audit passes. The audit
(`python3 scripts/audit/main.py`) runs `./target/release/lugwall` against the
real configuration and wallpapers; its latest result is the section below.
See `scripts/audit/README.md` and `AGENTS.md` for the detailed scenarios,
metrics and deployment contract.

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
duration_ms = 600
easing = "ease-in-out" # linear | ease-in | ease-out | ease-in-out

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

<!-- performance-audit:start -->
## Production performance audit

**Latest result: PASS** — audit date 2026-12-21 07:45:06 -03; commit `7470c3d92fdc` (`lugwall 0.2.3`); production binary `/home/ramon-bin/Projects/Lugwall/target/release/lugwall` (lugwall 0.2.3).

Environment: CachyOS, kernel `7.3.9-1-cachyos`, CPU AMD Ryzen 5 5600G with Radeon Graphics, GPU Advanced Micro Devices, Inc. [AMD/ATI] Cezanne [Radeon Vega Series / Radeon Vega Mobile Series] [1002:1638] (rev c9); compositor Hyprland 0.57.2 built from branch v0.57.2 at commit 11cbc6c577b84ffb1edf4df3fc5b6128c3ae6947 clean (VERSION: bump to 0.57.2).; renderer/backend cpu / wl_shm (requested auto); monitors 1 (HDMI-A-1 1920x1080).

Configuration: `/home/ramon-bin/.config/lugwall/config.toml`; static sample(s) 9, animated sample(s) 1; thresholds: static < 10 MiB RSS (10,240 KiB), dynamic < 70 MiB RSS (71,680 KiB).

| Scenario | Status | Key measurements |
|---|---|---|
| A. Static | passed | steady peak 8.63 MiB, startup peak 17.70 MiB, idle CPU avg 0.13% |
| B. Dynamic | passed | playback peak 66.17 MiB, playback CPU avg 20.77%, GPU peak 6.00%, decoder frames +359 |
| C. Mixed | passed | rapid peak 42.55 MiB, rapid CPU peak 179.61%, rapid GPU peak 12.00%, max active 1, discarded +0 |
| D. Idle | passed | static idle peak 9.86 MiB, CPU avg 0.10%, GPU avg 0.21% |

### Static wallpaper
- **Startup / initial loading (transient)**: RSS avg 12.83 MiB, peak 17.70 MiB, min 7.97 MiB, growth 9956 KiB; PSS avg 7.25 MiB, peak 10.75 MiB; USS peak 9.56 MiB; CPU avg 89.46%, peak 89.46%; GPU util avg 4.50%, peak 5.00%, VRAM used peak 393.4 MiB / 512.0 MiB total (host-wide); threads max 9; samples 2 over 0.04s
- **Steady-state static idle**: RSS avg 8.63 MiB, peak 8.63 MiB, min 8.61 MiB, growth 16 KiB; PSS avg 6.11 MiB, peak 6.11 MiB; USS peak 6.07 MiB; CPU avg 0.13%, peak 19.97%; GPU util avg 0.89%, peak 6.00%, VRAM used peak 409.5 MiB / 512.0 MiB total (host-wide); threads max 12; samples 299 over 14.99s
- **During static switches** (4 windows, transient): max RSS peak 41.28 MiB, max CPU peak 139.78%, max GPU util peak 9.00%
- **After static switches**: RSS avg 8.39 MiB, peak 8.39 MiB, min 8.39 MiB, growth 0 KiB; PSS avg 5.88 MiB, peak 5.88 MiB; USS peak 5.84 MiB; CPU avg 0.00%, peak 0.00%; GPU util avg 1.23%, peak 5.00%, VRAM used peak 395.9 MiB / 512.0 MiB total (host-wide); threads max 12; samples 60 over 2.97s

### Dynamic wallpaper
- **Initial loading (transient)**: RSS avg 68.31 MiB, peak 89.99 MiB, min 31.09 MiB, growth 60312 KiB; PSS avg 56.27 MiB, peak 83.02 MiB; USS peak 81.14 MiB; CPU avg 38.58%, peak 119.77%; GPU util avg 4.13%, peak 6.00%, VRAM used peak 407.4 MiB / 512.0 MiB total (host-wide); threads max 13; samples 15 over 0.70s
- **Continuous playback (active, not idle)**: RSS avg 65.33 MiB, peak 66.17 MiB, min 57.55 MiB, growth 8832 KiB; PSS avg 52.02 MiB, peak 52.92 MiB; USS peak 51.03 MiB; CPU avg 20.77%, peak 59.86%; GPU util avg 5.01%, peak 6.00%, VRAM used peak 407.4 MiB / 512.0 MiB total (host-wide); threads max 13; samples 299 over 14.97s
- **Playback growth**: first-half avg 65.27 MiB -> second-half avg 65.38 MiB (117.8 KiB); decoded/presented delta 359/359.
- **During dynamic/static switches** (2 windows, transient): max RSS peak 89.98 MiB, max CPU peak 99.84%, max GPU util peak 11.00%
- **After returning to static**: RSS avg 9.76 MiB, peak 9.76 MiB, min 9.76 MiB, growth 0 KiB; PSS avg 6.94 MiB, peak 6.94 MiB; USS peak 6.88 MiB; CPU avg 0.00%, peak 0.00%; GPU util avg 2.18%, peak 8.00%, VRAM used peak 404.8 MiB / 512.0 MiB total (host-wide); threads max 13; samples 60 over 2.96s

### Mixed workload
- **Rapid mixed switching**: RSS avg 21.50 MiB, peak 42.55 MiB, min 9.88 MiB, growth 33464 KiB; PSS avg 18.86 MiB, peak 39.88 MiB; USS peak 39.82 MiB; CPU avg 36.93%, peak 179.61%; GPU util avg 9.55%, peak 12.00%, VRAM used peak 372.9 MiB / 512.0 MiB total (host-wide); threads max 13; samples 20 over 0.95s
- **Transition stress**: 14 workspace requests, max active 1 (one per output, limit 1), completed +3, discarded +0, released +3, failed +0.
- **After rapid switching (static cleanup)**: RSS avg 9.88 MiB, peak 9.88 MiB, min 9.88 MiB, growth 0 KiB; PSS avg 7.05 MiB, peak 7.05 MiB; USS peak 7.00 MiB; CPU avg 0.00%, peak 0.00%; GPU util avg 1.96%, peak 6.00%, VRAM used peak 372.9 MiB / 512.0 MiB total (host-wide); threads max 13; samples 49 over 2.41s

### Idle behavior
- **Final static idle**: RSS avg 9.86 MiB, peak 9.86 MiB, min 9.86 MiB, growth 0 KiB; PSS avg 7.04 MiB, peak 7.04 MiB; USS peak 6.98 MiB; CPU avg 0.10%, peak 19.98%; GPU util avg 0.21%, peak 3.00%, VRAM used peak 377.1 MiB / 512.0 MiB total (host-wide); threads max 13; samples 199 over 9.95s
- Dynamic steady-state is continuous decoding/rendering (reported above as active playback, not idle).

### Thresholds
- Static steady-state peak RSS: 8.63 MiB — PASS (< 10 MiB).
- Dynamic playback steady-state peak RSS: 66.17 MiB — PASS (< 70 MiB).
- Transient startup/transition peaks are reported separately above and are not hidden; averages are never used for the threshold decision.

### Skips, unavailable metrics and caveats
- **Skipped scenarios**: none.
- **Skipped sub-scenario**: dynamic: dynamic->dynamic switch skipped: only one existing animated wallpaper is configured for this monitor.
- **Skipped sub-scenario**: mixed: dynamic->dynamic switch skipped: only one animated wallpaper is configured for this monitor.
- **Skipped sub-scenario**: mixed: Multi-monitor scenario skipped: only one monitor is active in this session.
- static: Static startup peak is a transient initial-loading peak; steady-state and post-switch idle windows are the acceptance basis (both reported).
- dynamic: Continuous dynamic playback is an active decoding/rendering state, not idle; it is reported separately from static idle.
- dynamic: The daemon is left on the dynamic wallpaper after this scenario; the mixed scenario switches back before idle measurement.
- mixed: Rapid mixed stress submits 14 workspace requests; latest-request-wins keeps at most one active transition per output and discards superseded work.
- idle: Dynamic playback steady-state was measured in scenario B as active playback; this idle window is static (no decoder/render work).
- RSS is the threshold metric from /proc/<pid>/status; PSS/USS from smaps_rollup are reported separately. Wayland compositor-shared buffers are not daemon RSS.
- Static startup/initial-loading and transition peaks are reported separately from steady-state windows and are not silently excluded.
- Dynamic continuous playback is an active decoding/rendering state, not idle; the idle scenario is measured on a static wallpaper after decoder release.
- GPU utilization/VRAM telemetry is host/system-wide when sampled from sysfs or vendor tools and may include other desktop clients; absent telemetry is reported unavailable, never zero.
- The audit runs the production binary against the real configuration and wallpapers, uses temporary in-memory data only, restores the original workspace, and does not create permanent report files.
- Audit duration 61.97s; final daemon state: running (PID 289529, binary /home/ramon-bin/Projects/Lugwall/target/release/lugwall).
<!-- performance-audit:end -->

## Inspiration and acknowledgments

The project draws inspiration from WallEclipse, ColorEclipse and Matugen: one
application for wallpapers, dynamic colors and desktop color application. The
implementation is independently developed and is not a fork or a redistribution
of their source code. No endorsement, affiliation or code contribution by those
projects is claimed.

## License

MIT — see `LICENSE-MIT`. Third-party crates are checked by `cargo deny check`
(`deny.toml`).

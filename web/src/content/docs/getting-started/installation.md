---
title: Installation
description: Install Lugwall from the AUR or build the single executable from source.
---

Lugwall ships a single executable, `lugwall`, which provides the CLI and the
background daemon process. Install one of the AUR packages or build it from
source.

## Arch Linux

Two AUR packages build from this repository; pick one:

| Package | What it installs |
|---|---|
| `lugwall-bin` | prebuilt executable from the release (no Rust needed) |
| `lugwall-git` | builds the latest `master` with cargo |

Both provide and conflict with `lugwall`. Either one installs:

| Path | Content |
|---|---|
| `/usr/bin/lugwall` | CLI and daemon (single executable) |
| `/usr/lib/systemd/user/lugwall.service` | user unit (installed, **not** enabled) |
| `/usr/share/lugwall/templates/` | the default template examples |
| `/usr/share/doc/lugwall/config.toml.example` | commented reference, never copied over your config |
| `/usr/share/doc/lugwall/`, `/usr/share/licenses/lugwall/` | docs and MIT license |

:::note
`ffmpeg` is a runtime dependency: GIF and video wallpapers are decoded natively
through FFmpeg libraries loaded lazily inside the daemon and unloaded when the
last decoder closes; no `mpvpaper` or external player process is used. MP4/MOV/
M4V files use Lugwall's own sample-table demuxer, so `libavformat` is only loaded
for other containers. Optional dependencies: `hyprland` (workspace-aware
repaints) and the Vulkan loader plus a driver such as `vulkan-radeon`,
`vulkan-intel` or `vulkan-nouveau` for explicit `graphics.backend = "gpu"`
hardware acceleration (`auto` stays on the lightweight CPU path). A missing
Vulkan driver fails an explicit `gpu` selection at startup.
:::

:::caution
The package owns `/usr/bin`. If you previously symlinked a development build into
`~/.local/bin` (`ln -s ~/Projects/Lugwall/target/release/lugwall{,d} …`),
remove those links: `~/.local/bin` comes first in `PATH`, so they silently shadow
the package and pin your session to whatever is in `target/release`.
:::

Removing the package leaves everything Lugwall wrote into your home directory in
place (`palette.json`, the assignment files, the rendered templates and your
template copies) — delete `~/.config/lugwall/` and `~/.cache/lugwall/`
yourself if you want them gone.

### Building the package locally

`packaging/release.sh` produces the prebuilt tarball that `lugwall-bin` consumes
and refreshes its checksum plus both `.SRCINFO` files; the tag must exist first
(`--dev` builds from the working tree for CI). CI runs `makepkg` for both
packages on every push.

### Installing a local working-tree build

To install a corrected `lugwall-git` from the exact local checkout, including
uncommitted fixes, run from the repository root:

```bash
scripts/setup_lugwall_git.sh
```

The script builds a local source snapshot through the repository PKGBUILD's
normal `build`/`check`/`package` phases, marks a dirty snapshot `.dirty`, stops
old daemons gracefully, upgrades the package with pacman, starts the installed
daemon via `lugwall daemon run`, and verifies the installed version, PID,
executable path, status and memory. It never overwrites `~/.config/lugwall` or
your wallpapers, and it leaves the direct audit binary at `target/release/lugwall`
available. Reruns are idempotent.

### Memory regression gates

The live acceptance limits are binary `STATIC_RSS_MIB < 10` for a fresh static
daemon and `ANIMATED_RSS_MIB < 70` for real 1920×1080 animated playback. Stop
the running daemon first, then run the isolated probe from the repository root:

```bash
lugwall daemon stop
python3 scripts/memory_regression.py --binary target/release/lugwall \
  --video /path/to/real-1080p.mp4 --static-seconds 30 --animated-seconds 10 \
  --idle-seconds 30 --json-out /tmp/lugwall-memory.json
```

It refuses duplicate daemons, records continuous RSS/PSS/USS samples and
Wayland/GPU pools, validates real decoded/presented frames and screen changes,
checks cleanup, prints PASS/FAIL gates and returns nonzero on violation. Use
`--keep` to retain its temporary config, fixtures and daemon log.

## From source

Requirements: Rust **1.88+**, `pkg-config` and the FFmpeg development libraries
(`libavformat`, `libavcodec`, `libavutil`, `libswscale`); native GIF/video
decoding uses them for headers only (libraries are opened with `dlopen` at
runtime and unloaded when playback stops). On Arch install `ffmpeg`; on
Debian/Ubuntu install `libavformat-dev libavcodec-dev libavutil-dev
libswscale-dev`. No system Wayland or Vulkan library is linked at build time:
`wayland-client` uses its pure-Rust backend and the GPU backend (`ash`) loads
`libvulkan.so.1` dynamically at runtime, so runtime needs libc/libgcc plus
`ffmpeg`, and optionally a Vulkan loader and driver for explicit `gpu`
acceleration.

```bash
cargo build --workspace                        # single executable, degraded-capable
cargo build -p lugwall --features live         # + live layer-shell, CPU presentation
cargo build -p lugwall --features live,gpu     # + GPU renderer (packaged build)
cargo build -p lugwall --features gpu          # + GPU renderer only (headless)
cargo test --workspace --all-features          # also compiles the live/GPU backends
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Run the development build from the checkout rather than putting it on `PATH`:

```bash
./target/release/lugwall daemon run
./target/release/lugwall set ~/walls/hero.jpg
```

`lugwall daemon run` starts the daemon from the same executable, so the CLI and
the daemon always come from the same build. For an unpackaged install of the template
data, `LUGWALL_SYSTEM_TEMPLATES_DIR` points the catalog at any directory;
`/usr/local/share` is already in the default `$XDG_DATA_DIRS`.

## First run

Continue with the [quick start](../quick-start/): it starts the daemon, paints a
wallpaper and renders a first template.

A fresh configuration has no `[templates.<name>]` entries;
`packaging/config.toml.example` is a commented reference with one example block
per desktop technology. Lugwall does not add entries on its own — a file is
written only if you declare it.

## Run the daemon as a user service

```bash
systemctl --user enable --now lugwall.service
systemctl --user status lugwall.service
journalctl --user -u lugwall.service -f
systemctl --user stop lugwall.service
systemctl --user disable lugwall.service
```

The unit is `PartOf=graphical-session.target` and started by it. A compositor
launched from a TTY does not put its environment into the user manager, so either
import it once per session

```bash
systemctl --user import-environment WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE
```

or start the daemon from the compositor's own autostart
(`exec-once = lugwall daemon run`), where those variables are already set.
`lugwall daemon run` returns once the daemon reports ready (after the startup
palette and first paint, bounded at 10 s); the unit uses
`/usr/bin/lugwall __daemon --foreground` so systemd can supervise the daemon
process directly. Run one or the other, not both: the second instance exits with
"another daemon owns …".

A compositor that is not Hyprland still works: assignments, palettes, templates
and the JSON export are unaffected. Workspace-following and the live pixel
backend are Hyprland/wlroots specific.

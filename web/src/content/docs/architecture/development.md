---
title: Development
description: Build, test and benchmark the Rust workspace, and understand CI and AUR packaging.
---

This page covers working on the Wallflux source itself: the toolchain, the build
and test commands, the benchmarks, and how the Arch packages are produced.

## Repository layout

```text
Cargo.toml               workspace manifest (rust-version = 1.88)
Cargo.lock               committed lockfile
crates/
  wallflux-core          configuration, XDG paths, media classification
  wallflux-wallpaper     assignments, decoding, transitions, player, layer-shell
  wallflux-gpu           optional Vulkan renderer (ash, dynamically loaded)
  wallflux-colors        extraction, palettes, JSON, cache, templates + catalog
  wallflux               application layer: pipeline, daemon, IPC, CLI
assets/templates/        17 default template examples
packaging/
  config.toml.example    fully commented configuration reference
  wallflux.service       systemd user unit
  release.sh             builds the wallflux-bin release tarball
  aur/{wallflux-bin,wallflux-git}/
docs/                    source-code documentation for contributors (Markdown)
web/                     release documentation site (this site)
CHANGELOG.md             changelog source of truth
```

The dependency direction is one-way: the engines depend on `wallflux-core`, the
application layer links both engines, and only `wallflux-wallpaper` uses the
optional `wallflux-gpu` crate. See [System overview](../overview/) and
[Design decisions](../decisions/).

## Toolchain and build features

Requirements:

- Rust **1.88+** (the MSRV is checked in CI).
- No system Wayland or Vulkan development libraries are needed at build time.
  `wayland-client` is pure Rust and `ash` loads `libvulkan.so.1` at runtime.

Features on the `wallflux` crate:

| Feature | Builds | Use |
|---|---|---|
| default | single `wallflux` executable | assignments, palettes, templates; no compositor output |
| `live` | layer-shell backend and GPU support | packaged builds and live Wayland use |
| `gpu` | headless GPU rendering/readback | GPU-only builds and tests |

```bash
cargo build --workspace                     # single executable, degraded-capable
cargo build -p wallflux --features live     # + live layer-shell and GPU backends
cargo build -p wallflux --features gpu      # + GPU renderer only (headless)
```

A build without `live` still stores assignments, generates palettes, exports
`palette.json` and renders templates; only the pixels do not reach the screen.
Runtime guidance is in [Installation](../../getting-started/installation/).

## Testing and linting

Run the same checks as CI before opening a change:

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test --locked -p wallflux-colors --test shipped_templates
cargo test --locked --workspace --all-features
cargo build --workspace --release --locked
```

The test suite is hermetic: tests use temporary `HOME`/XDG roots, a stub `PATH`
and a fake compositor socket, so they need no running compositor or network.
Highlights:

- `crates/wallflux-colors/tests/shipped_templates.rs` renders every file in
  `assets/templates/` against a real palette and validates the JSON example, so
  a broken default template fails CI.
- `crates/wallflux-wallpaper/tests/gpu_correctness.rs` and
  `engine_graphics.rs` compare CPU and GPU scaling, every transition effect and
  fallback behavior; hardware-gated tests skip cleanly when no hardware GPU is
  available.
- `crates/wallflux-gpu/tests/smoke.rs` covers the Vulkan wrapper (loading,
  device selection, resource lifecycle) in a headless environment.
- `crates/wallflux/tests/integration.rs` exercises the daemon chain, IPC
  ordering, state persistence and the CLI.

CI (`.github/workflows/ci.yml`) runs formatting, both clippy configurations, the
tests above, the 1.88 MSRV check, `spirv-val --target-env vulkan1.1` on the
generated shader, `cargo-deny` with `deny.toml`, and `makepkg` for both AUR
packages on every push and pull request.

## Benchmarks and live smoke tests

Benchmarks and the live GPU check are examples in the workspace:

```bash
cargo run --release -p wallflux-wallpaper --features live,gpu --example graphics_bench
cargo run --release -p wallflux-wallpaper --example transition_bench
cargo run --release -p wallflux-colors --example palette_bench
```

`graphics_bench` requires `--features gpu` (use `transition_bench` for a CPU-only
renderer benchmark). `live_gpu_smoke` paints every transition on a real output
and asserts that GPU DMA-BUF presentation is active:

```bash
cargo run --release -p wallflux-wallpaper --features live,gpu --example live_gpu_smoke -- DP-1
```

It needs a running compositor and a real monitor; the hermetic suite does not
cover physical on-screen pixels.

## Packaging

Two AUR packages build from this repository. Both provide and conflict with
`wallflux`.

### `wallflux-bin`

`packaging/release.sh` builds the prebuilt tarball consumed by `wallflux-bin`:

- A tagged release requires a clean working tree and an existing `v<version>` tag;
  it builds from that tag.
- `packaging/release.sh --dev` builds from the current checkout for CI smoke
  tests without a tag.
- The staged `/usr` tree contains `bin/wallflux`,
  `lib/systemd/user/wallflux.service`, `share/licenses/wallflux/LICENSE-MIT`,
  `share/doc/wallflux/` (README, `config.toml.example`, documentation sources
  and `CHANGELOG.md`) and `share/wallflux/templates/`.
- The script verifies the archive layout and the binary's `--version`, then
  refreshes the `wallflux-bin` checksum and both `.SRCINFO` files.

The package's `sha256sums` is `SKIP` for an unreleased version; publishing the
asset for a tag fills it. CI's release-assets job compares the published file
with the PKGBUILD checksum and checks that the tag and commit contain the same
source outside `packaging/`.

### `wallflux-git`

`packaging/aur/wallflux-git/PKGBUILD` builds `master` with
`cargo build --release --locked -p wallflux --features live`, runs the workspace
tests, and installs the same layout (binary, license, config example, service,
documentation and templates). Its `pkgver()` falls back to
`r<count>.g<short-sha>` when no tag is reachable.

### systemd user unit

`packaging/wallflux.service` is installed but **not enabled** by either package.
It is `PartOf=graphical-session.target`, passes `WAYLAND_DISPLAY`,
`HYPRLAND_INSTANCE_SIGNATURE` and `XDG_RUNTIME_DIR` from the user manager, and
runs:

```ini
ExecStart=/usr/bin/wallflux __daemon --foreground
```

Do not run the service and `wallflux daemon run` at the same time; see
[Installation](../../getting-started/installation/) for the environment import
needed when the compositor starts from a TTY.

## Documentation site

This release website is an Astro + Starlight project in `web/`, part of the
root Bun workspace. Run commands from the repository root:

```bash
bun install
bun run docs:dev       # local development server
bun run docs:build     # static site in web/dist/
bun run docs:preview   # serve the built site
```

Source-code documentation for contributors lives in `docs/`; it is not part of
the release site.

The English changelog page is generated from `CHANGELOG.md` at the repository
root before every dev/build run; the Spanish changelog is maintained as a
translation. Content lives in `web/src/content/docs/` (English) and
`web/src/content/docs/es/` (Spanish).

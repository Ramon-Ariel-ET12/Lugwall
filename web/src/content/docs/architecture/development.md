---
title: Development
description: Build, test and benchmark the Rust workspace, and understand CI and AUR packaging.
---

This page covers working on the Lugwall source itself: the toolchain, the build
and test commands, the benchmarks, and how the Arch packages are produced.

## Repository layout

```text
Cargo.toml               workspace manifest (rust-version = 1.88)
Cargo.lock               committed lockfile
crates/
  lugwall-core          configuration, XDG paths, shared render contract, media hints
  lugwall-cpu           CPU renderer: cover-fit, transition pixel execution
  lugwall-wallpaper     assignments, native FFmpeg decode/playback, transitions, layer-shell
  lugwall-gpu           optional Vulkan renderer (ash, dynamically loaded)
  lugwall-colors        extraction, palettes, JSON, cache, templates + catalog
  lugwall               application layer: pipeline, daemon, IPC, CLI
assets/templates/        17 default template examples
packaging/
  config.toml.example    fully commented configuration reference
  lugwall.service       systemd user unit
  release.sh             builds the lugwall-bin release tarball
  aur/{lugwall-bin,lugwall-git}/
docs/                    source-code documentation for contributors (Markdown)
web/                     release documentation site (this site)
CHANGELOG.md             changelog source of truth
```

The dependency direction is one-way: the engines depend on `lugwall-core`, the
application layer links both engines, `lugwall-wallpaper` uses `lugwall-cpu` and
the optional `lugwall-gpu` crate, and both backends share the render contract in
`lugwall-core`. See [System overview](../overview/) and
[Design decisions](../decisions/).

## Toolchain and build features

Requirements:

- Rust **1.88+** (the MSRV is checked in CI).
- `pkg-config` and FFmpeg development libraries (`libavformat`, `libavcodec`,
  `libavutil`, `libswscale`) for headers only; the shim opens the shared
  libraries with `dlopen` at runtime. On Arch install `ffmpeg`; on Debian/Ubuntu
  install `libavformat-dev libavcodec-dev libavutil-dev libswscale-dev`.
- No system Wayland or Vulkan development libraries are needed at build time.
  `wayland-client` is pure Rust and `ash` loads `libvulkan.so.1` at runtime.

Features on the `lugwall` crate:

| Feature | Builds | Use |
|---|---|---|
| default | single `lugwall` executable | assignments, native media probe/poster, palettes, templates; no compositor output |
| `live` | layer-shell backend with CPU rendering | live Wayland without Vulkan |
| `live,gpu` | layer-shell backend and GPU support | packaged builds and hardware-accelerated Wayland |
| `gpu` | headless GPU rendering/readback | GPU-only builds and tests |

```bash
cargo build --workspace                        # single executable, degraded-capable
cargo build -p lugwall --features live         # + live layer-shell, CPU presentation
cargo build -p lugwall --features live,gpu     # + GPU renderer (packaged build)
cargo build -p lugwall --features gpu          # + GPU renderer only (headless)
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
cargo test --locked -p lugwall-colors --test shipped_templates
cargo test --locked --workspace --all-features
cargo build --workspace --release --locked
```

The test suite is hermetic: tests use temporary `HOME`/XDG roots, a stub `PATH`
and a fake compositor socket, so they need no running compositor or network.
Highlights:

- `crates/lugwall-colors/tests/shipped_templates.rs` renders every file in
  `assets/templates/` against a real palette and validates the JSON example, so
  a broken default template fails CI.
- `crates/lugwall-wallpaper/tests/gpu_correctness.rs` and
  `engine_graphics.rs` compare CPU and GPU scaling, every transition effect and
  fallback behavior; hardware-gated tests skip cleanly when no hardware GPU is
  available.
- `crates/lugwall-gpu/tests/smoke.rs` and `crates/lugwall-gpu/src/vk/tests.rs`
  cover the Vulkan wrapper (loading, device selection, resource lifecycle,
  allocation accounting and in-place transition frame updates) in a headless
  environment.
- `crates/lugwall-wallpaper/src/tests/{concurrency,lifecycle,media,memory}.rs`
  cover deterministic latest-request-wins transitions, native media playback,
  lifecycle and resource-release regressions.
- `crates/lugwall/tests/integration.rs` and
  `crates/lugwall/tests/integration/{daemon,cli,workspace}.rs` exercise the
  daemon chain, IPC ordering, state persistence and the CLI.

CI (`.github/workflows/ci.yml`) runs formatting, both clippy configurations, the
tests above, the 1.88 MSRV check, `spirv-val --target-env vulkan1.1` on the
generated shader, `cargo-deny` with `deny.toml`, and `makepkg` for both AUR
packages on every push and pull request.

## Benchmarks and live smoke tests

Benchmarks and the live GPU check are examples in the workspace:

```bash
cargo run --release -p lugwall-wallpaper --features live,gpu --example graphics_bench
cargo run --release -p lugwall-wallpaper --example transition_bench
cargo run --release -p lugwall-colors --example palette_bench
```

`graphics_bench` requires `--features gpu` (use `transition_bench` for a CPU-only
renderer benchmark). `live_gpu_smoke` paints every transition on a real output
and asserts that GPU DMA-BUF presentation is active:

```bash
cargo run --release -p lugwall-wallpaper --features live,gpu --example live_gpu_smoke -- DP-1
```

It needs a running compositor and a real monitor; the hermetic suite does not
cover physical on-screen pixels.

## Packaging

Two AUR packages build from this repository. Both provide and conflict with
`lugwall`.

### `lugwall-bin`

`packaging/release.sh` builds the prebuilt tarball consumed by `lugwall-bin`:

- A tagged release requires a clean working tree and an existing `v<version>` tag;
  it builds from that tag.
- `packaging/release.sh --dev` builds from the current checkout for CI smoke
  tests without a tag.
- The staged `/usr` tree contains `bin/lugwall`,
  `lib/systemd/user/lugwall.service`, `share/licenses/lugwall/LICENSE-MIT`,
  `share/doc/lugwall/` (README, `config.toml.example`, documentation sources
  and `CHANGELOG.md`) and `share/lugwall/templates/`.
- The script verifies the archive layout and the binary's `--version`, then
  refreshes the `lugwall-bin` checksum and both `.SRCINFO` files.

The package's `sha256sums` is `SKIP` for an unreleased version; publishing the
asset for a tag fills it. CI's release-assets job compares the published file
with the PKGBUILD checksum and checks that the tag and commit contain the same
source outside `packaging/`.

### `lugwall-git`

`packaging/aur/lugwall-git/PKGBUILD` builds `master` with
`cargo build --release --locked -p lugwall --features live,gpu`, runs the
workspace tests, and installs the same layout (binary, license, config example, service,
documentation and templates). Its `pkgver()` falls back to
`r<count>.g<short-sha>` when no tag is reachable.

### systemd user unit

`packaging/lugwall.service` is installed but **not enabled** by either package.
It is `PartOf=graphical-session.target`, passes `WAYLAND_DISPLAY`,
`HYPRLAND_INSTANCE_SIGNATURE` and `XDG_RUNTIME_DIR` from the user manager, and
runs:

```ini
ExecStart=/usr/bin/lugwall __daemon --foreground
```

Do not run the service and `lugwall daemon run` at the same time; see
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

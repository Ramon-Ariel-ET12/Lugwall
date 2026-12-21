# Lugwall source documentation

This directory documents the **source code** and internal design of the Lugwall
Rust workspace. It is written for contributors and maintainers.

User-facing documentation, the published site and package documentation live in
[`web/`](../web/): Astro + Starlight, English and Spanish. This directory is not
part of the published site or the packaged documentation.

## Workspace map

| Path | Responsibility |
|---|---|
| `crates/lugwall-core` | Configuration structures, XDG paths, shared render contract (`Effect`, `Easing`, `Direction`, `TransitionSpec`), media hints, cooperative cancellation flag. No engine logic. |
| `crates/lugwall-cpu` | CPU software renderer: cover-fit scaling and effect pixel execution (`Transition`), tests and exact effect semantics. |
| `crates/lugwall-wallpaper` | Assignments, native FFmpeg media probing/decoding/playback, async preparation, concurrent transitions, frame pacing, Hyprland watcher, layer-shell/DMA-BUF presentation, `FrameRenderer` adapters. |
| `crates/lugwall-gpu` | Optional Vulkan renderer (`ash` loaded at runtime): textures, cover-fit scaling shaders, transition/blur shaders, readback, DMA-BUF export. No Wayland dependency; uses the core render contract. |
| `crates/lugwall-colors` | Color extraction, palette schemes and base16 companion, `palette.json`, content-addressed cache, template engine, hooks, user/system template catalog. |
| `crates/lugwall` | Application layer: CLI, daemon, JSON-RPC IPC, pipeline worker, durable state, glue between the two engines. |
| `assets/templates/` | 17 default template examples installed to `/usr/share/lugwall/templates/`. |
| `packaging/` | AUR `lugwall-bin` and `lugwall-git` PKGBUILDs, systemd user unit, `config.toml.example`, release script. |
| `scripts/` | `memory_regression.py` strict live memory/playback gates; `setup_lugwall_git.sh` local working-tree package build/install/start. |
| `web/` | Release documentation website (Astro + Starlight, EN/ES). |
| `docs/` | This source-code documentation, including [fix records](fixes/concurrent-transitions-and-native-media.md). |

## Dependency direction

```text
lugwall-core
├── lugwall-cpu
├── lugwall-colors
├── lugwall-wallpaper ──┬── lugwall-cpu
│                       └──(optional `gpu` feature)── lugwall-gpu ── lugwall-core
└── lugwall  (links both engines and owns the pipeline)
```

- The two engines (`lugwall-wallpaper`, `lugwall-colors`) never depend on each
  other. `crates/lugwall/src/app.rs` is the only place that calls both.
- `lugwall-gpu` has no Wayland dependency; presentation lives in
  `lugwall-wallpaper`. `lugwall-cpu` performs software pixel work and both
  backends share the render contract from `lugwall-core`.
- `lugwall-core` depends on none of the other workspace crates.

See [Architecture](architecture.md) for the runtime flow and threading model.

## Start here

- [Architecture](architecture.md) — crate boundaries, pipeline, threading, data ownership.
- [Crate: lugwall-core](crates/lugwall-core.md) — config, paths, media, cancellation.
- [Crate: lugwall-cpu](crates/lugwall-cpu.md) — software pixel backend and effect semantics.
- [Crate: lugwall-wallpaper](crates/lugwall-wallpaper.md) — engine, native media decoding/playback, surfaces, transitions.
- [Crate: lugwall-gpu](crates/lugwall-gpu.md) — Vulkan wrapper and safety invariants.
- [Crate: lugwall-colors](crates/lugwall-colors.md) — extraction, palettes, cache, templates.
- [Crate: lugwall](crates/lugwall.md) — CLI, daemon, IPC, pipeline, state.
- [Invariants](invariants.md) — behavior that must not regress when changing code.
- [Testing](testing.md) — test layout, fixtures, hardware-gated tests, benchmarks, strict live memory regression and local package installation.
- [Extending](extending.md) — recipes for adding config keys, effects, filters, IPC methods and templates.

## Build and test

```bash
cargo build --workspace                        # single executable, degraded-capable
cargo build -p lugwall --features live         # + live layer-shell, CPU presentation
cargo build -p lugwall --features live,gpu     # + GPU renderer (packaged build)
cargo build -p lugwall --features gpu          # + GPU renderer only (headless)
cargo test --locked --workspace --all-features
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

Release documentation site commands (run from the repository root):

```bash
bun install
bun run docs:dev
bun run docs:build      # output in web/dist/
bun run docs:preview
```

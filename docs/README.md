# Lugwall source documentation

This directory documents the **source code** and internal design of the Lugwall
Rust workspace. It is written for contributors and maintainers.

User-facing documentation, the published site and package documentation live in
[`web/`](../web/): Astro + Starlight, English and Spanish. This directory is not
part of the published site or the packaged documentation.

## Workspace map

| Path | Responsibility |
|---|---|
| `crates/lugwall-core` | Configuration structures, XDG paths, media classification, cooperative cancellation flag. No engine logic. |
| `crates/lugwall-wallpaper` | Assignments, image decoding, transitions, frame pacing, animated playback via `mpvpaper`, Hyprland watcher, layer-shell/DMA-BUF presentation, CPU reference renderer. |
| `crates/lugwall-gpu` | Optional Vulkan renderer (`ash` loaded at runtime): textures, cover-fit scaling shaders, transition/blur shaders, readback, DMA-BUF export. No Wayland dependency. |
| `crates/lugwall-colors` | Color extraction, palette schemes and base16 companion, `palette.json`, content-addressed cache, template engine, hooks, user/system template catalog. |
| `crates/lugwall` | Application layer: CLI, daemon, JSON-RPC IPC, pipeline worker, durable state, glue between the two engines. |
| `assets/templates/` | 17 default template examples installed to `/usr/share/lugwall/templates/`. |
| `packaging/` | AUR `lugwall-bin` and `lugwall-git` PKGBUILDs, systemd user unit, `config.toml.example`, release script. |
| `web/` | Release documentation website (Astro + Starlight, EN/ES). |
| `docs/` | This source-code documentation. |

## Dependency direction

```text
lugwall-core
├── lugwall-colors
├── lugwall-wallpaper ──(optional `gpu` feature)── lugwall-gpu
└── lugwall  (links both engines and owns the pipeline)
```

- The two engines (`lugwall-wallpaper`, `lugwall-colors`) never depend on each
  other. `crates/lugwall/src/app.rs` is the only place that calls both.
- `lugwall-gpu` has no Wayland dependency; presentation lives in
  `lugwall-wallpaper`.
- `lugwall-core` depends on none of the other workspace crates.

See [Architecture](architecture.md) for the runtime flow and threading model.

## Start here

- [Architecture](architecture.md) — crate boundaries, pipeline, threading, data ownership.
- [Crate: lugwall-core](crates/lugwall-core.md) — config, paths, media, cancellation.
- [Crate: lugwall-wallpaper](crates/lugwall-wallpaper.md) — engine, surfaces, transitions, playback.
- [Crate: lugwall-gpu](crates/lugwall-gpu.md) — Vulkan wrapper and safety invariants.
- [Crate: lugwall-colors](crates/lugwall-colors.md) — extraction, palettes, cache, templates.
- [Crate: lugwall](crates/lugwall.md) — CLI, daemon, IPC, pipeline, state.
- [Invariants](invariants.md) — behavior that must not regress when changing code.
- [Testing](testing.md) — test layout, fixtures, hardware-gated tests, benchmarks.
- [Extending](extending.md) — recipes for adding config keys, effects, filters, IPC methods and templates.

## Build and test

```bash
cargo build --workspace                     # single executable, degraded-capable
cargo build -p lugwall --features live     # + live layer-shell and GPU backends
cargo build -p lugwall --features gpu      # + GPU renderer only (headless)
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

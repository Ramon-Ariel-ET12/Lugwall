# Wallflux source documentation

This directory documents the **source code** and internal design of the Wallflux
Rust workspace. It is written for contributors and maintainers.

User-facing documentation, the published site and package documentation live in
[`web/`](../web/): Astro + Starlight, English and Spanish. This directory is not
part of the published site or the packaged documentation.

## Workspace map

| Path | Responsibility |
|---|---|
| `crates/wallflux-core` | Configuration structures, XDG paths, media classification, cooperative cancellation flag. No engine logic. |
| `crates/wallflux-wallpaper` | Assignments, image decoding, transitions, frame pacing, animated playback via `mpvpaper`, Hyprland watcher, layer-shell/DMA-BUF presentation, CPU reference renderer. |
| `crates/wallflux-gpu` | Optional Vulkan renderer (`ash` loaded at runtime): textures, cover-fit scaling shaders, transition/blur shaders, readback, DMA-BUF export. No Wayland dependency. |
| `crates/wallflux-colors` | Color extraction, palette schemes and base16 companion, `palette.json`, content-addressed cache, template engine, hooks, user/system template catalog. |
| `crates/wallflux` | Application layer: CLI, daemon, JSON-RPC IPC, pipeline worker, durable state, glue between the two engines. |
| `assets/templates/` | 17 default template examples installed to `/usr/share/wallflux/templates/`. |
| `packaging/` | AUR `wallflux-bin` and `wallflux-git` PKGBUILDs, systemd user unit, `config.toml.example`, release script. |
| `web/` | Release documentation website (Astro + Starlight, EN/ES). |
| `docs/` | This source-code documentation. |

## Dependency direction

```text
wallflux-core
├── wallflux-colors
├── wallflux-wallpaper ──(optional `gpu` feature)── wallflux-gpu
└── wallflux  (links both engines and owns the pipeline)
```

- The two engines (`wallflux-wallpaper`, `wallflux-colors`) never depend on each
  other. `crates/wallflux/src/app.rs` is the only place that calls both.
- `wallflux-gpu` has no Wayland dependency; presentation lives in
  `wallflux-wallpaper`.
- `wallflux-core` depends on none of the other workspace crates.

See [Architecture](architecture.md) for the runtime flow and threading model.

## Start here

- [Architecture](architecture.md) — crate boundaries, pipeline, threading, data ownership.
- [Crate: wallflux-core](crates/wallflux-core.md) — config, paths, media, cancellation.
- [Crate: wallflux-wallpaper](crates/wallflux-wallpaper.md) — engine, surfaces, transitions, playback.
- [Crate: wallflux-gpu](crates/wallflux-gpu.md) — Vulkan wrapper and safety invariants.
- [Crate: wallflux-colors](crates/wallflux-colors.md) — extraction, palettes, cache, templates.
- [Crate: wallflux](crates/wallflux.md) — CLI, daemon, IPC, pipeline, state.
- [Invariants](invariants.md) — behavior that must not regress when changing code.
- [Testing](testing.md) — test layout, fixtures, hardware-gated tests, benchmarks.
- [Extending](extending.md) — recipes for adding config keys, effects, filters, IPC methods and templates.

## Build and test

```bash
cargo build --workspace                     # single executable, degraded-capable
cargo build -p wallflux --features live     # + live layer-shell and GPU backends
cargo build -p wallflux --features gpu      # + GPU renderer only (headless)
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

# Testing

The test suite is designed to run without a compositor, display server, network
or real `HOME`. Hardware-specific GPU tests are gated and skip when no suitable
hardware GPU is present.

## Commands

From the repository root:

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace
cargo test --locked -p lugwall-colors --test shipped_templates
cargo test --locked --workspace --all-features
cargo build --workspace --release --locked
```

`--all-features` compiles the `live` and `gpu` code paths; the default build
tests the degraded-capable binary.

## Test isolation

- Tests that touch filesystem paths set temporary `HOME`, `XDG_CONFIG_HOME`,
  `XDG_CACHE_HOME`, `XDG_RUNTIME_DIR`, `XDG_DATA_DIRS` and, where needed,
  `LUGWALL_*` variables. Process-environment tests serialize on a per-module
  `ENV_LOCK`.
- Hooks/player tests use a stub `PATH` and temporary scripts so `mpvpaper` and
  `ffmpeg` behavior can be simulated without external tools.
- The daemon integration tests spawn the built `lugwall` binary and use a fake
  compositor/socket environment; no display is required.
- Network access is not used. Crate dependencies are locked by `Cargo.lock`.

## Test layout

| Crate | Where | What it covers |
|---|---|---|
| `lugwall-core` | `src/config.rs`, `src/paths.rs`, `src/media.rs` module tests | Config defaults/validation/env overrides/provenance, path resolution/fallbacks, media classification. |
| `lugwall-colors` | Module tests in `rgb`, `extract`, `scheme`, `palette`, `cache`, `template/*` | Parsing/HSL/contrast/mix, source sampling and limits, variant ordering and readability, palette JSON round-trip, cache invalidation, template context/filters/strict errors/hooks/quoting/transaction rollback/roll-forward, catalog precedence/seed/restore. |
| `lugwall-colors` | `tests/shipped_templates.rs` | Renders every file in `assets/templates/`, checks no unsubstituted keywords/color presence, validates `palette.json`, renders the full configured set through the catalog and tests seeding. |
| `lugwall-wallpaper` | Module tests in `lib`, `scene`, `prep`, `assign`, `decode`, `transition`, `pacing`, `player`, `watch`, `monitor`, `live`, `render`, `backend`; `src/tests.rs` | Assignment validation/atomicity, decode caps/cover-fit, transition effects/endpoints, scheduler timing, watcher parsing/backoff, monitor JSON parsing, live slot/callback/sync bookkeeping. `src/tests.rs` holds the mandatory deterministic concurrency suite A–H (4→3→4, rapid 1..7 overlap, independent clocks, reverse preparation completion, repeated A/B/A/B/A integrity, mixed image/GIF/video player ownership, multi-monitor isolation, deterministic stress with scripted backpressure) plus cache/player/fallback/compatibility coverage using an injectable preparer, virtual `Instant` clock and recording backend. |
| `lugwall-wallpaper` | `tests/engine_graphics.rs` | Headless GPU paint path, multi-monitor CPU paints, CPU fallback after simulated GPU failures. |
| `lugwall-wallpaper` | `tests/fallback_selection.rs` | CPU/GPU/auto backend selection rules and fallback reasons without requiring a display. |
| `lugwall-wallpaper` | `tests/gpu_correctness.rs` (hardware-gated) | CPU reference vs GPU scaling (Lanczos3/Triangle/crop/odd sizes/1080p), all transition effects/directions, easing curves, alpha, exact endpoints and circle masks; tolerances at most one 8-bit level (MAE < 0.5 scaling, < 0.05 transitions), identical palettes because extraction is CPU. |
| `lugwall-gpu` | `tests/smoke.rs` + `vk.rs` module tests | Vulkan loader/device selection, invalid inputs, modifier export/round-trip, cross-device/aliased textures, readback, resource lifecycle and device-loss error handling; skips without hardware. |
| `lugwall` | Module tests in `cli`, `ipc`, `pipeline`, `daemon`, `state`, `app` | Clap parsing/exit codes, IPC framing/limits/event ordering/reaping/startup lock, pipeline drain/coalescing/supersession, state corruption/update, startup arg parsing, config glue. |
| `lugwall` | `tests/integration.rs` | Real daemon and CLI flows in sandboxed temp roots: set/batch, events, variant override, reload, restart, workspace attribution, rapid overlapping workspace events with final theme sync, cache, template actions, shutdown. |

## CI checks

`.github/workflows/ci.yml` runs on pushes and pull requests:

1. `cargo fmt --all -- --check`.
2. Clippy default and `--all-features` with `-D warnings`.
3. `cargo test --locked --workspace` and the shipped-templates test, then
   `cargo test --locked --workspace --all-features`.
4. `cargo build --workspace --release --locked`.
5. MSRV job with Rust 1.88 (`cargo check --locked --workspace
   --all-features`).
6. Shader validation: build `lugwall-gpu`, locate generated `effects.spv`,
   run `spirv-val --target-env vulkan1.1`.
7. `cargo-deny check advisories bans licenses sources` using `deny.toml`
   (licenses: MIT/Apache-2.0 incl. LLVM exception, BSD-3-Clause, Unicode-3.0,
   Unlicense, Zlib, 0BSD).
8. Arch container `makepkg` builds for `lugwall-bin` (from `packaging/release.sh
   --dev`) and `lugwall-git`, `.SRCINFO` freshness, `namcap`, package install
   smoke check (binary version, templates, systemd unit).
9. Release-assets check when `lugwall-bin` has a published checksum: downloads
   the release asset, compares checksum and layout, verifies tag/commit source
   equality outside `packaging/`.

## Benchmarks and examples

Examples live under `crates/*/examples/`:

```bash
cargo run --release -p lugwall-wallpaper --features live,gpu --example graphics_bench
cargo run --release -p lugwall-wallpaper --example transition_bench
cargo run --release -p lugwall-colors --example palette_bench
```

- `graphics_bench`: CPU vs GPU scaling/transitions/DMA-BUF transfer/readback/end-to-end
  paint; requires `--features gpu` (use `transition_bench` for CPU-only renderer
  measurements). Supports `--warmup`, `--iterations`, `--samples`, `--live
  MONITOR`.
- `transition_bench`: renderer-only `Transition::prepare`/`render` timings for
  every animated effect at 1080p/1440p/4K using synthetic frames.
- `palette_bench`: extraction cost on 160×90 thumbnails (the reason palettes
  stay on CPU; also documents companion GPU transfer overhead).
- `live_gpu_smoke`: manual live check with a compositor
  (`cargo run --release -p lugwall-wallpaper --features live,gpu --example
  live_gpu_smoke -- <monitor>`); asserts GPU DMA-BUF presentation and paints
  every transition effect. Not suitable for headless CI.
- `graphics_probe`: queries backend availability and graphics info.

## Manual live validation

Physical on-screen pixels cannot be asserted by the hermetic suite. Verify
feature changes on a running compositor with:

```bash
LUGWALL_DEBUG=1 lugwall daemon run --foreground
lugwall status --json
cargo run --release -p lugwall-wallpaper --features live,gpu --example live_gpu_smoke -- DP-1
```

Check `status.graphics` (`selected`, `presentation`, `explicit_sync`,
`fallback_reason`) and `status.runtime` (`outputs.<monitor>` active/pending
counts, sequence counters, presented workspace/wallpaper/sequence, frame
callback readiness, playing path; transition identity/progress/lifecycle and
frame-interval metrics; `counters` completed/started/released/failed,
backpressure retries and peak concurrency). Exercise rapid workspace switching
(`4 → 3 → 4` and `1 → 2 → 3 → 4 → 5 → 6 → 7`), verify all started transitions
complete with `failed_transitions == 0` and the final presented destination
belongs to the last workspace, then verify video playback through `mpvpaper`
starts for the final video workspace and stops after switching away. Template
output updates must follow the final committed workspace. `LUGWALL_DEBUG=1`
emits one start/completion/failure line per transition (including rendered and
presented frame counts and max frame interval), not per-frame logging.

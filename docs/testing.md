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
tests the degraded-capable binary. `cargo check -p lugwall --features live`
verifies CPU-only live presentation without Vulkan. System build dependencies:
`pkg-config` plus FFmpeg development libraries (`libavformat`, `libavcodec`,
`libavutil`, `libswscale`) for headers only: the daemon opens FFmpeg with
`dlopen` and does not link it. The daemon bounds glibc to one arena and pins
`M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` to 256 KiB at startup so released
full-frame buffers are unmapped instead of retained in per-worker arenas.

## Test isolation

- Tests that touch filesystem paths set temporary `HOME`, `XDG_CONFIG_HOME`,
  `XDG_CACHE_HOME`, `XDG_RUNTIME_DIR`, `XDG_DATA_DIRS` and, where needed,
  `LUGWALL_*` variables. Process-environment tests serialize on a per-module
  `ENV_LOCK`.
- Native media tests use committed tiny GIF/MP4 fixtures in
  `crates/lugwall-wallpaper/tests/fixtures/`, decoded through the real FFmpeg
  libraries; no external `mpvpaper` or `ffmpeg` process is spawned. Hook and CLI
  palette tests use a stub `PATH` and temporary scripts where needed.
- The daemon integration tests spawn the built `lugwall` binary and use a fake
  compositor/socket environment; no display is required.
- Network access is not used. Crate dependencies are locked by `Cargo.lock`.

## Test layout

| Crate | Where | What it covers |
|---|---|---|
| `lugwall-core` | `src/config.rs`, `src/paths.rs`, `src/media.rs`, `src/render.rs` module tests | Config defaults/validation/env overrides/provenance, path resolution/fallbacks, media hints, shared effect/easing names, direction and frame limits. |
| `lugwall-cpu` | `src/lib.rs`, `src/transition_tests.rs` module tests | Streaming cover-fit parity against the reference resampler, all effect endpoints/midpoints, slide/wipe/split/circle/zoom/blur semantics, exact circle integer mask, blank/tiny frames. |
| `lugwall-colors` | Module tests in `rgb`, `extract`, `scheme`, `palette`, `cache`, `template/*` | Parsing/HSL/contrast/mix, source sampling and limits, variant ordering and readability, palette JSON round-trip, cache invalidation, template context/filters/strict errors/hooks/quoting/transaction rollback/roll-forward, catalog precedence/seed/restore. |
| `lugwall-colors` | `tests/shipped_templates.rs` | Renders every file in `assets/templates/`, checks no unsubstituted keywords/color presence, validates `palette.json`, renders the full configured set through the catalog and tests seeding. |
| `lugwall-wallpaper` | Module tests in `lib`, `engine_*`, `scene`, `prep`, `media`, `assign`, `decode`, `transition`, `pacing`, `player`, `watch`, `monitor`, `live/*`, `render`, `backend`; `src/tests/{concurrency,lifecycle,media,memory}.rs` | Assignment validation/atomicity, native decoder fixtures/probe/poster, decode caps/cover-fit, scheduler timing, watcher parsing/backoff, monitor JSON parsing, live slot/callback/sync bookkeeping. `src/tests/concurrency.rs` holds the mandatory deterministic concurrency suite A–I (4→3→4, rapid 1..7 overlap, independent clocks, reverse preparation completion, repeated A/B/A/B/A integrity, occluded and exposed transition frame rendering with rendered/composited/occluded/presented counters, mixed image/GIF/video decoder ownership, presentation backpressure not stopping clocks, multi-monitor isolation, deterministic stress with scripted backpressure, and scripted live-media frame delivery with deferred decoder release). `lifecycle.rs`, `media.rs` and `memory.rs` add native GIF/video pipeline tests, release/no-cache behavior, replaced-file redecoding, active-frame byte admission and deferred pending preparation budgets; media tests cover the native MP4 sample table parser, rewind timelines, palette thumbnails and single-frame first-frame decoding. |
| `lugwall-wallpaper` | `tests/engine_graphics.rs` | Headless GPU paint path, multi-monitor CPU paints, CPU fallback after simulated GPU failures. |
| `lugwall-wallpaper` | `tests/fallback_selection.rs` | CPU/GPU/auto backend selection rules and fallback reasons without requiring a display. |
| `lugwall-wallpaper` | `tests/gpu_correctness.rs` (hardware-gated) | CPU reference vs GPU scaling (Lanczos3/Triangle/crop/odd sizes/1080p), all transition effects/directions, easing curves, alpha, exact endpoints and circle masks; tolerances at most one 8-bit level (MAE < 0.5 scaling, < 0.05 transitions), identical palettes because extraction is CPU. |
| `lugwall-gpu` | `tests/smoke.rs` + `src/vk/tests.rs` module tests | Vulkan loader/device selection, invalid inputs, modifier export/round-trip, cross-device/aliased textures, readback, resource lifecycle, allocation-budget release, in-place transition frame updates and device-loss error handling; skips without hardware. |
| `lugwall` | Module tests in `cli` (`cli/tests.rs`, `cli/commands.rs`), `ipc` (`ipc/tests.rs`), `pipeline` (`pipeline/{runtime,chains,config}.rs`), `daemon` (`daemon/{rpc,process,tests}.rs`), `state`, `app` | Clap parsing/exit codes, IPC framing/limits/event ordering/reaping/startup lock, pipeline drain/coalescing/supersession, state corruption/update, startup arg parsing, config glue. |
| `lugwall` | `tests/integration.rs` + `tests/integration/{daemon,cli,workspace}.rs` | Real daemon and CLI flows in sandboxed temp roots: set/batch, events, variant override, reload, restart, workspace attribution, rapid overlapping workspace events with final theme sync, cache, template actions, shutdown. |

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
callback readiness, playing path, `playback_paths`,
`playback_frames_decoded/presented/dropped/errors`; transition
identity/progress/lifecycle and frame-interval metrics; `counters`
completed/started/released/failed, playback counters, backpressure retries and
peak concurrency). Exercise rapid workspace switching (`4 → 3 → 4` and
`1 → 2 → 3 → 4 → 5 → 6 → 7`), verify all started transitions complete with
`failed_transitions == 0`, the final presented destination belongs to the last
workspace, and an animated workspace keeps `playback_frames_decoded` and
`playback_frames_presented` increasing. While the animation plays,
`pgrep -a 'mpvpaper|ffmpeg'` must be empty (playback is native). Verify the
outgoing video decoder remains in `playback_paths` during its transition and
disappears after release, and that two screenshots of a playing video differ.
Template output updates must follow the final committed workspace.
`LUGWALL_DEBUG=1` emits one start/completion/failure line per transition
(including rendered and presented frame counts and max frame interval), not
per-frame logging.

Latest verification on Hyprland 0.57.2 / HDMI-A-1 with runtime `circle` +
`linear` 200 ms transitions on the default `auto`/CPU path (`selected: cpu`,
`presentation: wl_shm`): a `4 → 3 → 4` burst ran 3 concurrent transitions
(counters cumulative: 8 started = completed = released, 0 failed, 3 occluded / 9
composited frames) and settled on workspace 4; a 50 ms `1 → … → 7` burst ran up
to 4 concurrent transitions (17 started = completed = released, 0 failed, 11
occluded / 20 composited frames) and settled on workspace 7. A workspace
assigned a real MP4 produced increasing `playback_frames_decoded` and
`playback_frames_presented` (40/40 during the check) with zero
`playback_errors`, two `grim` screenshots 0.15 s apart differed, no
`mpvpaper`/`ffmpeg` children existed, and the decoder stopped after switching
away (daemon 63.9 MiB while playing, 16.0 MiB after stop, 9 threads). The
CPU-only `--features live` build, release `live,gpu` build and all-features
CPU/GPU tests all pass.

Final memory verification used the isolated-daemon suite on Hyprland 0.57.2 /
HDMI-A-1 1920×1080: fresh startup, 10 sequential still previews, five rapid
workspace bursts, all effects, 4K/1440p previews, three MP4 and two GIF playback
cycles, then a 15 s switching loop. The strict static and animated checks sample
an isolated fresh daemon after startup/settle:

- **Static, auto/CPU:** 6.7–7.1 MiB steady RSS across runs (target < 10 MiB), peak ≈22 MiB
  during the initial 1080p decode.
- **Animated MP4, auto/CPU:** 62.7–63.5 MiB steady RSS and peak 63.5 MiB over a
  15 s playback run that loops twice (target < 70 MiB); 422 frames decoded, 422
  presented, 0 errors, zero `mpvpaper`/`ffmpeg` children, `threads ≈ 9`.
- **CPU playback then stop:** FFmpeg libraries unload when the last decoder
  closes; the daemon drops from ≈63 MiB to ≈15–27 MiB depending on palette/template
  work (some transitive shared-library/allocator pages stay mapped), and a fresh
  static startup is 6.7–7.1 MiB.
- **Full suite:** peak RSS dropped from 572 MiB (GPU) / 646 MiB (CPU) to
  121 MiB (explicit GPU) / 130 MiB (CPU) during rapid-transition stress, with
  stress-settled CPU at ≈47 MiB while the final queue drains and no failed
  transitions. GPU explicit mode remains opt-in; `auto` selects CPU.

Details and root causes are in
[fixes/memory-bounded-rendering.md](fixes/memory-bounded-rendering.md).

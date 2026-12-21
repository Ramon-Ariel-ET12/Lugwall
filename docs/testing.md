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
| `lugwall-core` | `src/config.rs`, `src/paths.rs`, `src/media.rs`, `src/render.rs` module tests | Config defaults (600 ms / ease-in-out) / validation / explicit-value preservation / env overrides / provenance / atomic animation persistence, path resolution/fallbacks, media hints, shared effect/easing names, easing curve exactness/monotonicity/distinctness, direction and frame limits. |
| `lugwall-cpu` | `src/lib.rs`, `src/transition_tests.rs` module tests | Streaming cover-fit parity against the reference resampler, all effect endpoints/quarter-points, pairwise effect distinctness at intermediate progress, each easing changing every animated effect, slide/wipe/split/circle/zoom/blur semantics, exact circle integer mask, blank/tiny frames. |
| `lugwall-colors` | Module tests in `rgb`, `extract`, `scheme`, `palette`, `cache`, `template/*` | Parsing/HSL/contrast/mix, source sampling and limits, variant ordering and readability, palette JSON round-trip, cache invalidation, template context/filters/strict errors/hooks/quoting/transaction rollback/roll-forward, catalog precedence/seed/restore. |
| `lugwall-colors` | `tests/shipped_templates.rs` | Renders every file in `assets/templates/`, checks no unsubstituted keywords/color presence, validates `palette.json`, renders the full configured set through the catalog and tests seeding. |
| `lugwall-wallpaper` | Module tests in `lib`, `engine_*`, `scene`, `prep`, `media`, `assign`, `decode`, `transition`, `pacing`, `player`, `watch`, `monitor`, `live/*`, `render`, `backend`; `src/tests/{concurrency,lifecycle,media,memory}.rs` | Assignment validation/atomicity, native decoder fixtures/probe/poster, decode caps/cover-fit, scheduler timing, watcher parsing/backoff, monitor JSON parsing, live slot/callback/sync bookkeeping. `src/tests/concurrency.rs` holds the mandatory deterministic concurrency suite A–I (4→3→4, rapid 1..7 overlap, independent clocks, reverse preparation completion, repeated A/B/A/B/A integrity, occluded and exposed transition frame rendering with rendered/composited/occluded/presented counters, mixed image/GIF/video decoder ownership, presentation backpressure not stopping clocks, multi-monitor isolation, deterministic stress with scripted backpressure, and scripted live-media frame delivery with deferred decoder release). `lifecycle.rs`, `media.rs` and `memory.rs` add native GIF/video pipeline tests, release/no-cache behavior, replaced-file redecoding, active-frame byte admission and deferred pending preparation budgets; media tests cover the native MP4 sample table parser, rewind timelines, palette thumbnails and single-frame first-frame decoding. |
| `lugwall-wallpaper` | `tests/engine_graphics.rs` | Headless GPU paint path, multi-monitor CPU paints, CPU fallback after simulated GPU failures. |
| `lugwall-wallpaper` | `tests/fallback_selection.rs` | CPU/GPU/auto backend selection rules and fallback reasons without requiring a display. |
| `lugwall-wallpaper` | `tests/gpu_correctness.rs` (hardware-gated) | CPU reference vs GPU scaling (Lanczos3/Triangle/crop/odd sizes/1080p), all transition effects/directions/easings at 0/0.25/0.5/0.75/1, easing curves, alpha, exact endpoints and circle masks; tolerances at most one 8-bit level (MAE < 0.5 scaling, < 0.05 transitions), identical palettes because extraction is CPU. |
| `lugwall-gpu` | `tests/smoke.rs` + `src/vk/tests.rs` module tests | Vulkan loader/device selection, invalid inputs, modifier export/round-trip, cross-device/aliased textures, readback, resource lifecycle, allocation-budget release, in-place transition frame updates and device-loss error handling; skips without hardware. |
| `lugwall` | Module tests in `cli` (`cli/tests.rs`, `cli/commands.rs`), `ipc` (`ipc/tests.rs`), `pipeline` (`pipeline/{runtime,chains,config}.rs`), `daemon` (`daemon/{rpc,process,tests}.rs`), `state`, `app` | Clap parsing/exit codes, IPC framing/limits/event ordering/reaping/startup lock, pipeline drain/coalescing/supersession, state corruption/update, startup arg parsing, config glue. |
| `lugwall` | `tests/integration.rs` + `tests/integration/{daemon,cli,workspace}.rs` | Real daemon and CLI flows in sandboxed temp roots: set/batch, events, variant override, reload, restart, workspace attribution, rapid workspace events with latest-wins supersession and final theme sync, `wallpaper.transition` validation/atomic config persistence across restart, cache, template actions, shutdown. |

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

Latest verification on Hyprland 0.57.2 / HDMI-A-1 with the default `auto`/CPU
path (`selected: cpu`, `presentation: wl_shm`): live workspace transitions
reported the first presented frame at progress `0.0` in `running` state and
completed with the full configured duration (`visible=700.9–715.0ms` for 700 ms
and `visible=1002.0–1025ms` for 1000 ms; frame scheduler quantization is added,
never subtracted from the animation clock). A 1000 ms transition kept the same
sequence active through every status poll with no re-assert or cut overlapping
it. Diagnostics never show a false active gap while a frame is rendering or
being presented: the in-flight transition is included in
`active_transitions`. During an animated switch, playback frames kept decoding
while the transition was active, then `playback_frames_presented` increased
once the animated path became top; two `grim` screenshots of the playing video
differed, no `mpvpaper`/`ffmpeg` children existed, and switching to static kept
the outgoing decoder in `playback_paths` during all transition samples and
removed it after release.

Reproducible live regression script (isolated daemon, generates a 1920×1080
MP4 fixture or accepts `--video /path/to/real-1080p.mp4`, calls `hyprctl`
workspace switches, continuously samples `/proc/<pid>` memory and enforces the
strict binary-MiB gates). Stop the installed daemon first: the script refuses to
run while another `lugwall __daemon` process exists, so duplicate instances can
never be measured accidentally.

```bash
lugwall daemon stop
python3 scripts/memory_regression.py \
  --binary target/release/lugwall \
  --static-seconds 30 --animated-seconds 10 --idle-seconds 30 \
  --json-out /tmp/lugwall-memory.json
```

Use `--video /path/to/1920x1080.mp4` to exercise a real user video wallpaper in
place of the generated test video, and `--binary /usr/bin/lugwall` to validate
the installed package binary directly. `--keep` preserves the temporary config,
fixtures, log and daemon environment. The script always enforces
`STATIC_RSS_MIB < 10` and `ANIMATED_RSS_MIB < 70` (binary MiB, strict `<`), and
returns nonzero on any failure. Full JSON includes every memory sample, PSS/USS/
anon/file totals, `/proc/<pid>/maps` FFmpeg/Vulkan/LLVM RSS, Wayland/GPU pool
bytes, threads, children, screen hashes, playback stats, per-daemon PID/exe/
cmdline identity and the five gates (`STATIC_RSS_MIB`, `ANIMATED_RSS_MIB`,
`REAL_PLAYBACK`, `RESOURCE_CLEANUP`, `DAEMON_UNIQUE`).

Build and install the corrected package from the exact local working tree
(including uncommitted fixes), stop the old daemon, start the installed one via
the compositor-compatible launcher, and verify package ownership/executable/PID
with:

```bash
scripts/setup_lugwall_git.sh
```

The script snapshots tracked and untracked source files (respecting
`.gitignore`, excluding `target/`), pins a `.dirty` package version when the
working tree is not clean, runs the repository PKGBUILD's `build`/`check`/
`package` phases in a temporary makepkg directory, installs the resulting
`lugwall-git` package with pacman, and reports the installed version, PID,
executable path and memory. It never modifies `~/.config/lugwall` or your
wallpaper files, and leaves the direct audit binary at `target/release/lugwall`
untouched. It requires an Arch-like system with `makepkg` and interactive sudo
for pacman; reruns are safe and idempotent.

Latest strict script run on Hyprland 0.57.2 / HDMI-A-1 1920×1080 / RADV RENOIR
with the user's real 1920×1080 MP4 (`ssstwitter.com_1796461973534.mp4`, 10.4 s)
supplied through `--video`, 300 ms transitions, 30 s static window, 10 s
animated windows and 30 s idle (final run, all five gates PASS):

- **Fresh static, auto/CPU, continuous 30 s window:** all 31 samples stayed at
  **6.43 MiB RSS** (`max 6588 kB`, growth 0 KiB; PSS max 3.90, USS max 3.87;
  anon max 1064 kB, file max 5524 kB; `threads=8`, no children, no FFmpeg or
  Vulkan/LLVM mappings, no playback). Initial HWM ≈21 MiB from the first static
  decode/transition.
- **Static navigation:** 7.38 MiB RSS; all FFmpeg/Vulkan mappings absent and no
  playback/live-frame ownership after settle.
- **Animated 1080p MP4 playing (from static, 10 s continuous window):** max
  **62.75 MiB RSS** (PSS max 49.96, USS max 47.46, anon max 42.86 MiB,
  file max 17.96 MiB; 39 samples); 239 decoded and 239 presented frames advanced
  during the window with zero dropped/errors and maximum presentation gap
  0.0 s; one running decoder session; two `grim` screenshots differed; zero
  children/external players.
- **Fresh animated daemon restart on the 1080p MP4 (10 s window):** max
  **62.75 MiB RSS** (PSS 48.23, USS 45.53, anon 42.09 MiB, file 22.17 MiB;
  FFmpeg RSS 5.28 MiB, no Vulkan/LLVM), 240 decoded / 240 presented with max
  presentation gap 0.0 s, decoder running, zero errors, screen hash changed.
- **Return to static after animation:** 7.54 MiB RSS (PSS 4.89, USS 4.85);
  FFmpeg libraries unmapped (`ffmpeg_mapped=false`), no playback sessions/live
  frames/active or pending transitions, `threads=9` (one lazy reaper). Fresh
  animated release: 7.33 MiB RSS (PSS 4.62, USS 4.58), same cleanup.
- **Animated B + repeated animated MP4/GIF visits + static return:** animated B
  58.86 MiB RSS (23 decoded / 16 presented at sample); after repeated visits
  **8.70 MiB RSS** (PSS 5.82, USS 5.76), no playback sessions/live frames/
  children/FFmpeg mappings.
- **Rapid burst across static and animated workspaces:** **8.95 MiB RSS** after
  drain (PSS 6.06, USS 6.01); started=completed=released=66, zero failed
  transitions, max concurrent 4, max pending 20; peak HWM 255.01 MiB while
  several decoder/transition references coexisted (playback deliberately
  continues during transitions and all memory is released on drain).
- **Final 30 s idle window:** all 31 samples stayed at **8.95 MiB RSS**
  (`max 9160 kB`, growth 0 KiB; PSS 6.06, USS 6.00 MiB; anon 3248 kB, file
  5912 kB, shmem 0 kB; `threads=9`, no decoder workers/children), target
  < 10 MiB.
- **Wayland pools at idle:** `live_shm_pool_bytes=24,883,200` (3 × 1920×1080×4
  ARGB slots per output, kernel-shared backing outside process RSS);
  `retired_shm_pool_bytes=0`, `graveyard_shm_pool_bytes=0`,
  `live_gpu_pool_bytes=0`; `frame_callbacks_outstanding=1`. Total daemon RSS +
  live Wayland pool at idle is ≈32.7 MiB; both reported separately.
- **Daemon identity/uniqueness:** both daemon sessions were verified as
  `target/release/lugwall __daemon --foreground --config … --socket … --state …`
  with matching `/proc/<pid>/exe`, count 1 in `/proc` at every sample, no
  children, and no leftover process after stop.
- **Transition timing (300 ms configured, clean static switch):**
  `prep_duration_ms=11.07`, `admission_to_first_submit_ms=16.29`,
  `first_submit_to_present_ms=1.29`, `event_to_first_visible_ms=28.71`; live
  completion log `visible=302.5ms`, `admitted_elapsed=320.1ms`; first sampled
  progress 0.0558 at 10 ms polling cadence (deterministic tests assert exact
  progress 0.0 on the first presented frame).
- **Real-wallpaper direct check:** with an isolated copy of the user's actual
  assignment map, fresh ws1 static `HVTMQUKbwAE7QX6.jpg` measured 7.26 MiB RSS,
  ws6 `ssstwitter.com_1796461973534.mp4` measured 61.38 MiB RSS (67 decoded /
  61 presented, one running decoder, screenshots differed), and returning to ws1
  released the decoder (`playback_paths=[]`) at 8.29 MiB RSS.
- **Old installed package check:** running the same probe against the stale
  `/usr/bin/lugwall` (`lugwall-git 0.2.2.r31.gc41dc91-1`) failed with fresh
  static 87–110 MiB RSS, animated 159 MiB, mapped FFmpeg+Vulkan/LLVM libraries,
  and a burst at 378 MiB RSS; the script returned nonzero as required.

Additional verification used a real 1080p MP4 on an isolated daemon with
700 ms/1000 ms live switches: all seven effects (`slide`, `fade`, `zoom`,
`blur`, `wipe`, `circle`, `split`) presented their first frame at progress 0
with distinct mid-animation screenshots; continuous playback rose from
`decoded=58→76`, `presented=34→52` with zero errors, and rapid traversal ran
12 transitions concurrently (max 4 at once), all starting, completing and
releasing with zero failures. The CPU-only `--features live` build, release
`live,gpu` build, all-features CPU/GPU tests and explicit GPU engine/graphics
tests pass; GPU explicit mode remains opt-in and exceeds 70 MiB because
RADV/LLVM shared libraries alone are ~30 MiB.

Details and root causes are in
[fixes/memory-bounded-rendering.md](fixes/memory-bounded-rendering.md).

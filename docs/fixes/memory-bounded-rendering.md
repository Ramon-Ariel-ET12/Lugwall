# Memory-bounded rendering, media and lifecycle

## Symptoms

- Long-lived daemon RSS grew into the hundreds of megabytes after ordinary
  workspace switching, 4K previews and video/GIF playback. On the reference
  Hyprland/RADV suite the baseline was 570 MiB steady / 572 MiB peak for explicit
  GPU and 517 MiB steady / 646 MiB peak for CPU.
- Fresh static daemons still paid for FFmpeg shared libraries linked at startup
  and for full-frame caches/poster decoding even when no animated media was
  playing; explicit GPU/RADV added roughly 30 MiB of driver/LLVM pages before
  any wallpaper was decoded.
- Workspace bursts could keep decoded source images and per-transition targets
  alive far beyond the visible frame, and playback queues held several 1080p
  BGRA buffers per stream.

## Recurrence after reboot: stale installed package (2026-12-21)

The post-reboot 150+ MiB report was reproduced against the actually running
process, not against the source build:

- Hyprland autostart (`~/.config/hypr/modules/autostart.lua`) runs
  `lugwall daemon run`, which resolved to `/usr/bin/lugwall` from the installed
  `lugwall-git 0.2.2.r31.gc41dc91-1` package. The working tree had later memory
  fixes, but the newer package tarballs in `packaging/aur/lugwall-git/` had not
  been installed (the earlier install was blocked by sudo authentication).
- The running old daemon was a static wallpaper and measured **153,744 kB
  RSS** (PSS 112,993 kB, USS 85,464 + 20,680 kB): `graphics.selected = "gpu"`
  mapped `libLLVM.so` + `libvulkan_radeon.so` (+ FFmpeg libraries) and
  `status.runtime` still exposed the old `frame_cache_bytes = 49,766,400`
  (6 cached 8.29 MiB frames) and `preloaded_cache_bytes = 8,388,608` fields.
  A cold isolated run of the same old binary measured 101,368 kB static (GPU +
  libraries + one cached frame), and 153,676 kB with the animated workspace
  active (decoder heap 69 MiB + GPU/LLVM/FFmpeg file pages). The old binary
  cannot satisfy either strict budget: it predates the removal of full-frame
  caches and the `auto` → CPU policy in `7958f21`.
- The current source/working-tree build measured 6–7 MiB static, ~58–61 MiB
  animated 1080p and ~7.4–9 MiB after returning to static/idle in the same
  isolated setup. The production fix is therefore to build and install the
  corrected `lugwall-git` package from the validated working tree, then verify
  that `/proc/<pid>/exe` is `/usr/bin/lugwall` and the diagnostics no longer
  contain `frame_cache_bytes`/`preloaded_cache_bytes`.
- `scripts/setup_lugwall_git.sh` automates that path: it snapshots tracked and
  untracked working-tree files (respecting `.gitignore`, excluding `target/`),
  pins a local/dirty package version, runs the repository PKGBUILD's normal
  build/check/package phases in a temporary makepkg directory, stops old
  daemons gracefully, installs/upgrades `lugwall-git`, starts the installed
  daemon with the compositor-compatible `lugwall daemon run` launcher, and
  verifies package ownership, executable path, PID uniqueness and status. It
  never writes to `~/.config/lugwall`, wallpaper libraries or other user data.

## Root causes

1. **Persistent full-frame retention.** Entry/byte-bounded `frame_cache` and
   `preloaded` caches were still full-resolution frames; completed snapshots
   retained pixels; each active transition held source/destination plus private
   target buffers. Count-only caps multiplied memory by 4K frames.
2. **Unconditional media decode and eager libraries.** Still images invoked the
   native FFmpeg probe; FFmpeg shared libraries and their large transitive
   dependency graph were mapped at process start (or loaded for every probe);
   `image` decoding of a still and poster decoding for animated media allocated
   full RGB/RGBA buffers even while playback was running.
3. **Playback queueing.** A bounded queue per decoder plus engine pending frames
   and live/transition snapshots could hold many full BGRA frames concurrently;
   frames were decoded ahead of their media timestamps.
4. **Allocator retention.** Freed full-frame `Vec`s raised glibc's dynamic mmap
   threshold and stayed in the heap/thread arenas; the process RSS plateaued
   above the live application working set.
5. **Default graphics policy.** `auto` initialized Vulkan/RADV on GPU systems,
   mapping `libLLVM.so`/`libvulkan_radeon.so` (~30 MiB RSS) even for a static
   wallpaper, which is incompatible with a <10 MiB static budget.
6. **Transition/lifecycle gaps.** GPU budget failures could leave stale
   `Frame::Gpu` snapshots pinning a failed device; staging accounting used the
   requested size instead of the driver allocation; retired/graveyard Wayland
   pools had no aggregate cap; a failed SHM write left a slot busy; withheld
   frame callbacks could accumulate.

## Fixes

- **Streaming resampler.** `lugwall-cpu/src/scale.rs` performs separable
  Lanczos3/Triangle cover-fit with one output allocation, one scratch row and
  flat tap tables instead of the image crate's full-size float intermediate.
- **No full-frame caches.** Removed `frame_cache`/`preloaded` and their
  diagnostics; completed snapshots retain metadata only; instant cuts to
  animated media complete without allocating an initial frame; transitions
  decode a source poster lazily when leaving an animated layer and reuse one
  full-resolution target per active transition after presentation. Budgets are
  now `MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 96 MiB` and
  `MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 24 MiB`; pending work remains
  sequence-ordered and every started transition completes.
- **Lazy FFmpeg + native MP4 demux.** The C shim opens only
  `libavcodec`/`libavutil`/`libswscale` with `dlopen` on first media use and
  `dlclose`s them when the last decoder closes. `media/mp4_demux.c` parses ISO
  BMFF sample tables (`stts`/`ctts`/`stss`/`stsc`/`stsz`/`stco`/`st64`, `avcC`,
  `hvcC`, `esds`) so MP4/MOV/M4V never load `libavformat`; other containers use
  lazily loaded `libavformat` as fallback. `build.rs` requests FFmpeg headers
  through `pkg-config` only; no FFmpeg library is linked into the executable.
  Stills decode through the `image` crate without touching FFmpeg;
  `media::first_frame` decodes one frame for animated media and reuses a cached
  poster before decoding.
- **Bounded playback pipeline.** `NativePlayer` paces each decoder to its media
  timeline, sends through a rendezvous `sync_channel(0)` and waits for a
  `frame_consumed` acknowledgment; at most one decoded BGRA frame is live outside
  the decoder. The engine keeps one pending frame slot and clears the retained
  live frame after each published frame. Native decoders keep running while an
  active transition source/destination or the completed top layer references
  their path, so transitions animate from live media; once the last reference
  releases the session is removed, its live frame is dropped and a bounded
  reaper joins the stopped worker off the paint thread. Stopped terminal
  transitions that became occluded before presentation release immediately
  instead of retaining their frame budgets. Palette extraction samples a ≤160 px
  PNG thumbnail written next to the full poster so it never decodes a full
  poster while playback runs.
- **Allocator and binary hygiene.** The daemon sets `M_ARENA_MAX = 1` and pins
  `M_MMAP_THRESHOLD`/`M_TRIM_THRESHOLD` to 256 KiB so released full frames are
  unmapped rather than retained. After the last decoder closes the FFmpeg shim
  also reclaims clean file-backed pages of NODELETE companion libraries
  (libstdc++/libglib) and trims free heap; the engine also trims idle glibc
  heap when an output has no transitions, pending preparation or playback.
  These are allocator/file-page hygiene after explicit ownership release, not a
  leak mask; PSS/USS and mappings remain observable. Release builds use fat LTO,
  `opt-level = "s"` and `panic = "abort"`.
- **Graphics/backend policy.** `auto` selects the memory-bounded CPU renderer and
  `wl_shm`; explicit `graphics.backend = "gpu"` remains the hardware
  Vulkan/DMA-BUF path. GPU fallback clears every reachable GPU frame and drops
  presentation state; texture drops release budget accounting after device loss;
  staging reservations account for the driver allocation size; transition
  updates reuse blur state when only the destination changed.
- **Wayland pools/pacing.** `MAX_RETIRED_POOL_BYTES = 256 MiB` caps
  unreleased generations; failed SHM writes restore slot availability; SHM
  error paths destroy partial pools/buffers; at most one frame callback is
  outstanding per output with fallback pacing.

## Measured result

Isolated daemons on Hyprland 0.57.2 / HDMI-A-1 1920×1080 / RADV RENOIR, same
scenario harness (fresh startup, 10 sequential still previews, five rapid
workspace bursts, all effects, 4K/1440p previews, three MP4 and two GIF playback
cycles, 15 s switching loop):

| Scenario | Baseline | Final |
|---|---|---|
| Static fresh daemon (`auto`/CPU) | 68.6 MiB steady / 68.6 MiB peak (CPU-linked build) | **≈6.5–7.1 MiB** steady / ≈21 MiB initial-decode peak (target < 10 MiB) |
| Static after visiting animated and idling 30 s | ≈90–100 MiB before occlusion/ownership fixes | **≈7.7–9.1 MiB RSS** (PSS ≈5–6.3, USS ≈5–6.2 MiB; target < 10 MiB) |
| Continuous 1080p MP4, `auto`/CPU | 146–467 MiB RSS / 504–646 MiB peak | **≈51–63 MiB RSS** while playing (target < 70 MiB), decoded/presented increasing, 0 errors |
| Media switch-away/stop, `auto`/CPU | 400+ MiB retained | Playback ≈51–63 MiB; after release ≈7.5–9.1 MiB, no sessions/live frames/active transitions, decoder thread joined |
| Rapid burst across multiple animated/static paths | Unbounded/stuck transitions | **≈254 MiB HWM** while several decoders + active transitions coexist (playback continues by design), returns **≈9.1 MiB** after drain, 0 failed transitions |
| Full suite, explicit GPU | 570 MiB steady / 572 MiB peak | ≈51 MiB idle, **121 MiB peak** during rapid transitions/media, 0 failed transitions |
| Full suite, CPU (`auto`/`backend=cpu`) | 517 MiB steady / 646 MiB peak | ≈6.8 MiB idle, **130 MiB peak** during rapid transition stress, 0 failed transitions |

The strict animated and media checks stay below 70 MiB steady on the default CPU
path; explicit GPU mode remains opt-in and exceeds 70 MiB because the RADV/LLVM
shared libraries alone are ~30 MiB. During rapid transitions that reference
several distinct animated paths, continuing playback intentionally raises the
temporary peak (≈254 MiB observed) until references release. System VRAM usage
excludes other desktop clients and was not reduced; Lugwall's GPU texture budget
accounting and Wayland pool cleanup target its own resources.

## Regression coverage

- `crates/lugwall-wallpaper/src/tests/memory.rs`: no full-frame cache retention
  across repeated presents, active-frame byte admission with ordered pending
  requests, deferred pending preparation budget.
- `crates/lugwall-wallpaper/src/tests/lifecycle.rs`: frame/source release after
  transitions, replaced-file redecoding, frame-ready gating and lifecycle
  invariants.
- `crates/lugwall-wallpaper/src/media/mod.rs` tests: native MP4 sample-table
  decoding/rewind timelines, GIF/MP4 probes, single-frame `first_frame`, poster
  and palette-thumbnail generation.
- `crates/lugwall-wallpaper/src/tests/media.rs`: live GIF/video transitions,
  playback continuing during transitions, reference-based session stop/pruning,
  startup/error diagnostics, rapid media switches, repeated animated visits.
- `crates/lugwall-wallpaper/src/tests/concurrency.rs`: preparation and first-
  presentation delay clock tests, live wall-clock timestamps after slow
  presentation, in-flight transition visibility in diagnostics, blocked-terminal
  occlusion release, backpressure without clock shortening, independent clocks
  and rapid traversal concurrency.
- `crates/lugwall-wallpaper/src/player.rs` tests: stopped decoder reaped without
  new playback and corrupt-media decoder error propagation.
- `scripts/memory_regression.py`: live isolated-daemon memory/playback/timing
  probe enforcing the strict binary gates `< 10 MiB` static RSS and
  `< 70 MiB` animated RSS on a real Hyprland session. It refuses to start while
  another Lugwall daemon exists, identifies the actual daemon PID/executable/
  cmdline, samples `/proc/<pid>` RSS/PSS/USS/anon/file continuously during a
  30 s clean static window, a 10 s animated 1080p playback window, a fresh
  animated-daemon startup and a 30 s final idle window, verifies real playback
  (decoder sessions, advancing decoded/presented counters, no stalls, changing
  screenshots when `grim` is available), checks FFmpeg/Vulkan mappings and
  children/threads/cleanup, exercises repeated visits and rapid bursts, writes
  a full JSON report (with separate Wayland/GPU pool bytes), prints PASS/FAIL
  gates and exits nonzero on any failure. Use `--video /path/1920x1080.mp4` to
  run the animated scenario with a real user wallpaper instead of generating
  one.
- `scripts/setup_lugwall_git.sh`: builds and installs a `lugwall-git` package
  from the exact local working tree (including uncommitted fixes) and starts
  the installed daemon; documented in `docs/testing.md` and the web installation
  page.
- `crates/lugwall-cpu/src/scale.rs`: streaming resampler parity against the
  reference image resampler.
- `crates/lugwall-gpu/src/vk/tests.rs`: in-place transition frame updates and
  allocation-budget release.
- `docs/testing.md` documents the isolated-daemon memory/load verification.

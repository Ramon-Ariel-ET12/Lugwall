# Memory-bounded rendering and caches

## Symptoms

- Long-lived daemon RSS grew into the hundreds of megabytes after ordinary
  workspace switching, 4K previews and video/GIF playback (measured on Hyprland
  with RADV: 570 MiB steady / 572 MiB peak on GPU, 517 MiB steady / 646 MiB peak
  on CPU in the reproduction suite).
- Revisiting the same still wallpaper decoded it again and re-allocated its
  frame even when the cover-fitted frame was cached.
- A burst of workspace events could keep up to 64 prepared decoded images in
  memory while waiting for an active transition slot.

## Root causes

1. `cover_fit_bgra` delegated to the image crate's generic resampler, which
   copies the whole source and materialises a full-size `f32` intermediate
   (about 132 MiB for 4K).
2. `NativePreparer` ran the FFmpeg probe and then decoded the same still a second
   time through the image crate; `probe` allocated a full second frame just to
   detect animation.
3. Frame/media caches were count-only, and the frame cache did not suppress
   preparation on a cache hit; decoded media was also copied into a separate
   cache on every admission.
4. Concurrent transitions were limited only by a count (16 per output), not by
   frame bytes; each active transition retained private targets and snapshots.
   Pending bursts submitted preparation for every request without a byte budget.
5. Freed full-frame buffers were retained in per-thread glibc malloc arenas.
6. On the GPU path, budget failures switched permanently to CPU while stale
   `Frame::Gpu` snapshots could still pin the failed device, and staging
   accounting reserved the requested rather than the driver-aligned size. On the
   live path, retired/graveyard pools had no aggregate cap, a failed SHM write
   left a slot permanently busy, and a withheld frame callback accumulated
   callbacks.

## Fixes

- Streaming separable cover-fit resampler in `lugwall-cpu/src/scale.rs`: same
  Lanczos3/Triangle arithmetic and crop geometry, but only the output buffer,
  one row scratch and flat tap tables are allocated (`malloc_trim` workaround
  removed).
- `media::probe` checks for a second frame without converting or allocating it
  (`lw_media_next_frame` accepts a null destination); `NativePreparer` uses the
  probe's first frame for stills and animated media (one decode).
- Byte- and count-bounded caches (`PRELOADED_CAP = 8`, `PRELOADED_BYTES_CAP =
  8 MiB`; `FRAME_CACHE_CAP = 8`, `FRAME_CACHE_BYTES_CAP = 48 MiB`). A cover-fit
  cache hit creates metadata-only `PreparedMedia` and skips preparation; prep
  results are not duplicated into the media cache on admission.
- Per-output active frame byte budget (`MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT = 128
  MiB`, including destination snapshot, private targets and blur intermediates)
  admission gating; prepared pending media capped at
  `MAX_PENDING_PREPARED_BYTES_PER_OUTPUT = 64 MiB` with deferred scheduling in
  sequence order. Both limits queue work instead of dropping events, so every
  started transition still completes and ordering is preserved.
- The daemon sets `M_ARENA_MAX = 1` for glibc (`libc::mallopt`) so freed
  decode/transition buffers are reused instead of retained in per-worker arenas.
- GPU fallback clears every reachable `Frame::Gpu` from outputs and caches,
  converts the current snapshots to CPU frames, and detaches GPU state; texture
  drops release budget accounting even after device loss; `Transition` updates
  changed live frames in place without re-preparing blur when only the new frame
  changed; staging reservations account for the driver's actual allocation size.
- Live backend: `MAX_RETIRED_POOL_BYTES = 256 MiB` refuses new pool creation when
  unreleased retired/graveyard generations would exceed the cap; a failed SHM
  write restores slot availability; `ensure_shm` error paths destroy constructed
  buffers/pool; at most one frame callback is outstanding per output (fallback
  pacing keeps committing without arming more).

## Measured result

Isolated daemon over Hyprland 0.57.2 / HDMI-A-1 / RADV, same scenario suite
(startup, 10 sequential still previews, 5 rapid burst rounds, all effects,
4K/1440p previews, 3 video + 2 GIF playback cycles, 15 s long switching loop):

| Backend | Before RSS / peak | After RSS / peak |
|---|---|---|
| GPU | 570 MiB / 572 MiB | 164 MiB / 164 MiB |
| CPU | 517 MiB / 646 MiB | 215 MiB / 215 MiB |

System VRAM usage excludes other desktop clients and was not reduced; the
change targets Lugwall's resident memory and GPU texture budget cleanup.

## Regression coverage

`crates/lugwall-wallpaper/src/tests/memory.rs` covers byte-budget cache eviction,
cache-hit preparation skipping, active-frame byte admission with ordered pending
requests, and deferred pending preparation budgets. `crates/lugwall-cpu/src/scale.rs`
tests compare the streaming resampler with the reference image resampler;
`src/vk/tests.rs` covers in-place transition frame updates and budget accounting.
See [Testing](../testing.md).

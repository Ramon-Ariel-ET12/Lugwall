# `lugwall-cpu`

Software rendering backend. It owns the CPU pixel work so the wallpaper engine
keeps media decoding, lifecycle, pacing and presentation, while both CPU and GPU
backends implement the same contract from `lugwall-core::render`.

## Modules

| Module | Responsibility |
|---|---|
| `lib.rs` | Public exports and module wiring. |
| `scale.rs` | `cover_fit_bgra` streaming separable cover-fit resampler: Lanczos3 upsample, Triangle downscale, identity copy shortcut; one output allocation plus row/tap-table scratch, no full-frame source copy or float image intermediate. |
| `transition.rs` | `Transition`: `new`, `new_shared`, `update_shared`, `prepare`, `render`; all eight effects (`slide`, `fade`, `zoom`, `blur`, `wipe`, `circle`, `split`, `cut`), blur preparation, per-row `circle` interval copies, SWAR fade and bilinear zoom. |
| `transition_tests.rs` | Transition effect and resampling reference tests. |

## Contract

- `Effect`, `Easing`, `Direction` and `TransitionSpec` come from
  `lugwall-core::render`; this crate never defines a parallel enum.
- Pixel format is packed 4-byte BGRA (ARGB8888 little-endian, `B,G,R,A` in
  memory), matching `wl_shm` and GPU textures.
- `Transition::update_shared` swaps immutable input frames for live animated
  media; when the old frame changed it resets the prepared blur buffer so the
  next render uses the new source. The animation clock stays in
  `lugwall-wallpaper` and is unaffected by frame swaps.
- `Transition::prepare` allocates effect-specific buffers (blur small buffer,
  zoom axis tables) before the clock starts; `render` calls it on demand for
  standalone callers.
- Exact semantics that the GPU shader mirrors: fade weight
  `round(progress * 256)` with `>> 8` blending; circle integer threshold
  `(2x+1-w)^2 + (2y+1-h)^2 <= floor(((w-1)^2 + (h-1)^2) * t^2)`; blur block
  bounds and bilinear axis sampling.

## Tests

`scale.rs` tests compare the streaming `cover_fit_bgra` output against the
reference `image` resampler on up/downscale, crop and odd dimensions.
`transition_tests.rs` covers effect names/endpoints, every effect at 0, 0.5
and 1, slide/wipe/split/circle/zoom/blur behavior, exact circle mask parity,
blank frames and tiny sizes. GPU parity lives in
`crates/lugwall-wallpaper/tests/gpu_correctness.rs` and asserts at most one
8-bit level difference (exact endpoints and circle masks).

See [lugwall-wallpaper](lugwall-wallpaper.md) for the adapter (`CpuRenderer`) and
the engine that drives it.

---
title: Palette mapping
description: How Lugwall derives the dark and light assignments and the base16 companion.
---

The color engine produces two assignments (dark and light) from one source color,
plus a 16-slot base16 companion. This page documents how each value is derived,
so a template author knows what to expect. The same document is exported to
`~/.cache/lugwall/palette.json` and used as the template context.

## Source color

The source color comes from the wallpaper (or from `--color`):

1. The first frame is decoded (a still image, a GIF's first frame, or a video's
   first frame: daemon workspace switches sample the poster decoded natively by
   `lugwall-wallpaper`, while direct `lugwall palette generate` video sampling
   uses `ffmpeg`) and downscaled to fit inside 160×160 pixels.
2. Pixels with alpha ≥ 128 are bucketed by 5-bit RGB.
3. Each bucket is scored by `population × (0.25 + average saturation +
   mid-lightness bonus)`.
4. While any bucket has average saturation ≥ 0.2, near-gray buckets are ignored,
   so a colorful minority still wins over a flat background. A fully gray image
   keeps all buckets and selects the best-scoring bucket average; the sampled
   mean is the last-resort fallback when no bucket can be selected. An image with
   no opaque pixels is an error.

The sampled mean also decides `variant_mode = "auto"`: a mean relative luminance
above 0.55 selects the light assignment.

## Variants

`[palette] scheme` picks the accent chroma and the hue offsets:

| Scheme | Chroma | Secondary hue | Tertiary hue |
|---|---|---|---|
| `default` | 1.00 | +30° | +60° |
| `vibrant` | 1.35 | +40° | +80° |
| `expressive` | 1.20 | +60° | +120° |
| `neutral` | 0.35 | +20° | +40° |
| `monochrome` | 0.05 | 0° | 0° |

Readability floors scale with the variant's chroma, so `vibrant` stays more
saturated than `default`, `default` more than `neutral`, and `neutral` more than
`monochrome`, for every source color.

`[palette] contrast` (-1.0 … 1.0) widens (positive) or narrows (negative) the
tonal spread: it scales the background lightness and every surface lift.

## Roles

| Role | Derivation |
|---|---|
| `primary` | The accent: source hue, variant-scaled saturation, lightness clamped to 0.62–0.85 (dark) or 0.20–0.42 (light). |
| `on_primary`, `on_secondary`, `on_tertiary`, `on_error` | Best WCAG contrast text (`#ffffff` or `#1a1c1e`) over the corresponding role. |
| `primary_container`, `secondary_container`, `tertiary_container` | Base color mixed with `background` using a 72 % (dark) or 82 % (light) background weight; `on_*_container` is the best text over it. |
| `secondary`, `tertiary` | Source hue plus the variant's offsets, saturation ×0.8 and ×0.9 with a chroma-scaled floor, lightness clamped 0.35–0.70. |
| `error` | Hue 4°, saturation 72 %, then toned like a primary for the assignment. |
| `error_container` | `error` mixed with `background` using a 72 % (dark) or 85 % (light) background weight; `on_error` / `on_error_container` are the best text over each. |
| `background` / `surface` | Source hue at 10 % saturation, lightness 0.055 × spread (dark) or 0.965 ÷ spread (light), where `spread = 1 + 0.4 × contrast`. |
| `surface_dim` / `surface_bright` | The background shifted by 0.015 × spread / 0.06 × spread (dark) or 0.015 × spread / 0.005 × spread (light); the light assignment lowers instead of lifting. |
| `surface_container_*` | The background lifted in steps of 0 (lowest), 0.03 (low), 0.055, 0.085 (high) and 0.12 (highest) × spread; the light assignment lowers instead. |
| `on_background` / `on_surface` | Best text over the background. |
| `surface_variant` | The background lifted by 0.09 × spread; `on_surface_variant` is the best text over it. |
| `outline` / `outline_variant` | `on_surface` mixed with `background` using a 55 % / 75 % (dark) or 45 % / 68 % (light) background weight. |
| `inverse_surface` | Primary hue at 8 % saturation and lightness 0.90 (dark) or 12 % saturation and lightness 0.12 (light); `inverse_on_surface` is the best text over it. |
| `inverse_primary` | The opposite assignment's primary tone. |
| `shadow`, `scrim` | Opaque black. |

## Base16 companion

| Slot | Derivation |
|---|---|
| `base00` | `background` |
| `base01`, `base02` | Background→text ramp at 10 % / 22 % (dark) or 6 % / 12 % (light) |
| `base03` | `outline` |
| `base04`, `base05`, `base06` | Ramp at 55 %, 72 %, 85 % |
| `base07` | `on_background` |
| `base08` | `error` |
| `base09` | `error` mixed 45 % with `tertiary` |
| `base0A` | `tertiary` mixed 35 % with `error`, lifted 6 % |
| `base0B` | `tertiary` |
| `base0C` | `tertiary` mixed 50 % with `primary` |
| `base0D` | `primary` |
| `base0E` | `primary` mixed 45 % with `error` |
| `base0F` | `error` mixed 50 % with `secondary`, lifted 3 % (dark) or lowered 3 % (light) |

`base04` … `base07` is a monotonic background→foreground ramp (`background` mixed
toward `on_background`; the percentages are the foreground weight); `base05` is a
grey, never the foreground itself.

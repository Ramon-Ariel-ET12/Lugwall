# `lugwall-colors`

Color engine: image/video/color source → sampled source color → dark and light
Material-style schemes + base16 companion → `Palette` value → JSON export, cache
and template rendering. Daemon workspace switches sample the still file or the
natively decoded poster path supplied by `lugwall-wallpaper`; direct CLI video
sampling still uses the optional `ffmpeg` executable. It has no knowledge of desktop applications; outputs are
plain text files declared by configuration.

## Modules

| Module | Responsibility |
|---|---|
| `rgb.rs` | `Rgb`, hex/name parsing, HSL conversion, luminance/contrast, `mix` (`t` is weight of `other`), `shift_lightness`, text helpers. |
| `extract.rs` | Source bytes (file/GIF directly, video first frame via `ffmpeg` CLI for direct commands), thumbnail sampling, `pick_source`, limits. |
| `scheme.rs` | `Mode`, `Scheme`, `ROLES`, `Base16`, `BASE16_SLOTS`, `Variant`, `best_text_on`, `build_schemes`, `build_base16`, `mean_luminance`. |
| `palette.rs` | `Palette`, `Origin`, `Source`, `RequestedMode`, `GenerateRequest`, `generate`, JSON round-trip/export. |
| `cache.rs` | Content-addressed `PaletteCache` (`CacheKey`, `Cached`, `ENGINE_VERSION = 4`). |
| `error.rs` | `ColorError` variants for image read/decode, video frame, invalid color, cache, template, palette JSON. |
| `template/` | `mod.rs` context/apply/list; `render.rs` MiniJinja environment/filters/hook rendering; `catalog.rs` lookup/seeding/restore; `fs.rs` atomic/transactional writes; `hooks.rs` `sh -c` with timeout/process-group kill. |

## Extraction (`extract.rs`)

`source_bytes(path)`:

- `MediaKind::Video`: runs `ffmpeg -v error -nostdin -y -i <path> -frames:v 1 -f
  image2pipe -vcodec png -` with a 15 s timeout, process-group isolation,
  64 MiB stdout cap and 64 KiB stderr cap. Missing ffmpeg produces a clear
  "ffmpeg is not installed" error.
- `Image`/`Gif`: reads the file up to 64 MiB.

`sample_bytes(bytes, label)`:

1. Reject encoded input > 64 MiB.
2. Read header dimensions; reject 0 or > 64,000,000 pixels before decoding.
3. Decode with the `image` crate, resize to fit 160×160 (`thumbnail`), convert to
   RGBA8.
4. Skip pixels with alpha < 128; error `no opaque pixels` if none remain.
5. Compute the mean color of the sampled pixels.

`pick_source(sample)`:

- Bucket opaque pixels by 5-bit RGB (`r >> 3`, etc.), accumulating count, RGB
  sums, HSL saturation ×1000 and mid-lightness bonus ×1000 per bucket.
- If any bucket has average saturation ≥ 0.2, ignore buckets with average
  saturation < 0.2 (so a colorful minority beats a flat background).
- Score each eligible bucket:
  `population × (0.25 + avg_sat + avg_mid_bonus)` where
  `mid_bonus(l) = 1 - 0.7 × min(1, |2(l-0.5)|)`.
- Return the bucket average with the highest score; if no bucket is eligible,
  return `sample.mean` (only reachable if the sample had no pixels).
- `mean_luminance` on the sampled pixels drives `RequestedMode::Auto` (> 0.55
  chooses light).

## Schemes (`scheme.rs`)

Roles (`ROLES`, 36) include `primary`/`on_primary`/containers, secondary,
tertiary, error, surface family, background, outline, inverse and
shadow/scrim. Base16 slots are `base00`…`base0F`.

`Variant` choices and knobs `(chroma scale, secondary hue offset, tertiary hue
offset)`:

| Variant | Chroma | Secondary | Tertiary |
|---|---|---|---|
| `default` | 1.00 | +30° | +60° |
| `vibrant` | 1.35 | +40° | +80° |
| `expressive` | 1.20 | +60° | +120° |
| `neutral` | 0.35 | +20° | +40° |
| `monochrome` | 0.05 | 0° | 0° |

`Variant::from_name` also accepts aliases (`tonal-spot`, `content`, `fidelity`,
`smart`, `rainbow`, `fruitsalad`, `mono`); unknown names fall back to default.
Chroma-scaled saturation floors preserve variant ordering.

`build_schemes(source, variant, contrast)` computes dark and light `Scheme`s.
`contrast` (-1..1) sets `spread = 1 + 0.4 × contrast`, scaling background
lightness and surface lifts. Primary lightness clamps: dark 0.62–0.85, light
0.20–0.42 (floor 0.55×variant floor). Error hue 4°, saturation 72%, toned with
the primary clamps. Containers mix the base color with `background` (dark 72%,
light 82%; error container light 85%). Outline mixes `on_surface` with
`background` using background weight 55%/75% dark, 45%/68% light.
`best_text_on(bg)` chooses between white and `#1a1c1e` by WCAG contrast.

`build_base16(dark, light)` derives each mode's 16 slots from its scheme
(`background`→`on_background` ramp, `outline`, accents mixed from error,
primary, secondary, tertiary).

## Palette value (`palette.rs`)

- `Source::Image(PathBuf)` or `Source::Color(String)`; `Origin` records how the
  palette was obtained and can regenerate the same source.
- `GenerateRequest { source, mode, variant, contrast, cache_dir }`.
- `generate` computes cache key from source bytes + canonical variant + contrast
  (if cache enabled), returns cached palette on hit without decoding, otherwise
  samples/builds and stores the cache.
- `Palette { source, active_mode, dark, light, base16, from_cache, origin,
  variant }`.
- `to_json()` produces the template context/`palette.json` document.
  `from_json(value)` reads it back (requires `mode` or `is_dark_mode`, `source`,
  `colors`, `base16`; accepts `variant` or `scheme`, `image` or `wallpaper`,
  `color` for color origins). Round-trip is part of the tests.
- `export_bytes()` pretty JSON + newline; `export(path)` writes only if changed
  via `fs::write_if_changed`.

### Cache (`cache.rs`)

- `PaletteCache::new(dir)`; directory default
  `$XDG_CACHE_HOME/lugwall/palette/`.
- `CacheKey::new(source_bytes, variant, contrast)` hashes content + variant +
  contrast; `ENGINE_VERSION` is part of the entry and invalidates older entries.
- `load`, `store`, `stats`, `clear`; writes are atomic and bounded; malformed or
  old entries are ignored/removed.

## Template context (`template/mod.rs`)

`context_json(palette)` contains:

```json
{
  "mode": "dark",
  "is_dark_mode": true,
  "scheme": "default",
  "variant": "default",
  "image": "/path/wall.jpg",
  "wallpaper": "/path/wall.jpg",
  "colors": { "<role>": { ... } },
  "base16": { "base00": { ... } },
  "source": { ... },
  "color": "#4a7ebb"
}
```

- Every role and base16 slot is a `role_value`: flat representations for the
  active mode (`hex`, `hex_stripped`, `rgb`, `rgba`, `hsl`, `red`, `green`,
  `blue`) plus `dark`, `light` and `default` nested objects.
- `source` is a flat color value (`color_value`) with the same representations;
  `color` is present only when the origin is `Source::Color`.
- Newlines in origin labels are replaced with spaces before interpolation.

`install_filters` registers `lighten(color, amount=0.1)`,
`darken(color, amount=0.1)`, `mix(a, b, t=0.5)`, `text_on(bg)` and
`shell_quote(value)`. Color filters accept hex strings or basic color names
through `Rgb::parse`.

### Rendering and publication (`template/mod.rs`, `render.rs`, `fs.rs`)

- `render::environment()` creates a MiniJinja environment with
  `UndefinedBehavior::Strict` and Lugwall filters. `render_named` renders one
  compiled template; `render_string` uses the same environment for
  `lugwall palette render`.
- `render_hook` renders hook commands with the same context; `image` and
  `wallpaper` are replaced by a unique sentinel, rendered, then rewritten by a
  shell-state-aware `expand_hook_sentinel` to `"${LUGWALL_IMAGE}"` in whatever
  quoting context (unquoted/single/double/nested command substitution/heredoc)
  applies. `$LUGWALL_IMAGE`/`$LUGWALL_WALLPAPER` are set in the hook process
  environment. Invalid shell templates fail the hook.
- `apply_in_with_extra(entries, catalog, palette, cwd, extra)` is the single
  publication path:
  1. Order entries by `index`, then name.
  2. Resolve and read each template, add all to one environment (so
     `{% include %}` works), and render outputs in memory. Any error is
     collected; include-only entries (no output) are counted as rendered but
     never written.
  3. Compare bytes with existing outputs and determine changed outputs. If no
     render failures, stage extra outputs (`palette.json`) and changed outputs
     into `fs::commit_transaction`.
  4. `commit_transaction` stages all writes in destination directories, then
     publishes in order, invoking pre/post hooks around each changed file. Any
     hook or write failure rolls back files already replaced. Same-filesystem
     atomicity; cross-filesystem crash between renames may leave temp/backup
     files cleaned by `cleanup_temp_files` after 60 s.
  5. Return `Applied { components, outputs, written, changed, rendered }` with
     `render`, `hooks` and extra-output component records. Unchanged bytes are
     not rewritten and hooks do not run.
- `write_if_changed` uses atomic sibling temp (`O_EXCL|O_NOFOLLOW`, mode 0600,
  preserves destination mode) + rename, except `in_place` (truncate/rewrite) and
  symlinks (write through the link). `differs` compares bytes.
- Hooks (`hooks.rs`): `run_env` runs `sh -c` from `cwd` (the directory holding
  `config.toml`), timeout 10 s, new process group killed on timeout/stop, stdout
  discarded, stderr capped at 64 KiB. `kill_active` terminates active hook
  process groups on daemon shutdown.

## Catalog (`template/catalog.rs`)

- `Catalog::new(user_dir, system_dirs)`.
- `resolve(entry)` precedence:
  1. `entry.input_path` if it exists (`Origin::Explicit`).
  2. For a safe entry name, `<user_dir>/<name>` or first sorted
     `<user_dir>/<name>.<ext>` (`Origin::User`).
  3. Same lookup in each system dir (`Origin::System`).
  4. `TemplateError::NotFound` naming every tried path.
- Path-like names (`/`, `\`, NUL, `.`, `..`) never resolve via catalog lookup.
- `system_files` scans non-hidden files in system dirs, deduplicated by file
  name in precedence order.
- `seed(force)` creates the user dir and copies system files without overwriting
  unless `force`; reports `copied`, `skipped`, `errors`. The daemon calls this
  once when the user dir does not exist; `lugwall template init` calls it
  explicitly.
- `restore(name)` copies one system file back over the user copy; accepts file
  name (`gtk3.css`) or stem (`gtk3`).

## Example fixtures and verification

`assets/templates/` contains 17 examples. The test
`crates/lugwall-colors/tests/shipped_templates.rs` renders every file against a
real palette, checks no `{{` remains and that each output has a color, validates
`palette.json` as JSON, and exercises the catalog/seed/restore flows.

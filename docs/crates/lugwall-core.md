# `lugwall-core`

Shared foundation: configuration, XDG locations, render contract types, media
classification hints and the cooperative cancellation flag. It depends on no
other workspace crate and has no engine, Wayland or template logic.

## Modules

| Module | Contents |
|---|---|
| `config.rs` | `Config` and section structs, enums, validation, environment overrides, `effective_view` for `config get`, atomic `persist_wallpaper_animation` (TOML document edit preserving comments/unrelated keys). |
| `paths.rs` | XDG path helpers (`config_dir`, `config_path`, `cache_dir`, `palette_cache_dir`, `palette_json_path`, `state_path`, `wallpapers_dir`, `user_templates_dir`, `system_template_dirs`), `expand_home_path`, `resolve_path`. |
| `render.rs` | Shared rendering contract: `Effect`, `Easing`, `Direction`, `TransitionSpec`, `direction_for`, `ease`, `MAX_FRAME_PIXELS`, `checked_frame_bytes`. Backends implement pixels; they never redefine these types. |
| `media.rs` | Extension hints `MediaKind::{Image, Gif, Video}`, `media_kind`, `is_animated_media`; used when no native decoder probe is available and by the palette engine's direct video sampling. |
| `cancel.rs` | Process-wide stop flag (`request_stop`, `is_stopped`) polled by cooperative helpers such as hooks and template processes. |

## Configuration

`Config` contains:

- `wallpaper: WallpaperSection` — `dir: Option<PathBuf>`, `preload_threads`
  (accepted for backwards compatibility; full-frame preloading is disabled so
  static daemons retain no decoded images), `transition` (default `slide`),
  `duration_ms` (default 600, clamped to 50..=2000 on load with a warning when
  clamped, `LUGWALL_DURATION_MS` override), `easing` (default `ease-in-out`).
- `graphics: GraphicsSection` — `backend: GraphicsKind` (`auto` default, `cpu`,
  `gpu`).
- `palette: PaletteSection` — `scheme` (empty = default), `contrast` (validated
  `-1.0..=1.0`), `cache` (default true).
- `theme: ThemeSection` — `variant_mode` (`auto` default, `dark`, `light`),
  `templates_dir: Option<PathBuf>`.
- `templates: BTreeMap<String, TemplateSection>` — each entry has
  `input_path`, `output_path` (empty strings normalize to `None`), `index`,
  `in_place`, `pre_hook`, `post_hook`.
- Private provenance (`file_keys`, `env_keys`) and `base_dir` for relative path
  resolution.

`Config::load(path)` returns defaults when the file is missing, parses TOML
(unknown keys ignored), clamps `duration_ms` (reporting a warning when out of
range), normalizes paths once, applies environment overrides and validates.
`Config::load_default()` uses `paths::config_path()`.
`Config::persist_wallpaper_animation(path, transition, duration_ms, easing)`
edits the existing TOML document in place (preserving comments, formatting and
unrelated keys) and atomically renames a sibling temporary file; it creates a
missing file with only `[wallpaper]`.

### Validation

- `palette.contrast` must be in `-1.0..=1.0`.
- Template names must be non-empty. A name without `input_path` may contain only
  alphanumeric characters and `_` (it is a catalog lookup key); path-like names
  require `input_path`.
- `duration_ms` is clamped rather than rejected.

### Path resolution

- `~` and `~/...` expand against `$HOME`; `~user` is not expanded and is treated
  as relative.
- Absolute paths are kept.
- Relative paths in `config.toml` resolve against the directory containing the
  file (`base_dir`, defaulting to the standard config dir if loaded without a
  path). `Config::load` stores already-resolved absolute paths.

### Environment overrides

`apply_env()` handles:

| Variable | Key | Notes |
|---|---|---|
| `LUGWALL_TRANSITION` | `wallpaper.transition` | Bad value: warning, old value kept. |
| `LUGWALL_EASING` | `wallpaper.easing` | Bad value: warning. |
| `LUGWALL_GRAPHICS_BACKEND` | `graphics.backend` | Bad value: warning. |
| `LUGWALL_VARIANT_MODE` | `theme.variant_mode` | Bad value: warning. |
| `LUGWALL_WALLPAPER_DIR` | `wallpaper.dir` | Expanded against `$HOME`. |

Path variables used outside `apply_env`:

- `LUGWALL_CONFIG`: config file path (`paths::config_path`).
- `LUGWALL_TEMPLATES_DIR`: overrides the user template directory
  (`Config::templates_dir`, `paths::user_templates_dir`). Note:
  `effective_view` does not record this override in `env_keys`, so `config get`
  shows the effective value with `default`/`file:` origin.
- `LUGWALL_SYSTEM_TEMPLATES_DIR`: colon-separated replacement for system
  template directories (unpackaged installs/tests).
- `LUGWALL_DEBUG` (read in other crates): trace output on stderr.
- `LUGWALL_SETTLE_MS` (read by `lugwall-wallpaper::watch::settle`): re-assert
  settle window, default 500 ms.

Hooks receive `LUGWALL_IMAGE` and `LUGWALL_WALLPAPER` as process environment
variables; they are outputs, not configuration inputs.

### `effective_view`

Returns `BTreeMap<String, (value, origin)>` for `lugwall config get`; origin is
`"env"`, `"file:<path>"` or `"default"`, derived from the recorded key sets.

## Paths

All locations follow the XDG base directory specification. A relative or empty
XDG environment variable is ignored and falls back to `$HOME/.config` etc. If
`HOME` is unset or relative, `home()` falls back to the passwd/home dir and then
`/nonexistent/lugwall-home` (fail closed; never resolve against CWD).

- Config: `$XDG_CONFIG_HOME/lugwall/config.toml` (or `$LUGWALL_CONFIG`).
- Cache: `$XDG_CACHE_HOME/lugwall/`; palette cache entries under `palette/`.
- Assignments: `$XDG_CONFIG_HOME/lugwall/wallpapers/` (overridable via config).
- State: `$XDG_CACHE_HOME/lugwall/state.json`.
- User templates: `$XDG_CONFIG_HOME/lugwall/templates/` (overridable).
- System templates: every `$XDG_DATA_DIRS` entry (default
  `/usr/local/share:/usr/share`) + `/lugwall/templates`.

## Media classification

Extensions are lowercase-compared as a hint:

- `gif` → `Gif` (animated when the native decoder yields a second frame).
- `mp4`, `webm`, `mkv`, `avi`, `mov`, `m4v` → `Video` (native decode; the
  wallpaper engine probes the real decoder for animated/length/frames).
- Anything else, including missing extension → `Image`.

The wallpaper engine treats `is_animated_media` only as a fallback when the
file is missing or FFmpeg cannot open it; real files are classified by decoding
frames through `lugwall-wallpaper::media`. Direct `lugwall palette generate`
video sampling remains in `lugwall-colors`.

## Cancellation

`cancel::request_stop()` sets a global `AtomicBool`; `is_stopped()` is polled by
hook/ffmpeg wrappers. The daemon requests stop during shutdown so child helpers
exit and pipes close promptly. It is a cooperative signal, not a thread kill.

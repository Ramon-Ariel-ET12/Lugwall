# `wallflux-core`

Shared foundation: configuration, XDG locations, media classification and the
cooperative cancellation flag. It depends on no other workspace crate and has no
engine, Wayland or template logic.

## Modules

| Module | Contents |
|---|---|
| `config.rs` | `Config` and section structs, enums, validation, environment overrides, `effective_view` for `config get`. |
| `paths.rs` | XDG path helpers (`config_dir`, `config_path`, `cache_dir`, `palette_cache_dir`, `palette_json_path`, `state_path`, `wallpapers_dir`, `user_templates_dir`, `system_template_dirs`), `expand_home_path`, `resolve_path`. |
| `media.rs` | `MediaKind::{Image, Gif, Video}`, `media_kind`, `is_animated_media`. |
| `cancel.rs` | Process-wide stop flag (`request_stop`, `is_stopped`) polled by cooperative helpers such as hooks and ffmpeg. |

## Configuration

`Config` contains:

- `wallpaper: WallpaperSection` — `dir: Option<PathBuf>`, `preload_threads`
  (default 0 = one per CPU), `transition` (default `slide`), `duration_ms`
  (default 200, clamped to 50..=2000 on load), `easing` (default `ease-out`).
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
(unknown keys ignored), clamps `duration_ms`, normalizes paths once, applies
environment overrides and validates. `Config::load_default()` uses
`paths::config_path()`.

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
| `WALLFLUX_TRANSITION` | `wallpaper.transition` | Bad value: warning, old value kept. |
| `WALLFLUX_EASING` | `wallpaper.easing` | Bad value: warning. |
| `WALLFLUX_GRAPHICS_BACKEND` | `graphics.backend` | Bad value: warning. |
| `WALLFLUX_VARIANT_MODE` | `theme.variant_mode` | Bad value: warning. |
| `WALLFLUX_WALLPAPER_DIR` | `wallpaper.dir` | Expanded against `$HOME`. |

Path variables used outside `apply_env`:

- `WALLFLUX_CONFIG`: config file path (`paths::config_path`).
- `WALLFLUX_TEMPLATES_DIR`: overrides the user template directory
  (`Config::templates_dir`, `paths::user_templates_dir`). Note:
  `effective_view` does not record this override in `env_keys`, so `config get`
  shows the effective value with `default`/`file:` origin.
- `WALLFLUX_SYSTEM_TEMPLATES_DIR`: colon-separated replacement for system
  template directories (unpackaged installs/tests).
- `WALLFLUX_DEBUG` (read in other crates): trace output on stderr.
- `WALLFLUX_SETTLE_MS` (read by `wallflux-wallpaper::watch::settle`): re-assert
  settle window, default 500 ms.

Hooks receive `WALLFLUX_IMAGE` and `WALLFLUX_WALLPAPER` as process environment
variables; they are outputs, not configuration inputs.

### `effective_view`

Returns `BTreeMap<String, (value, origin)>` for `wallflux config get`; origin is
`"env"`, `"file:<path>"` or `"default"`, derived from the recorded key sets.

## Paths

All locations follow the XDG base directory specification. A relative or empty
XDG environment variable is ignored and falls back to `$HOME/.config` etc. If
`HOME` is unset or relative, `home()` falls back to the passwd/home dir and then
`/nonexistent/wallflux-home` (fail closed; never resolve against CWD).

- Config: `$XDG_CONFIG_HOME/wallflux/config.toml` (or `$WALLFLUX_CONFIG`).
- Cache: `$XDG_CACHE_HOME/wallflux/`; palette cache entries under `palette/`.
- Assignments: `$XDG_CONFIG_HOME/wallflux/wallpapers/` (overridable via config).
- State: `$XDG_CACHE_HOME/wallflux/state.json`.
- User templates: `$XDG_CONFIG_HOME/wallflux/templates/` (overridable).
- System templates: every `$XDG_DATA_DIRS` entry (default
  `/usr/local/share:/usr/share`) + `/wallflux/templates`.

## Media classification

Extensions are lowercase-compared:

- `gif` → `Gif` (animated playback via external player; first frame decoded
  internally for palettes).
- `mp4`, `webm`, `mkv`, `avi`, `mov`, `m4v` → `Video` (external player; first
  frame via `ffmpeg` for palettes).
- Anything else, including missing extension → `Image`.

`is_animated_media` is true for GIF and video; both engines share this table.

## Cancellation

`cancel::request_stop()` sets a global `AtomicBool`; `is_stopped()` is polled by
hook/ffmpeg wrappers. The daemon requests stop during shutdown so child helpers
exit and pipes close promptly. It is a cooperative signal, not a thread kill.

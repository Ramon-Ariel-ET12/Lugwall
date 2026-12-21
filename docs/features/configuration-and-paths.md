# Configuration and paths

Lugwall follows the XDG base directory convention. Configuration and assignment
files are user-owned and remain the source of truth; the daemon reconstructs
state from them at startup.

## Locations

| Purpose | Default path | Override |
|---|---|---|
| Configuration | `$XDG_CONFIG_HOME/lugwall/config.toml` (`~/.config/lugwall/config.toml`) | `$LUGWALL_CONFIG` |
| Assignments | `$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml` | `[wallpaper] dir`, `$LUGWALL_WALLPAPER_DIR` |
| Exported palette | `$XDG_CACHE_HOME/lugwall/palette.json` | `XDG_CACHE_HOME` |
| Palette cache | `$XDG_CACHE_HOME/lugwall/palette/` | `XDG_CACHE_HOME` |
| Posters/thumbnails | `$XDG_CACHE_HOME/lugwall/posters/` | `XDG_CACHE_HOME` |
| Durable state | `$XDG_CACHE_HOME/lugwall/state.json` | `XDG_CACHE_HOME` |
| User templates | `$XDG_CONFIG_HOME/lugwall/templates/` | `[theme] templates_dir`, `$LUGWALL_TEMPLATES_DIR` |
| System templates | `$XDG_DATA_DIRS/lugwall/templates/` | `$LUGWALL_SYSTEM_TEMPLATES_DIR` |
| Runtime socket | `$XDG_RUNTIME_DIR/lugwall/lugwall.sock` | `$XDG_RUNTIME_DIR` |
| Rendered files | Paths of `[templates.<name>]` entries | configuration |

A leading `~` in a configured path expands against `$HOME`; absolute paths are
kept; relative paths resolve against the directory containing `config.toml`.
Nothing is written outside the user's XDG directories except explicit template
`output_path` values and configured template directories.

## Configuration ownership

- The configuration file owns wallpaper animation settings, graphics backend,
  palette settings, theme variant mode, template directories and template
  entries.
- Animation settings are owned by configuration and CLI controls, not by
  animation scheduling code: effect, duration and easing have documented
  defaults and validation; runtime changes are applied to future transitions
  and atomically persisted.
- Defaults live in configuration examples and the public reference, not in
  hidden per-desktop tables. Lugwall does not know Quickshell, GTK, KDE, kitty
  or zellij; integrations are `[templates.<name>]` declarations.
- Unknown configuration keys are ignored so older files keep loading. Validated
  values (for example contrast range and duration clamps) are reported by
  `lugwall config get <key>` with their origin (`file`, `env`, `default`).

Full key/default/environment reference:
[release configuration reference](../web/src/content/docs/reference/configuration.md)
(and [Spanish](../web/src/content/docs/es/reference/configuration.md)).
Example file: [`packaging/config.toml.example`](../packaging/config.toml.example).

## Reload and restart boundaries

- `lugwall reload`, SIGHUP and `daemon.reload` reload runtime configuration such
  as palette/theme settings, templates and animation settings.
- The graphics backend is selected at daemon startup. Changing
  `[graphics] backend` requires a restart; reload keeps the live renderer.
- The assignments directory (`[wallpaper] dir`) is fixed when the engine opens;
  changing it requires a daemon restart and reload rejects the change instead of
  silently diverging.
- A failed reload restores the previous live configuration and does not leave
  a partially published theme.
- Explicit `lugwall theme set dark|light` overrides `[theme] variant_mode`
  until `theme set auto`, persists in `state.json`, and survives daemon
  restarts.

## Persistent state versus derived data

- Configuration and assignment files are authoritative and never overwritten
  by upgrades or setup scripts.
- `state.json` records derived applied state only: variant override, event
  sequence and last pipeline outcome. It does not duplicate assignments. Corrupt
  state is quarantined and reset rather than blocking startup.
- `palette.json`, the palette cache and posters are derived cache/export data;
  deleting them is safe and they are rebuilt on demand.
- Template copies are user-owned; seeding happens only when the user template
  directory is absent. `template init` never overwrites existing copies.

## Constraints

- Configuration writes performed by CLI/IPC animation or theme changes preserve
  comments, formatting and unrelated keys.
- Invalid configuration values fail at startup or are clamped where documented;
  invalid runtime parameters return JSON-RPC `-32602` and change nothing.
- Paths are validated before assignments are written; symlink or malformed
  state handling never truncates valid user data.

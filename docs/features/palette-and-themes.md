# Palette and themes

The color feature turns the visible wallpaper into a palette and renders that
palette into user-declared text files. Lugwall has no built-in desktop theme
targets: every output exists because the user declares a `[templates.<name>]`
entry.

## Palette extraction and JSON

Palette extraction samples a downscaled image (for animated wallpapers, the
poster or a small palette thumbnail) and derives both light and dark assignments,
a 16-slot base16 companion, and semantic color roles. Extraction and template
work stay on the CPU for both rendering backends so palettes are identical.

The exported palette document is written to
`$XDG_CACHE_HOME/lugwall/palette.json` (default `~/.cache/lugwall/palette.json`)
and is the same document templates render against. It contains `mode`,
`is_dark_mode`, `scheme`, `image`, every `colors.<role>` representation (both
assignments) and `base16`.

Generated palettes are cached under `$XDG_CACHE_HOME/lugwall/palette/` by a key
derived from the source content, palette engine version, variant mode and
contrast. Writes are atomic, corrupt entries are cache misses, failed extraction
is never cached and old entries are pruned within a fixed bound. `[palette]
cache = false` disables cache reuse.

Local commands work without a running daemon:

```bash
lugwall palette generate ~/walls/hero.jpg
lugwall palette show
lugwall palette render 'bg={{ colors.background.hex }}'
lugwall template list
lugwall template render
```

## Templates

A template is any UTF-8 text file using `{{ … }}` keywords; its extension does
not select behavior. Lookup for an entry without `input_path` checks the user
template directory first and then the installed system templates. User copies
are never overwritten; `lugwall template init` seeds missing defaults and
`lugwall template restore <file>` restores one default.

`[theme]` controls the palette variant (`auto` follows image brightness;
`dark`/`light` force one side). An explicit `lugwall theme set dark|light`
overrides the configuration mode until `lugwall theme set auto`, survives
restart and is reported in `state.json`.

Each `[templates.<name>]` entry declares its source, optional destination,
render order, `in_place` behavior and optional `pre_hook`/`post_hook` commands.
Output files are rewritten only when rendered bytes change. Hooks receive the
palette source via environment variables, run from the configuration directory,
are bounded to 10 seconds with process-group cleanup, and fire only on changed
output.

## Focused-monitor policy

Global `palette.json` and all rendered templates follow the **focused monitor's
active wallpaper**:

- A workspace commit on the focused monitor updates the global palette and
  templates.
- A commit on an unfocused monitor does not replace the global palette while
  focus stays elsewhere.
- When focus moves to another monitor, the daemon applies that monitor's
  current committed wallpaper palette.

Theme notifications are coalesced to the latest target. A palette generation
that became obsolete before publication is skipped, so an older workspace
cannot overwrite the palette of a newer focused workspace.

## Transactional publication

Palette JSON export and template rendering are one transaction:

1. Generate or load the palette and render every configured template.
2. Run pre-hooks where the output bytes changed.
3. Stage every changed destination file and `palette.json`.
4. Publish as a batch; if rendering, a hook or publication fails, restore
   files already replaced and report the failing stage (`color` or `theme`).

A wallpaper failure aborts before palette work. A palette failure keeps the
painted wallpaper and reports `pipeline.failed` with stage `color`. A template
or hook failure aborts the theme publish and rolls back changed outputs; hooks
already executed cannot have external side effects undone.

Local `lugwall palette generate` uses the same transactional publication as the
daemon. Concurrent CLI and daemon writes are not mutually locked; avoid running
a local palette generation while a daemon paint/theme chain is in flight.

## Cache controls

`cache.info` and `cache.clear` report and clear the palette/poster caches
through the daemon. Clearing `all` does not remove `palette.json` or
`state.json`; use `lugwall palette generate` to rebuild the exported JSON and
templates.

## Interactions

- **Wallpapers and transitions:** the newest committed destination determines
  the palette; late older completions and discarded transitions do not publish
  stale changes.
- **Playback:** animated wallpapers sample their cached poster/thumbnail, so
  palette changes never decode the full video stream.
- **Clients:** subscribe to `palette.changed` and `theme.changed`; both carry
  monotonic operation sequence numbers. Treat them as invalidation/update
  signals and re-read files or `theme.get` after reconnect.

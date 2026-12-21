# Wallpapers

Wallpapers are the visual source of Lugwall. Each monitor keeps a persistent
workspace-to-media assignment; the daemon follows the compositor and paints the
assigned media for the active workspace.

## Assignments

Assignments are stored per monitor in
`$XDG_CONFIG_HOME/lugwall/wallpapers/<monitor>.toml` (default
`~/.config/lugwall/wallpapers/`), or under `[wallpaper] dir` if configured:

```toml
[workspaces]
"1" = "/home/u/walls/hero.jpg"
"3" = "/home/u/walls/forest.png"
"6" = "/home/u/walls/clip.mp4"
```

- Assignment files are the source of truth. Restarting the daemon reconstructs
  state from configuration and assignments; there is no separate assignment
  database.
- Writes are atomic. `wallpaper.set_batch` validates every workspace path up
  front and persists the whole set for a monitor in one transaction; failures
  leave the previous map intact.
- `only_if_missing` makes a write a no-op when the workspace already has an
  assignment. Seeding clients must use it and must not overwrite assignments
  from an empty or stale read.
- Workspaces without an assignment keep what is already on screen.

CLI:

```bash
lugwall set ~/walls/hero.jpg                 # default workspace 1, configured monitor
lugwall set ~/walls/hero.jpg -m DP-1 -w 3    # explicit monitor and workspace
lugwall wallpaper get -m DP-1 -w 3
lugwall wallpaper list
```

IPC methods `wallpaper.set`, `wallpaper.set_batch`, `wallpaper.get`,
`wallpaper.list` and `wallpaper.preview`/`wallpaper.preview_clear` provide the
same operations for clients.

## Static and animated media

Supported still formats include common image files decoded by the image
pipeline, with a media-probe fallback for still formats the primary decoder
does not recognize. GIF and video wallpapers are decoded natively by Lugwall
without an external player process; see [Playback](playback.md).

All media is cover-fitted to each monitor, preserving aspect ratio and cropping
overflow. The renderer scales static frames during paint and feeds live frames
to active transitions and the finished layer.

## What a change does

A wallpaper change is a transaction with one visual paint followed by color and
template work:

1. Validate the path and resolve the assignment.
2. Prepare and paint the transition (or cut/startup paint), applying the
   configured animation from [Transitions](transitions.md).
3. Extract or reuse the palette for the painted source.
4. Export `palette.json` and render configured templates with the theme
   transaction described in [Palette and themes](palette-and-themes.md).
5. Publish events and persist the applied pipeline state.

`wallpaper_only` stops after painting and assignment persistence; no palette or
template work runs. `lugwall palette generate` is the local, paint-free way to
refresh the palette and templates after a workspace change.

## Workspace following and returns

The daemon listens to compositor workspace and monitor events. A switch resolves
the captured workspace identity to its assignment without substituting a later
global query. Each accepted workspace switch is its own paint; rapid switches
start concurrent transitions under the global concurrency guard and converge on
the final workspace and palette.

At startup, the daemon paints the active workspace mapping before reporting
readiness so a restart never leaves the background blank. A workspace event for
a destination already being painted or shown is suppressed as a duplicate;
failed or discarded destinations are retryable when visited again.

## Previews

```bash
lugwall wallpaper preview ~/walls/other.jpg -m DP-1   # paint without persisting
lugwall wallpaper preview-clear -m DP-1               # restore the assignment
```

A preview is temporary and never changes the assignment file. It uses the
configured transition, participates in the same resource guard and palette
policy as other paints, and clearing it repaints the saved assignment. If a
preview is evicted by the concurrency guard, the previously committed wallpaper
is restored rather than making the preview permanent.

## Interactions

- **Transitions:** every non-duplicate accepted change animates once; see
  [Transitions](transitions.md) for concurrent behavior, eviction and
  composition.
- **Playback:** animated destinations and sources keep decoders alive only
  while referenced; changing from animated to static releases them promptly.
- **Palette and themes:** the committed destination drives palette selection;
  global `palette.json` and templates follow the focused monitor.
- **Configuration:** changing `[wallpaper] dir` requires a daemon restart;
  other wallpaper settings apply on reload or via runtime controls.

## Failure behavior

- Invalid monitors, duplicate/malformed workspaces in a batch, missing files
  and undecodable media fail explicitly without replacing a valid assignment.
- A failed paint aborts its color/template chain; the assignment file is not
  left claiming a wallpaper that was never accepted.
- Animated media without an available native playback backend is rejected with
  a clear error instead of falling back to an external player.
- Palette or template failures keep the painted wallpaper and report the
  failing stage; template publication rolls back files it already replaced.

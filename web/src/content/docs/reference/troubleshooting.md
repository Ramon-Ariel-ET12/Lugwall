---
title: Troubleshooting
description: Diagnose daemon startup, compositor, graphics, palette and template failures.
---

Start with the state the daemon reports instead of guessing:

```bash
lugwall status
lugwall status --json
lugwall config get
lugwall template list --defaults
```

Set `LUGWALL_DEBUG=1` to trace engine decisions, paints, animations and
`hyprctl monitors -j` discovery on stderr. For the systemd unit, read
`journalctl --user -u lugwall.service -f`; for a foreground run, use
`lugwall daemon run --foreground`.

## Daemon and IPC

**`daemon unreachable at … (start it with lugwall daemon run)` (exit code 3)**

No live daemon answers on the socket. Start it with `lugwall daemon run` or the
user unit. The default socket is
`$XDG_RUNTIME_DIR/lugwall/lugwall.sock` (fallback
`$HOME/.cache/lugwall/lugwall.sock`, then
`/run/user/<uid>/lugwall/lugwall.sock`). If the daemon uses a custom
`--socket`, pass the same path to `lugwall` or the client.

A stale socket file is replaced only when it is owned by the current user and no
live daemon answers `ping`; a non-socket path or a symlink is refused. Check
socket ownership and permissions (`0600`) if startup reports a protocol or
permission error.

**`another daemon owns …` or `another daemon is starting or running for …`**

Only one daemon may own a socket. Stop the existing instance with
`lugwall daemon stop` or `lugwall daemon restart`. Do not enable the systemd
unit and also start the daemon from the compositor autostart: choose one. A
second instance fails before touching the running daemon's state.

**`no readiness signal within 15s; stopping the daemon`**

The background launcher killed the daemon because it never reported readiness.
Startup includes config loading, state loading, template seeding, socket setup
and the first palette/paint pass (the startup paint waits up to 10 s before
reporting ready with a warning). A slow startup hook or a large first decode can
exceed the launcher's 15 s deadline. Check the daemon log, reduce or fix the hook,
or run `lugwall daemon run --foreground` to see the startup error. Invalid
configuration, an unreadable state file and a socket owned by another daemon all
surface as a non-zero exit with the actual message.

**`invalid value for …` / `cannot parse config file …`**

The loader ignores unknown keys, but validates `palette.contrast` (-1.0..1.0),
transition/easing/backend/variant spellings, and template names without
`input_path` (letters, digits and `_` only). `wallpaper.duration_ms` is clamped
to 50..2000 rather than rejected. Run `lugwall config get` to see effective values
and their origin (`file:…`, `env`, `default`), and `lugwall config path` to
confirm which file is in use. `--config PATH` and `LUGWALL_CONFIG` both move the
path; relative paths inside the file resolve against the directory holding the
file.

**`lugwall reload` fails**

Reload keeps the previous live configuration and does not advance the palette
when a template render fails; the error names the failing components. Changing
`[wallpaper] dir` is refused with `changing [wallpaper] dir requires a daemon
restart`; restart the daemon instead. `reload` also keeps the running graphics
renderer.

## Compositor, workspace switching and degraded mode

**`lugwall status` reports `degraded: true` or `wallpaper: degraded (no compositor)`**

The daemon is running but cannot paint pixels. Causes include a build without the
`live` feature (`graphics.fallback_reason` says `built without the live feature`)
or no reachable layer-shell compositor (`no compositor: …`). The packaged build
enables `live`; check that `WAYLAND_DISPLAY` reaches the daemon (for the systemd
unit, import the environment or start it from the compositor's autostart).
Assignments, palette generation, `palette.json` and templates still work in
degraded mode; only presentation is missing.

**Workspace switches are not followed**

Automatic following is Hyprland-specific. The watcher needs
`HYPRLAND_INSTANCE_SIGNATURE` and `XDG_RUNTIME_DIR`, and reads
`$XDG_RUNTIME_DIR/hypr/$HYPRLAND_INSTANCE_SIGNATURE/.socket2.sock` (falling back
to `socket2.sock`). Monitor discovery runs `hyprctl monitors -j`, so `hyprctl`
must be on the daemon's `PATH`. On another compositor, assign wallpapers
explicitly per output/workspace; entries stay applied but do not switch
automatically. With `LUGWALL_DEBUG=1`, the log shows `discover (hyprctl monitors
-j)` and switch traces.

**A second slide plays after a switch**

A client is likely calling `lugwall set` (or `wallpaper.set`) again to refresh
colors. Every `set` is a new paint, including the transition. Refresh colors with
`lugwall palette generate` instead: it regenerates `palette.json` and templates
without touching the wallpaper engine. The daemon's own post-switch re-asserts
are forced cut repaints that correct its own frame without replaying the
transition.

## Hardware acceleration

**`status` shows `selected: "cpu"` although GPU acceleration is expected**

Read `graphics.fallback_reason` in `lugwall status --json`. Common values are:

| Reason | Meaning and fix |
|---|---|
| `compositor lacks zwp_linux_dmabuf_v1` | `auto` needs DMA-BUF presentation; the compositor does not advertise it. Use `cpu`, or `gpu` to render on GPU and present through `wl_shm` readback. |
| `GPU unavailable: …` | No usable hardware Vulkan device (missing loader/driver, or a software rasterizer such as `llvmpipe`/`lavapipe`, which is rejected). Install a hardware Vulkan driver. |
| `no common DMA-BUF format modifier between GPU and compositor` | The GPU and compositor share no usable DRM format/modifier. Use `auto`/`cpu`, or `gpu` for `wl_shm (gpu readback)` presentation. |
| `DMA-BUF setup failed: …` | Attaching or negotiating the GPU DMABUF path failed; the engine fell back to CPU. |
| `built without the gpu feature` / `built without the live feature` | The binary was built without that feature; use the packaged build or compile with `--features live` (CPU presentation) or `--features live,gpu`. |
| `no compositor: …` | No live Wayland connection; the backend is headless. |

**`graphics.backend = "gpu"` fails at startup**

`gpu` requires a hardware Vulkan device; it reports a clear initialization error
instead of falling back. Install `vulkan-icd-loader` and a driver (for example
`vulkan-radeon`, `vulkan-intel`, `vulkan-nouveau` or `nvidia-utils`), or use
`auto`/`cpu`. If startup succeeds, check `graphics.presentation`: `wl_shm (gpu
readback)` means the compositor had no common DMA-BUF modifier, so frames are
read back to CPU for presentation.

**Changing `graphics.backend` has no effect**

The renderer is selected at daemon startup. `lugwall reload` reports the new
`requested` value but keeps the running `selected` renderer; restart the daemon.
A runtime GPU failure switches to CPU and records the error in `fallback_reason`;
a DMA-BUF failure on an output falls back to `wl_shm` readback for that output.
Force CPU with `LUGWALL_GRAPHICS_BACKEND=cpu` or `graphics.backend = "cpu"`.

## Palettes and media

**`ffmpeg is not installed (it is needed for a video's first frame)`**

Daemon palette chains sample the natively decoded poster, but direct
`lugwall palette generate <video>` uses the `ffmpeg` executable (15 s timeout).
Install `ffmpeg`, or use a still image, GIF or a daemon workspace switch.

**`animated_supported` is false / native decoder errors**

`lugwall status --json` reports `"player": "native"` and
`runtime.outputs.<monitor>.playback_paths`,
`playback_frames_decoded/presented/dropped` and `playback_errors`. Animated
assignments require the FFmpeg shared libraries at runtime (`ffmpeg` package) and
at build time (`pkg-config` plus FFmpeg development headers). A missing library
causes validation/preparation to fail explicitly; a decoder error during playback
keeps the last valid frame on screen. No `mpvpaper` process is involved.

**Palette extraction errors**

Errors such as `cannot read image …`, `cannot decode …`, `invalid color '…'` or
`no opaque pixels` identify the failing stage. Extraction limits are 64 MiB
encoded input, 64,000,000 decoded pixels, and video first frames of 64 MiB; pixels
with alpha below 128 are ignored. Check the path, format and hex/color name (the
`--color` argument also accepts the documented basic names).

**Palette cache does not reflect an edit**

The cache is content-addressed by image bytes, scheme and contrast. Use
`lugwall cache info` to inspect it, `lugwall cache clear palette|posters|all`
to clear it, `--no-cache` for one `palette generate` call, or
`[palette] cache = false`.

## Templates and themes

**`template '<name>' not found (looked in …)`**

The entry's source file could not be resolved. Run `lugwall template list` to
see every entry, its resolved input/origin, and the error; `--defaults` lists the
available system examples. Ensure `lugwall template init` has seeded the user
directory, or check `[theme] templates_dir`, `LUGWALL_TEMPLATES_DIR` and
`LUGWALL_SYSTEM_TEMPLATES_DIR` / `$XDG_DATA_DIRS`. A missing explicit
`input_path` falls back to catalog lookup by entry name; a path-like entry name
requires `input_path`.

**`template '<name>': undefined value`**

MiniJinja runs in strict undefined mode: a typo such as `{{ colors.primry.hex }}`
or an unsupported field is an error instead of an empty string. Check the context
and role names in [Templates](../../guides/templates/#context) and
[Palette mapping](../../guides/palette/#roles). To emit a literal `{{`, use
`{{ "{{" }}`.

**A theme change failed and files stayed on the previous version**

Theme publication is transactional. All entries are resolved, compiled and
rendered first; changed outputs (including `palette.json`) are then staged and
published together. A missing template, render error, hook failure or publication
error aborts the batch and rolls back already-replaced files. The failure
components name the cause (`render`, `hooks`, or the failing entry); fix it and
rerun `lugwall template render` or `lugwall palette generate`.

**A hook fails or times out**

Hooks run via `sh -c` from the directory holding `config.toml`, with a 10 second
timeout and process-group kill. Stdout is discarded and stderr is captured up to
64 KiB; failures report the `hooks` component and fail the theme pass. Hooks fire
only when rendered bytes change. Use `$LUGWALL_IMAGE` / `$LUGWALL_WALLPAPER` (or
`{{ image }}` / `{{ wallpaper }}`, which are shell-safe environment expansions in
hooks) and the `shell_quote` filter for other untrusted values. Fix the command or
remove the hook.

## Getting more detail

- `lugwall config get [key]` — effective values and origin (`file:…`, `env`,
  `default`; `LUGWALL_TEMPLATES_DIR` is not tagged as `env`); unknown keys exit
  with status 2.
- `lugwall status --json` — engine states, `last_pipeline` stage details,
  `graphics` object (requested/selected renderer, presentation, capabilities,
  `fallback_reason`), version and uptime.
- `lugwall events` — subscribe to daemon notifications; `pipeline.failed`
  carries `stage` and `detail`.
- `lugwall daemon run --foreground` — attached run with logs on the terminal.

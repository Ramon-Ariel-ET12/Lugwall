---
title: IPC
description: JSON-RPC 2.0 methods and events served over a Unix socket by the daemon.
---

Only the commands that need the running daemon are served over IPC. Palette
generation, JSON export, template rendering and configuration reads are local
CLI work and have no RPC method.

Socket path: `$XDG_RUNTIME_DIR/lugwall/lugwall.sock`, mode `0600`. Without an
absolute `XDG_RUNTIME_DIR` it falls back to `$HOME/.cache/lugwall/lugwall.sock`,
then to `/run/user/<uid>/lugwall/lugwall.sock` (never a world-writable `/tmp`
path). A stale socket file is replaced only when it is owned by the current
user and no live daemon answers `ping`; non-socket paths and symlinks are
refused. Connections from another UID are rejected with `SO_PEERCRED`.

:::note
Access is controlled by the socket's `0600` mode and a same-UID peer check.
Transport is UTF-8, **one JSON object per line**, in both directions, with a
1 MiB request-line limit and a 16 MiB reply limit. The daemon caps concurrent
connections (`64`), event subscribers (`32`), and subscriber queues (`256`
events); writes time out, so a client that stops reading cannot pin a thread
indefinitely, and disconnected subscribers are reaped without waiting for an
announcement.
:::

- Request: `{"jsonrpc":"2.0","id":1,"method":"status","params":{}}`
  (`params` may be omitted; `id` is echoed).
- Response: `{"jsonrpc":"2.0","id":1,"result":{…}}` or
  `{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"…",
  "data":{"stage":"palette"}}}`.
- Notification (server→client): `{"jsonrpc":"2.0","method":"palette.changed",
  "params":{…}}`. Chain events carry a monotonic `seq`;
  `engine.status_changed` does not.

Error codes: `-32700` parse, `-32601` unknown method, `-32602` bad params,
`-32000` engine failure (`data.stage` is `wallpaper` or `theme`; a failed color
stage is reported through the `pipeline.failed` event with `stage:"color"`).

## Methods

| Method | Params | Result |
|---|---|---|
| `wallpaper.set` | `{path, monitor?, workspace?="1", wallpaper_only?, only_if_missing?}` | `{applied:[{monitor,workspace}], skipped?:[{monitor,workspace,reason}], palette: bool, theme: bool, wallpaper_only: bool, degraded: bool, seq}` |
| `wallpaper.set_batch` | `{monitor, assignments:[{workspace,path}], wallpaper_only?, only_if_missing?}` | `{monitor, applied:[{monitor,workspace,path}], skipped:[{monitor,workspace,reason}], rendered:[{monitor,workspace}], palette: bool, theme: bool, wallpaper_only: bool, degraded: bool, seq}` |
| `wallpaper.get` | `{monitor?, workspace?}` | `{entries:[{monitor,workspace,path}]}` |
| `wallpaper.list` | — | `{monitors:[{name,workspaces:{ws:path}}], known_monitors:[…]}` |
| `wallpaper.transition` | `{name?, easing?, duration_ms?}` | `{transition, easing, duration_ms, supported_transitions, supported_easings, defaults}`; unknown names/curves, wrong types or duration outside `50..=2000` are `-32602`. Changes are applied atomically and persisted to `config.toml` (comments/unrelated keys preserved). |
| `wallpaper.preview` | `{monitor?, path}` | `{ok}` (not persisted) |
| `wallpaper.preview_clear` | `{monitor?}` | `{ok}` (restores the assignment) |
| `theme.get` | — | `{variant, override, variant_mode}` |
| `theme.set` | `{variant: "dark"\|"light"\|"auto"}` | `{variant, applied, resolved, override}` |
| `status` | — | `{version, state, uptime_s, degraded, animated_supported, player, animation{…}, engines{…}, graphics{…}, runtime{…}, last_pipeline{…}}` |
| `cache.info` | — | `{palette{entries,bytes}, posters{…}, palette_json{path,bytes}, state_bytes}` |
| `cache.clear` | `{scope: "palette"\|"posters"\|"all"}` | `{removed}` |
| `daemon.reload` | — | `{ok}` |
| `daemon.quit` | — | `{ok}` (reply first, then shutdown) |
| `events.subscribe` | `{events?:[…]}` (empty = all) | `{subscribed:true}`, then notifications |
| `ping` | — | `{pong:true}` |

`status.graphics` reports the selected rendering backend without changing any
existing field:

```json
{
  "requested": "auto",
  "selected": "gpu",
  "api": "vulkan",
  "device": "AMD Radeon Graphics (RADV RENOIR)",
  "device_type": "integrated_gpu",
  "vendor_id": 4098,
  "device_id": 5688,
  "driver_version": "26.3.2",
  "presentation": "dmabuf (explicit sync)",
  "dmabuf": true,
  "explicit_sync": true,
  "capabilities": {
    "scaling": true, "transitions": true, "blur": true,
    "dmabuf_export": true, "explicit_sync": true
  },
  "fallback_reason": null
}
```

`selected` is `cpu` or `gpu`; `presentation` identifies the frame path
(`dmabuf (explicit sync)`, `dmabuf (implicit sync)`, `wl_shm`,
`wl_shm (gpu readback)`, `headless` or `headless (gpu readback)`).
`fallback_reason` explains an explicit `gpu` initialization fallback, a runtime GPU error that switched back to CPU, or another backend fallback condition.
The fields for a CPU selection are present with `api`/`device` as `null` and
the capabilities `false`. `daemon.reload` does not switch the renderer; restart
the daemon to apply a changed `graphics.backend`.

`status.animation` (and the `wallpaper.transition` reply) expose the effective
`transition`, `easing` and `duration_ms` plus the supported lists and defaults;
Quickshell and other clients read these values instead of keeping a second
copy. `status.runtime` is additive diagnostics for the concurrent transition
engine:

```json
{
  "counters": {
    "started_transitions": 12,
    "completed_transitions": 12,
    "discarded_transitions": 0,
    "failed_transitions": 0,
    "released_transitions": 12,
    "prepared_requests": 12,
    "failed_requests": 0,
    "stale_events": 0,
    "unmapped_events": 0,
    "overload_events": 0,
    "max_concurrent_transitions": 10,
    "max_pending_requests": 4,
    "composited_frames": 84,
    "occluded_frames": 42,
    "presented_frames": 84,
    "backpressure_retries": 0,
    "gpu_fallbacks": 0
  },
  "prep_in_flight": 0,
  "outputs": {
    "HDMI-A-1": {
      "output_id": "HDMI-A-1",
      "active_transitions": [
        {
          "sequence_id": 14,
          "output_id": "HDMI-A-1",
          "source_workspace": "4",
          "destination_workspace": "3",
          "source_workspace_id": 4,
          "destination_workspace_id": 3,
          "source_wallpaper": "/home/u/walls/ws4.jpg",
          "destination_wallpaper": "/home/u/walls/ws3.jpg",
          "received_at_ms": 120340,
          "prep_started_at_ms": 120341,
          "prep_finished_at_ms": 120344,
          "prep_duration_ms": 2.8,
          "admitted_at_ms": 120345,
          "started_at_ms": 120345,
          "admission_to_first_submit_ms": 0.0,
          "first_submit_to_present_ms": 0.0,
          "event_to_first_visible_ms": 5.0,
          "visible_duration_ms": 90.0,
          "duration_ms": 200,
          "current_progress": 0.45,
          "lifecycle_state": "running",
          "effect": "slide",
          "easing": "linear",
          "direction": "backward",
          "rendered_frames": 6,
          "composited_frames": 6,
          "occluded_frames": 0,
          "presented_frames": 6,
          "terminal_frame_rendered": false,
          "last_frame_at_ms": 120434,
          "next_due_ms": 120451,
          "last_frame_interval_ms": 16.7,
          "max_frame_interval_ms": 17.1,
          "request_kind": "workspace"
        }
      ],
      "pending_transitions": 0,
      "last_received_sequence": 15,
      "last_activated_sequence": 14,
      "last_completed_sequence": 13,
      "requested_workspace": "3",
      "presented_workspace": "4",
      "presented_wallpaper": "/home/u/walls/ws4.jpg",
      "presented_sequence": 13,
      "incomplete": false,
      "frame_callback_ready": true,
      "presentation_backpressure": false,
      "playing_path": null,
      "playback_paths": [],
      "playback_sessions": [
        {
          "path": "/home/u/walls/clip.mp4",
          "started": true,
          "decoder_running": true,
          "frames_decoded": 30,
          "frames_presented": 13,
          "frames_dropped": 0,
          "pending_frames": 0,
          "pending_bytes": 0,
          "last_frame_pts_us": 1208334,
          "origin_ms": 14690,
          "next_due_ms": 0,
          "error": null
        }
      ],
      "active_decoder_sessions": 1,
      "live_frame_paths": [],
      "live_frame_bytes": 0,
      "live_shm_pool_bytes": 24883200,
      "retired_shm_pool_bytes": 0,
      "graveyard_shm_pool_bytes": 0,
      "live_gpu_pool_bytes": 0,
      "retired_gpu_pool_bytes": 0,
      "graveyard_gpu_pool_bytes": 0,
      "frame_callbacks_outstanding": 0,
      "callback_timed_out": false,
      "playback_frames_decoded": 30,
      "playback_frames_presented": 13,
      "playback_frames_dropped": 0,
      "playback_pending_frames": 0,
      "playback_pending_bytes": 0,
      "playback_errors": [],
      "active_peak": 5,
      "active_render_targets": 2,
      "active_frame_bytes": 0,
      "pending_prepared_bytes": 0,
      "pending_prep_reserved_bytes": 0
    }
  }
}
```

Outputs expose sequence counters, active/pending counts, presented
workspace/wallpaper/sequence, frame-callback readiness, presentation
backpressure, playing path, active native `playback_paths`, per-path
`playback_sessions` (decoder running state, pending frames/bytes, last PTS,
origin/next-due deadline and the preserved error string),
`active_decoder_sessions`, `live_frame_paths`/`live_frame_bytes` (engine-owned
animated frames), Wayland pool bytes (`live_shm_pool_bytes`,
`retired_shm_pool_bytes`, `graveyard_shm_pool_bytes`, `live_gpu_pool_bytes`,
`retired_gpu_pool_bytes`, `graveyard_gpu_pool_bytes`) plus
`frame_callbacks_outstanding`/`callback_timed_out`,
`playback_frames_decoded/presented/dropped`,
`playback_errors`, pending playback counts/bytes, peak concurrency, active
render target count, active/pending frame byte budgets. `status.player` is
`"native"` when the built-in FFmpeg decoder is available; no external player is
spawned. Every active transition exposes its immutable identity (sequence,
output, source/destination workspace and paths), admitted/start time (the
visible clock is unset until the first progress-0 frame is accepted by the
backend), duration, progress, lifecycle state (`created`, `running`, `completed`,
`discarded`, `released`, or exceptional `failed`), effect/easing/direction,
rendered/composited/occluded/presented frame counts, terminal-frame state, next
 due time, frame-interval diagnostics and timing fields (`prep_duration_ms`,
`event_to_first_visible_ms`, `admission_to_first_submit_ms`,
`first_submit_to_present_ms`, `visible_duration_ms`). Occluded transitions render
their own frames without presenting them. Counters let clients distinguish
preparation failures, overloaded preparation and GPU fallbacks from active
animation progress. `started_transitions` equals the sum of
`completed_transitions`, `discarded_transitions` and `failed_transitions` once
all work settles; `released_transitions` equals that terminal total. Workspace
changes never cancel previously started transitions; up to 10 active
transitions run globally by default, and exceeding the limit discards the oldest
active transition immediately so the new one can start. Discarded transitions
release their resources without counting as completed or failed.

Workspace events are assigned monotonic sequence ids atomically at submission and
admitted in that order per output even when preparation finishes out of order.
A `4 → 3 → 4` burst runs concurrent transitions under the concurrency guard and
settles on workspace 4's wallpaper; `wallpaper.changed`/`palette.changed` are
published for the newest committed destination of the focused monitor, never for
an older late completion or an unfocused monitor overwrite.

`wallpaper.set` with `wallpaper_only` paints and assigns without generating a
palette or rendering templates, and publishes no `palette.changed` /
`theme.changed`. With `only_if_missing` it is a no-op for a workspace that
already has an assignment (and says so in `skipped`).

`wallpaper.set_batch` assigns a complete slot set for one monitor (`monitor` is
required and must be a valid output name; `assignments` is a non-empty array of
up to 64 unique workspaces with existing files). The whole batch is validated
before anything is changed; a missing/invalid path, an invalid monitor name, a
workspace that is empty/whitespace-only, longer than 64 characters or contains
control characters, or a duplicate workspace rejects the request with `-32602`
and leaves assignments untouched. When not degraded, a well-formed monitor name
that the compositor does not report fails with `-32000` (`data.stage` is
`wallpaper`) after validation. In degraded mode there is no active workspace to
paint; entries still persist. Valid entries are persisted for the monitor with
one atomic assignment-file write. Only the workspace the
compositor reports as active on that monitor is painted (at most once, with the
configured transition) and listed in `rendered`; inactive slots are stored
without rendering. A batch with `wallpaper_only:false` runs the palette/theme
chain at most once, for that active workspace. `only_if_missing` skips slots
that already have an assignment and reports them in `skipped`. Other monitors
are never modified. All applied/skipped entries share one event sequence and
one `wallpaper.changed` per slot; `palette.changed`/`theme.changed` follow only
when the active slot ran the color chain.

## Events

| Event | Params |
|---|---|
| `wallpaper.changed` | `{monitor,workspace,path,seq}` |
| `palette.changed` | `{mode,from_cache,seq}` |
| `theme.changed` | `{variant,partial,seq}` |
| `engine.status_changed` | `{engine,status}` |
| `pipeline.failed` | `{stage,detail,seq}` |

`wallpaper.changed` also carries a `skipped` reason when an `only_if_missing`
request left that slot unchanged, including each skipped slot of a batch.

A full chain emits `wallpaper.changed`, then `palette.changed`, then
`theme.changed` (`partial:true` when a template failed). `engine.status_changed`
reports real transitions: `{daemon, ready}` after the startup palette and paint
complete (bounded at 10 s),
`{daemon, reloaded}` after a successful reload, `{daemon, stopping}` once before
exit, and `{wallpaper, ready|degraded}` when compositor availability changes.

## Example

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"status","params":{}}' \
  | socat - "UNIX-CONNECT:$XDG_RUNTIME_DIR/lugwall/lugwall.sock"
```

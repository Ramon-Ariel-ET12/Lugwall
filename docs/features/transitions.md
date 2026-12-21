# Transitions

Transitions animate the change from the currently displayed wallpaper to a newly
requested one. They make workspace switches and explicit wallpaper changes
visually clear without delaying the assignment update.

## Animation settings

Animation settings are user-facing configuration and runtime controls, not
hardcoded daemon choices:

```toml
[wallpaper]
transition = "slide" # slide | fade | zoom | blur | wipe | circle | split | none
duration_ms = 600    # 50..2000 milliseconds
easing = "ease-in-out" # linear | ease-in | ease-out | ease-in-out
```

- `none` is an alias for `cut`, which shows the destination immediately.
- `duration_ms` defaults to `600` and is clamped to `50..2000`.
- `easing` defaults to `ease-in-out`; `ease-out` preserves the historical cubic
  curve.
- `LUGWALL_TRANSITION`, `LUGWALL_DURATION_MS` and `LUGWALL_EASING` override the
  configuration file for a process.

Runtime controls:

```bash
lugwall wallpaper transition              # print effective values
lugwall wallpaper transition circle       # change the effect
lugwall wallpaper transition --duration-ms 350 --easing linear
```

The IPC method `wallpaper.transition` exposes the same controls, validates
input, applies changes to future paints and atomically persists the effective
values to `config.toml`. `status.animation` reports the active settings.

A transition captures its effect, duration and curve when it is created.
Changing the settings while a transition is running does not reset, shorten,
restart or otherwise modify that transition.

## Latest-request-wins contract

Transitions are deliberately simple: for each output, the newest accepted paint
request wins.

- Every accepted wallpaper change — a workspace switch, explicit `set`,
  preview or startup paint — supersedes any older pending preparation and any
  active transition on the same output.
- There is at most one active transition and at most one pending request per
  output. Transitions never accumulate in a FIFO animation queue.
- A superseded transition is discarded immediately. Its frames, render targets,
  renderer state and references are released; decoder sessions that lost their
  last reference stop in the same paint step. A superseded pending request never
  starts, and queued stale media preparation is skipped.
- The newest request starts its transition as soon as its media is prepared. It
  is not blocked behind older preparation or an older animation.
- A new transition never restarts or modifies an existing transition because
  the existing transition has already been discarded. Other outputs keep their
  own active transitions and progress independently.
- A transition never remains active after completion, discard, failure or
  output removal. Every started transition ends as completed, discarded or
  failed.
- Forced startup paints and post-switch correction repaints use cuts by design;
  they are not user animation choices.

If a newer request supersedes a running transition, the accepted destination of
the older request can be reused as the source frame for the replacement
transition. That avoids re-decoding the same wallpaper while keeping a single
active transition and a single set of buffers per output.

## Lifecycle and diagnostics

A transition has one active lifecycle: it is created with its immutable source
and destination snapshots, starts its visible clock only after the first frame
is accepted by the presentation backend, runs to its configured duration, and
then releases its resources.

`status.runtime.counters` reports cumulative `started_transitions`,
`completed_transitions`, `discarded_transitions`, `failed_transitions` and
`released_transitions`. At rest:

- `started_transitions = completed_transitions + discarded_transitions + failed_transitions`
- `released_transitions = started_transitions`

The per-output diagnostic entry lists the active transition (or none while a
request is preparing), `pending_transitions` (0 or 1), timing details and frame
counts. `max_concurrent_transitions` reports the peak across outputs and is
bounded by the number of outputs because each output has at most one active
transition.

## Rendering

The renderer owns transition execution and presentation:

- There is one presentation owner per output. It renders and presents at most
  one coherent frame per available compositor frame callback, so competing
  presenters and framebuffer races cannot occur.
- Only the current transition renders frames. There are no occluded concurrent
  layers or multi-layer composition buffers to maintain.
- Source and destination frames are immutable snapshots; consecutive requests
  for the same wallpaper share already fitted frames instead of re-copying
  them. Frame buffers are bounded and reused while the transition runs, with no
  unbounded intermediate cache.
- Presentation backpressure delays presentation without shortening or resetting
  the visible animation clock. A slow presentation does not block other outputs
  from presenting their own frames.
- A request arriving while a frame is being rendered or presented cannot
  resurrect the superseded transition; it is discarded before it can be
  reinserted or committed.

For a normal workspace switch, the compositor may already animate the workspace
change. Lugwall animates the switch once and schedules two forced cut
corrections after the settle window (`LUGWALL_SETTLE_MS`, default 500 ms);
corrections wait while the output has active work and never interrupt a running
transition. Consecutive duplicate events for a destination already being shown
or painted are suppressed, while failed or discarded targets are retryable.

## Interactions

- **Wallpaper assignments:** every accepted workspace change resolves its
  assignment first; an unassigned workspace keeps what is already displayed and
  creates no transition.
- **Animated playback:** still and animated transitions share one lifecycle.
  Animated sources and destinations keep decoder sessions alive while the
  transition references their paths; superseded or completed transitions stop
  decoder sessions that are no longer referenced. Live frames update the active
  transition snapshots without resetting their clocks.
- **Palette and themes:** only the committed destination drives palette and
  template updates. A discarded transition never publishes a stale palette.
- **Preview:** a preview is a non-persisted paint with the configured
  transition. A newer request supersedes an active preview; if the preview was
  already presented, the committed wallpaper is restored or the replacement
  transition uses the committed source. Clearing the preview repaints the saved
  assignment.
- **Multi-monitor:** latest-request-wins applies per output. A switch on one
  output never discards or changes the progress of a transition on another
  output.

## Guarantees and constraints

- Each output has at most one active and one pending transition.
- Rapid workspace switching converges on the newest accepted destination and
  never leaves stale transitions active or pending.
- Completion, discard and failure release frames, render targets and decoder
  references; static idle retains no transition resources.
- Transient startup and transition peaks are reported separately from
  steady-state memory limits; see
  [Performance and resources](performance-and-resources.md).

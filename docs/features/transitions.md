# Transitions

Transitions animate the change from the currently displayed wallpaper to a newly
requested one. They make workspace switches and explicit wallpaper changes
visually clear without delaying the assignment update or blocking later
requests.

## Animation settings

Animation settings belong to the user-facing configuration and runtime
controls, not to animation scheduling logic:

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

## Transition contract

- Every accepted wallpaper change — a workspace switch, explicit `set`,
  preview or startup paint — creates its own transition once its media is ready.
- Workspace state resolution is separate from transition lifecycles. Resolving
  which assignment belongs to a workspace determines a transition's immutable
  destination; it does not cancel or reorder already started animations.
- Workspace changes never automatically cancel previously started transitions.
  Every started transition continues until it completes, fails or is evicted by
  the concurrency guard.
- Each transition has its own clock and progress. Starting a new transition
  never restarts, resets, freezes or modifies the progress of an existing one.
- Transitions do not wait in a FIFO animation queue. Prepared requests start
  immediately; only media preparation happens asynchronously before admission.
- A transition never remains active after completion, discard, failure or
  output removal. Completion and discard release its frames, render targets,
  renderer state and any playback references that existed only for it.
- The configured animation is applied when a wallpaper change occurs. Forced
  startup paints and post-switch correction repaints use cuts by design; they
  are not user animation choices.

## Concurrency guard

At most **10 active transitions** are maintained globally by default. The limit
is a resource guard, not an animation scheduler:

- When a newly prepared transition would exceed the limit, the **oldest active
  transition is discarded** and the new transition starts immediately.
- Other active transitions are untouched: they keep their existing progress and
  finish normally.
- A discarded transition is terminal. Its resources are dropped immediately;
  decoder sessions no longer referenced are stopped in the same paint step.
- If the discarded transition was the visible layer, the renderer presents the
  accepted destination as a cut so the screen cannot remain on a discarded
  intermediate frame. If a newer active transition already covers it, that
  newer layer remains authoritative.
- There is no unbounded transition queue. Beyond active transitions, only a
  bounded amount of media preparation may be in flight; overflow is explicit
  backpressure.

`status.runtime.counters` reports cumulative `started_transitions`,
`completed_transitions`, `discarded_transitions`, `failed_transitions` and
`released_transitions` together with `max_concurrent_transitions`. Active
transitions are listed per output under `status.runtime.outputs.<output>
.active_transitions`. At rest, every started transition is accounted for by
completion, discard or failure, and `released_transitions` equals the sum of
terminal outcomes.

## Rendering and composition

The renderer owns composition. Multiple active transitions for one monitor
coexist without interfering:

- Every active transition advances and renders its own animation frame,
  including when occluded by a newer transition. Starting a new transition does
  not reset an older transition's frames or clock.
- There is one presentation owner per output. It presents at most one coherent
  composed frame per available compositor frame callback, so competing
  presenters and framebuffer races cannot occur.
- Composition is deterministic newest-opaque-layer-wins: the visible layer is
  the newest active or completed destination accepted for the output. An older
  transition can finish or be discarded without overwriting a newer
  destination.
- New transitions take an immutable snapshot of the previous destination as
  their source; a later workspace query never changes an admitted transition's
  source or destination pixels.
- Frame buffers per transition are bounded and reused rather than allocated
  per frame. There is no unbounded intermediate frame cache.
- Presentation backpressure affects the output's presentation schedule but does
  not stop or reset progress of its transitions or transitions on other
  outputs.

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
  Playback decoders stay alive while an active transition references their path
  and stop when the last reference releases; live frames update transition
  snapshots without resetting their clocks.
- **Palette and themes:** the newest committed destination drives palette and
  template updates. An older transition completing late cannot replace the
  palette of a newer workspace; a discarded transition does not publish a
  stale palette.
- **Preview:** a preview is a non-persisted paint with the configured
  transition. Clearing the preview restores the assigned wallpaper. A preview
  evicted by the guard restores the committed wallpaper rather than making the
  preview permanent.
- **Multi-monitor:** the concurrency limit is global across outputs. Evicting a
  transition on one output never changes another output's progress.

## Guarantees and constraints

- One accepted request starts one transition; it ends as completed, discarded or
  failed. No lifecycle remains active after its terminal outcome.
- At most 10 transitions are active by default; the limit may be adjusted only
  as an explicit resource-policy change followed by full revalidation.
- Rapid switching, overlapping same-output transitions, mixed static/animated
  transitions and multi-monitor traffic preserve the newest accepted
  destination and independent survivor progress.
- Repeated completion, discard and failure release frame buffers, render
  targets and decoder references; static idle retains no transition resources.
- Transient startup and transition peaks are reported separately from
  steady-state memory limits; see
  [Performance and resources](performance-and-resources.md).

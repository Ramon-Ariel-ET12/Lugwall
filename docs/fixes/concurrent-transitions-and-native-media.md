# Fix records

Contributor-facing notes for user-visible bugs whose root cause and regression
coverage matter beyond a changelog line.

## Concurrent transitions and native media playback

### Symptoms

- Rapid Hyprland workspace switches froze, cancelled, reset or silently skipped
  started wallpaper transitions, and the final wallpaper could belong to an
  older event.
- A transition that became occluded by a newer event advanced its clock and was
  marked completed without rendering its own frames.
- Animated GIF/video playback depended on an external `mpvpaper` child. During a
  transition the old wallpaper was stopped too early or a superseded request
  started a player, and the palette depended on an `ffmpeg` process for the
  poster.

### Root causes

1. Presentation rendered only the highest-sequence transition and treated older
   active transitions as logically completed without frame work.
2. Transition source snapshots were taken from possibly stale or partially
   presented state rather than the previous activation's immutable destination.
3. One presentation loop could wait on a busy Wayland slot/frame callback,
   stalling every animation on that output; callbacks were owned by transitions.
4. Media playback was process-based and reconciled from completed state only,
   so active transitions did not own their decoder references.
5. Circle transition CPU math used a floating-point radius test that differed
   from the GPU integer shader at boundary pixels.

### Fixes

- Immutable `WorkspaceEvent` identity and ordered per-output async preparation
  admission; newest-state-wins applies only to not-yet-started queued requests.
- Independent per-transition clocks, render targets and
  `Created → Running → Completed → Released` lifecycles. Every due transition
  renders its own frames (including occluded layers), renders its terminal frame
  before release, and reports rendered/composited/occluded/presented counts.
- Newest-opaque composition: highest sequence id is visible; `completed_top`
  prevents late older completions from overwriting a newer destination; each new
  transition captures the previous immutable destination as its source.
- Output-owned Wayland frame callbacks, non-blocking slot acquisition with a 2 ms
  backpressure retry, and output-independent progress; a stalled presentation
  never stops other transitions or outputs.
- Native FFmpeg decoding through the C shim in
  `crates/lugwall-wallpaper/src/media`; one bounded decoder worker per active
  `(monitor, path)`; immutable timestamped BGRA frames; bounded queues and frame
  dropping under lag. Decoders remain alive while any active transition or the
  completed top layer references the path, and stop after release.
- All transitions, including animated media, run through the common
  `FrameRenderer` pipeline; live frames update active source/destination
  snapshots without resetting animation clocks. Posters are encoded natively.
- Shared render contract in `lugwall-core`, CPU pixel engine extracted to
  `lugwall-cpu`, GPU backend depends on the same contract types. `live` and `gpu`
  features are independent.

### Regression coverage

`crates/lugwall-wallpaper/src/tests/{concurrency,lifecycle,media,memory}.rs` (deterministic A–I suite plus native fixtures and memory regression coverage):

- `test_a_workspace_4_to_3_to_4_completes_both_and_ends_on_4`
- `test_b_rapid_traversal_runs_concurrently_in_event_order`
- `test_c_independent_animation_clocks`
- `test_d_reverse_preparation_completion_preserves_activation_order`
- `test_e_repeated_alternation_never_lets_old_destination_win`
- `test_f_occluded_transition_renders_its_own_animation_and_reports_frames`
- `test_f_exposed_transition_keeps_rendering_after_a_newer_event`
- `test_g_presentation_backpressure_does_not_stop_animation_clocks`
- `test_f_mixed_media_retains_resources_and_defers_player_changes`
- `test_g_multi_monitor_concurrency_and_isolation`
- `test_h_stress_keeps_lifecycle_bounded_and_final_correct`
- `test_i_live_media_frames_update_transitions_and_release_decoders`
- `native_gif_and_video_play_and_transition_through_common_pipeline`
- `native_media_rapid_switches_keep_every_transition_and_final_media`
- `media::tests::native_decoder_reads_probe_and_multiple_frames`
- `media::tests::static_png_probe_is_not_animated_and_writes_native_poster`

`crates/lugwall-cpu` owns effect endpoints/mask tests; `gpu_correctness.rs`
requires CPU/GPU output within one 8-bit level and exact circle masks; the
`lugwall` integration suite covers daemon lifecycle and native `player` status.
Live validation on Hyprland with `circle` transitions and a real MP4 workspace
is recorded in `docs/testing.md`.

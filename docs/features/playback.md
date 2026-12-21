# Playback

Playback lets GIF and video files act as wallpapers. Lugwall decodes them
itself and presents frames through the same renderer as static wallpaper and
transitions; no `mpvpaper`, `ffmpeg` or other external player process is
spawned for wallpaper playback.

## Behavior

- Animated media loops continuously while it is the displayed wallpaper.
- Decoders are paced to media timestamps: frames are presented when due, late
  frames are dropped rather than accumulating in memory, and the decoder runs
  at most one decoded frame ahead of the renderer.
- During a transition, the animated source and destination keep their decoder
  sessions alive so moving frames update the transition without restarting its
  clock. A session stops as soon as no active transition and no completed top
  layer references its path.
- Static-to-dynamic, dynamic-to-static and dynamic-to-dynamic changes all use
  the normal latest-request-wins transition contract. Because there is at most
  one active transition per output, an animated source and destination share
  that single transition until it completes or is superseded.
- Switching back to a static wallpaper releases the animated decoder, its live
  frame and the FFmpeg shared libraries when the last decoder stops. Static idle
  keeps no decoder session, live frame or FFmpeg mapping.
- When an active animated transition is superseded by a newer request, its
  references are released immediately; orphaned decoder sessions are stopped in
  the same paint step.
- Decoder startup failure, corrupt media, rewind failure and unexpected decoder
  death are surfaced as explicit playback errors in status/runtime diagnostics
  instead of freezing on a stale frame. Failed sessions remain visible for
  diagnosis and are not silently respawned in a loop.

## Palette source

An animated wallpaper's palette is extracted from a poster frame or a small
palette thumbnail of its first frame, never from every playback frame. The
poster is generated natively and cached under the Lugwall cache directory;
switching to the animated wallpaper does not depend on an external `ffmpeg`
process.

## Status and diagnostics

`status.player` is `native` when animated playback is available. Per-output
runtime diagnostics include:

- `playing_path` and `playback_paths` — the completed top target and all paths
  currently referenced by active transitions or completed playback.
- `playback_sessions` — per path: whether the session is started, whether the
  decoder is running, decoded/presented/dropped frame counts, pending frames and
  bytes, last PTS, origin/next-due timing and any error.
- `active_decoder_sessions`, `live_frame_paths`, `live_frame_bytes`,
  `playback_frames_*`, `playback_errors` and matching global counters in
  `status.runtime.counters`.

A healthy playing wallpaper shows increasing decoded and presented frames, a
running decoder session and no playback error. After a return to static, the
paths, live frames and decoder sessions are empty.

## Constraints

- Playback requires the `live` feature build and readable FFmpeg shared
  libraries (`ffmpeg` runtime package on Arch Linux). MP4/MOV/M4V files use
  Lugwall's native sample-table demuxer; other animated containers may use
  FFmpeg's demuxer through the lazy library loader.
- Playback is active work, not idle: dynamic steady-state memory is measured
  and budgeted separately from static idle. See
  [Performance and resources](performance-and-resources.md).
- GPU mode affects rendering and presentation only. Decoding and poster/palette
  extraction remain on the CPU for predictable behavior and identical palettes.
- Playback has no audio path and no external synchronization protocol; a frame
  accepted by the compositor is not proof of a specific vblank.

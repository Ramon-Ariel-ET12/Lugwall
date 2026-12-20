use super::*;

fn drive_real(eng: &Engine, duration: Duration, events: &mut Vec<EngineEvent>) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        let report = eng.step_presentations(Instant::now());
        events.extend(report.events);
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[test]
fn native_gif_and_video_play_and_transition_through_common_pipeline() {
    let dir = temp_dir("native-media");
    let backend = Arc::new(RecordingBackend::default());
    let still = dir.join("one.png");
    let final_still = dir.join("four.png");
    png(&still, 32, 24, [180, 40, 40]);
    png(&final_still, 32, 24, [40, 180, 40]);
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let gif = fixtures.join("two_frame.gif");
    let video = fixtures.join("tiny.mp4");

    let player = Arc::new(NativePlayer::new());
    let eng = engine_with(
        &dir,
        backend.clone(),
        player.clone(),
        Arc::new(NativePreparer),
    );
    eng.set_output_size("DP-1", 32, 24);
    eng.set_effect(Effect::Fade);
    eng.set_transition_ms(120);
    let entries = vec![
        ("1".to_string(), still.to_string_lossy().into_owned()),
        ("2".to_string(), gif.to_string_lossy().into_owned()),
        ("3".to_string(), video.to_string_lossy().into_owned()),
        ("4".to_string(), final_still.to_string_lossy().into_owned()),
    ];
    eng.set_wallpapers_batch("DP-1", &entries, None).unwrap();
    eng.seed_shown("DP-1", 1, &still.to_string_lossy());
    let mut events = Vec::new();

    // Image -> GIF: native decoder starts at admission, frames enter the
    // transition and continue after completion.
    let seq = eng
        .submit_set(
            "DP-1",
            Some("2"),
            &gif.to_string_lossy(),
            Effect::Fade,
            120,
            Easing::Linear,
            RequestKind::Workspace,
            false,
        )
        .unwrap();
    assert!(seq > 0);
    drive_real(&eng, Duration::from_millis(450), &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert!(diag.counters.completed_transitions >= 1);
    assert!(
        diag.outputs["DP-1"].playback_frames_decoded >= 2,
        "GIF decoder must produce multiple frames: {:?}",
        diag.outputs["DP-1"]
    );
    assert!(
        diag.outputs["DP-1"].playback_frames_presented > 0,
        "live GIF frames must be presented: {:?}",
        diag.outputs["DP-1"]
    );
    let frames_before = diag.outputs["DP-1"].playback_frames_presented;
    assert_eq!(
        diag.outputs["DP-1"].presented_wallpaper.as_deref(),
        Some(gif.to_string_lossy().as_ref())
    );

    // GIF -> Video: both decoders remain alive while the transition runs.
    let _ = eng
        .submit_set(
            "DP-1",
            Some("3"),
            &video.to_string_lossy(),
            Effect::Slide,
            160,
            Easing::EaseOut,
            RequestKind::Workspace,
            false,
        )
        .unwrap();
    drive_real(&eng, Duration::from_millis(120), &mut events);
    let mid = eng.diagnostics();
    assert!(!mid.outputs["DP-1"].playback_paths.is_empty());
    drive_real(&eng, Duration::from_millis(500), &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(
        diag.outputs["DP-1"].presented_wallpaper.as_deref(),
        Some(video.to_string_lossy().as_ref())
    );
    assert!(
        diag.outputs["DP-1"].playback_frames_decoded >= 3,
        "video frames must keep decoding after transition: {:?}",
        diag.outputs["DP-1"]
    );
    assert!(
        diag.outputs["DP-1"].playback_frames_presented > frames_before,
        "live video frames must be presented"
    );
    assert!(
        !diag.outputs["DP-1"]
            .playback_paths
            .iter()
            .any(|p| p.ends_with("two_frame.gif")),
        "released GIF decoder must be stopped: {:?}",
        diag.outputs["DP-1"].playback_paths
    );

    // Video -> Image while the video source is still decoding: the decoder
    // stays alive through the transition, then stops.
    let _ = eng
        .submit_set(
            "DP-1",
            Some("4"),
            &final_still.to_string_lossy(),
            Effect::Fade,
            160,
            Easing::Linear,
            RequestKind::Workspace,
            false,
        )
        .unwrap();
    drive_real(&eng, Duration::from_millis(80), &mut events);
    let during = eng.diagnostics();
    assert!(
        during.outputs["DP-1"]
            .playback_paths
            .iter()
            .any(|p| p.ends_with("tiny.mp4")),
        "outgoing video decoder stopped while transition active: {:?}",
        during.outputs["DP-1"].playback_paths
    );
    drive_real(&eng, Duration::from_millis(500), &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 180, 40]);
    assert!(diag.outputs["DP-1"].playback_paths.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_media_rapid_switches_keep_every_transition_and_final_media() {
    let dir = temp_dir("native-rapid");
    let backend = Arc::new(RecordingBackend::default());
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let gif = fixtures.join("two_frame.gif");
    let video = fixtures.join("tiny.mp4");
    let still = dir.join("still.png");
    let still2 = dir.join("still2.png");
    png(&still, 32, 24, [170, 20, 20]);
    png(&still2, 32, 24, [20, 170, 20]);
    let eng = engine_with(
        &dir,
        backend.clone(),
        Arc::new(NativePlayer::new()),
        Arc::new(NativePreparer),
    );
    eng.set_output_size("DP-1", 32, 24);
    eng.set_output_size("DP-2", 32, 24);
    let entries = vec![
        ("1".to_string(), still.to_string_lossy().into_owned()),
        ("2".to_string(), gif.to_string_lossy().into_owned()),
        ("3".to_string(), video.to_string_lossy().into_owned()),
        ("4".to_string(), still2.to_string_lossy().into_owned()),
    ];
    eng.set_wallpapers_batch("DP-1", &entries, None).unwrap();
    eng.set_wallpapers_batch("DP-2", &entries, None).unwrap();
    eng.seed_shown("DP-1", 1, &still.to_string_lossy());
    eng.seed_shown("DP-2", 1, &still.to_string_lossy());
    // Two monitors play different media concurrently.
    let mut events = Vec::new();
    let event = WorkspaceEvent {
        sequence_id: 1,
        output_id: "DP-1".into(),
        workspace_id: 3,
        workspace: "3".into(),
        received_at: Instant::now(),
    };
    let _ = eng
        .submit_workspace_event(event, Effect::Fade, 120, Easing::Linear)
        .unwrap();
    drive_real(&eng, Duration::from_millis(150), &mut events);
    let event = WorkspaceEvent {
        sequence_id: 2,
        output_id: "DP-2".into(),
        workspace_id: 2,
        workspace: "2".into(),
        received_at: Instant::now(),
    };
    let _ = eng
        .submit_workspace_event(event, Effect::Fade, 120, Easing::Linear)
        .unwrap();
    drive_real(&eng, Duration::from_millis(250), &mut events);
    let both = eng.diagnostics();
    assert_eq!(both.counters.failed_transitions, 0);
    assert!(both.outputs["DP-1"].playback_frames_decoded >= 2);
    assert!(both.outputs["DP-2"].playback_frames_decoded >= 2);

    // Rapid 4 -> 3 -> 4 -> 3 -> 4 burst while both media are decoding.
    for (index, ws) in [4, 3, 4, 3, 4].iter().enumerate() {
        let event = WorkspaceEvent {
            sequence_id: index as u64 + 10,
            output_id: "DP-1".into(),
            workspace_id: *ws,
            workspace: ws.to_string(),
            received_at: Instant::now(),
        };
        let _ = eng
            .submit_workspace_event(event, Effect::Slide, 120, Easing::Linear)
            .unwrap();
        drive_real(&eng, Duration::from_millis(15), &mut events);
    }
    drive_real(&eng, Duration::from_millis(600), &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert!(
        diag.counters.started_transitions
            == diag.counters.completed_transitions + diag.counters.failed_transitions,
        "every admitted transition must reach a terminal state: {:?}",
        diag.counters
    );
    assert!(diag.outputs["DP-1"].active_transitions.is_empty());
    assert!(eng.shows("DP-1", 4));
    assert_eq!(final_rgb(&backend, "DP-1"), [20, 170, 20]);
    assert!(diag.outputs["DP-2"].active_transitions.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_i_live_media_frames_update_transitions_and_release_decoders() {
    let dir = temp_dir("i-live-media");
    let backend = Arc::new(RecordingBackend::default());
    let still = dir.join("one.png");
    let clip = dir.join("two.mp4");
    png(&still, 32, 24, [140, 20, 20]);
    std::fs::write(&clip, b"mp4").unwrap();
    let preparer = PrefilledPreparer::with([
        (
            still.to_string_lossy().into_owned(),
            decoded(32, 24, [140, 20, 20]),
        ),
        (
            clip.to_string_lossy().into_owned(),
            decoded(32, 24, [10, 20, 200]),
        ),
    ]);
    let player = Arc::new(NullPlayer {
        present: true,
        ..Default::default()
    });
    let eng = engine_with(&dir, backend.clone(), player.clone(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &still), (2, &clip)]);
    eng.seed_shown("DP-1", 1, &still.to_string_lossy());
    let key = ("DP-1".to_string(), clip.to_string_lossy().into_owned());
    let inject = |pts_us: i64, rgb: [u8; 3]| {
        player
            .events
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .push(PlaybackEvent::Frame(PlaybackFrame {
                image: decoded(32, 24, rgb),
                pts_us,
                duration_us: 80_000,
            }));
    };
    let t0 = Instant::now();
    let mut events = Vec::new();
    inject(0, [10, 20, 200]);
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].lifecycle_state, TransitionState::Running);
    assert!(eng.diagnostics().outputs["DP-1"]
        .playback_paths
        .contains(&clip.to_string_lossy().into_owned()));

    inject(80_000, [20, 200, 20]);
    step_at(&eng, t0, 80, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].lifecycle_state, TransitionState::Running);
    assert!(active[0].rendered_frames >= 1);

    inject(160_000, [200, 160, 20]);
    step_at(&eng, t0, 160, &mut events);
    inject(260_000, [40, 220, 220]);
    step_at(&eng, t0, 200, &mut events);
    step_at(&eng, t0, 260, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 1);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.released_transitions, 1);
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.playback_frames_decoded, 4);
    assert_eq!(diag.counters.playback_frames_dropped, 0);
    assert_eq!(diag.counters.playback_errors, 0);
    assert!(diag.counters.playback_frames_presented >= 1);
    assert!(diag.outputs["DP-1"].active_transitions.is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 220, 220]);

    // Switching to a still must keep the outgoing video decoder alive while
    // the transition references it, then stop it after release.
    submit_ws(&eng, 2, "DP-1", 1, Effect::Slide, 100, Easing::Linear);
    step_at(&eng, t0, 300, &mut events);
    step_at(&eng, t0, 350, &mut events);
    assert!(eng.diagnostics().outputs["DP-1"]
        .playback_paths
        .contains(&clip.to_string_lossy().into_owned()));
    assert!(!player
        .stops
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("two.mp4")));
    step_at(&eng, t0, 450, &mut events);
    let diag = eng.diagnostics();
    assert!(diag.outputs["DP-1"].playback_paths.is_empty());
    assert!(player
        .stops
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("two.mp4")));
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [140, 20, 20]);
    let _ = std::fs::remove_dir_all(&dir);
}

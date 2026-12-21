use super::*;

// ---------------------------------------------------------------------------
// Mandatory regression tests A-H
// ---------------------------------------------------------------------------

#[test]
fn test_a_workspace_4_to_3_to_4_completes_both_and_ends_on_4() {
    let dir = temp_dir("a-4-3-4");
    let a = dir.join("ws4.png");
    let b = dir.join("ws3.png");
    png(&a, 32, 24, [220, 30, 30]);
    png(&b, 32, 24, [30, 220, 30]);
    let backend = Arc::new(RecordingBackend::default());
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [220, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 220, 30]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(4, &a), (3, &b)]);
    eng.set_effect(Effect::Slide);
    eng.seed_shown("DP-1", 4, &a.to_string_lossy());

    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(eng.active_transitions("DP-1").len(), 1);

    advance(&eng, t0, 50, 100, 50, &mut events);
    let before = eng.active_transitions("DP-1");
    assert_eq!(before.len(), 1);
    assert!(before[0].current_progress > 0.2 && before[0].current_progress < 0.9);

    submit_ws(&eng, 2, "DP-1", 4, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 100, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(
        active.len(),
        2,
        "second transition must not replace the first"
    );
    let first = active.iter().find(|t| t.sequence_id == 1).unwrap();
    assert!(
        (first.current_progress - before[0].current_progress).abs() < 1e-9,
        "new workspace event reset the first transition's progress"
    );
    assert_eq!(first.destination_workspace.as_deref(), Some("3"));
    let second = active.iter().find(|t| t.sequence_id == 2).unwrap();
    assert_eq!(second.source_workspace.as_deref(), Some("3"));
    assert_eq!(second.destination_workspace.as_deref(), Some("4"));

    advance(&eng, t0, 150, 450, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.started_transitions, 2);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 2);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(eng.diagnostics().counters.released_transitions, 2);
    assert_eq!(final_rgb(&backend, "DP-1"), [220, 30, 30]);
    let started = count_started_for(&events, "DP-1");
    assert_eq!(started, vec![1, 2]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_b_rapid_traversal_runs_concurrently_in_event_order() {
    let dir = temp_dir("b-rapid");
    let backend = Arc::new(RecordingBackend::default());
    let mut entries = Vec::new();
    let mut files = Vec::new();
    let mut images = Vec::new();
    for ws in 1..=7i32 {
        let rgb = [20 + ws as u8 * 20, 200 - ws as u8 * 15, 100 + ws as u8 * 5];
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 32, 24, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(32, 24, rgb)));
        entries.push((ws, p.clone()));
        files.push(p);
    }
    let preparer = PrefilledPreparer::with(images);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &entries);
    eng.seed_shown("DP-1", 1, &files[0].to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    // Initial workspace 1 is seeded; events switch to 2..7 at 40 ms spacing
    // while every transition lasts 500 ms.
    for (index, ws) in (2..=7).enumerate() {
        let at = index as u64 * 40;
        submit_ws(
            &eng,
            (index + 1) as u64,
            "DP-1",
            ws,
            Effect::Slide,
            500,
            Easing::Linear,
        );
        if at > 0 {
            advance(
                &eng,
                t0,
                (index as u64 - 1) * 40 + 10,
                at - 10,
                10,
                &mut events,
            );
        }
        step_at(&eng, t0, at, &mut events);
    }
    assert_eq!(
        eng.active_transitions("DP-1").len(),
        6,
        "all six transitions must be active simultaneously"
    );
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 6);
    assert_eq!(diag.counters.max_concurrent_transitions, 6);
    assert_eq!(diag.outputs["DP-1"].active_peak, 6);

    let at200 = eng
        .active_transitions("DP-1")
        .into_iter()
        .find(|t| t.sequence_id == 1)
        .unwrap()
        .current_progress;
    advance(&eng, t0, 210, 260, 10, &mut events);
    let at260 = eng
        .active_transitions("DP-1")
        .into_iter()
        .find(|t| t.sequence_id == 1)
        .unwrap()
        .current_progress;
    assert!(
        at260 > at200,
        "earlier transition kept advancing after newer starts"
    );
    assert!((at200 - 0.40).abs() < 0.02, "progress {at200}");
    assert!((at260 - 0.52).abs() < 0.02, "progress {at260}");

    advance(&eng, t0, 270, 900, 10, &mut events);
    let started = count_started_for(&events, "DP-1");
    assert_eq!(started, vec![1, 2, 3, 4, 5, 6]);
    let completed: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::TransitionCompleted {
                sequence_id,
                output_id,
                destination_workspace,
                progress,
                ..
            } if output_id == "DP-1" => {
                assert_eq!(*progress, 1.0);
                assert!(destination_workspace.is_some());
                Some(*sequence_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 6, "every started transition must complete");
    for ws_pair in 1..=6u64 {
        assert!(completed.contains(&ws_pair));
    }
    assert_eq!(eng.diagnostics().counters.started_transitions, 6);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 6);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(eng.diagnostics().counters.released_transitions, 6);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [160, 95, 135]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_c_independent_animation_clocks() {
    let dir = temp_dir("c-clocks");
    let backend = Arc::new(RecordingBackend::default());
    let mut images = Vec::new();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for (name, rgb) in [("a.png", [220, 20, 20]), ("b.png", [20, 20, 220])] {
        let p = dir.join(name);
        png(&p, 32, 24, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(32, 24, rgb)));
    }
    let a = files.len();
    let _ = a;
    let pa = dir.join("a.png");
    let pb = dir.join("b.png");
    files.push(pa.clone());
    files.push(pb.clone());
    entries.push((1, pa.clone()));
    entries.push((2, pb.clone()));
    let preparer = PrefilledPreparer::with(images);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    eng.set_output_size("DP-2", 32, 24);
    assign(&eng, "DP-1", &entries);
    assign(&eng, "DP-2", &entries);
    eng.seed_shown("DP-1", 1, &pa.to_string_lossy());
    eng.seed_shown("DP-2", 1, &pa.to_string_lossy());

    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    submit_ws(&eng, 2, "DP-2", 2, Effect::Slide, 500, Easing::Linear);
    step_at(&eng, t0, 100, &mut events);
    assert_eq!(eng.active_transitions("DP-2")[0].current_progress, 0.0);

    advance(&eng, t0, 110, 250, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    let dp2 = eng.active_transitions("DP-2");
    assert_eq!(dp2.len(), 1);
    assert!(
        (dp2[0].current_progress - 0.3).abs() < 0.02,
        "DP-2 progress {} must derive from its own start",
        dp2[0].current_progress
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [20, 20, 220]);

    advance(&eng, t0, 260, 650, 10, &mut events);
    assert!(eng.active_transitions("DP-2").is_empty());
    assert_eq!(final_rgb(&backend, "DP-2"), [20, 20, 220]);
    assert_eq!(eng.diagnostics().counters.started_transitions, 2);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_d_reverse_preparation_completion_preserves_activation_order() {
    let dir = temp_dir("d-reverse");
    let backend = Arc::new(RecordingBackend::default());
    let mut files = Vec::new();
    let mut entries = Vec::new();
    let mut image_map = HashMap::new();
    for ws in 1..=4i32 {
        let rgb = [ws as u8 * 50, 40, 220 - ws as u8 * 40];
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 32, 24, rgb);
        files.push(p.clone());
        entries.push((ws, p.clone()));
        image_map.insert(p.to_string_lossy().into_owned(), decoded(32, 24, rgb));
    }
    let gate = Arc::new(Gate::new());
    let gate_path = files[1].to_string_lossy().into_owned();
    let preparer = GatedPreparer {
        images: Arc::new(image_map),
        gates: HashMap::from([(gate_path, Arc::clone(&gate))]),
    };
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &entries);
    eng.seed_shown("DP-1", 1, &files[0].to_string_lossy());

    let t0 = Instant::now();
    let mut events = Vec::new();
    // ws2 (seq1) prep is gated; ws3 (seq2) and ws4 (seq3) complete first.
    let event = WorkspaceEvent {
        sequence_id: 1,
        output_id: "DP-1".to_string(),
        workspace_id: 2,
        workspace: "2".to_string(),
        received_at: Instant::now(),
    };
    eng.submit_workspace_event(event, Effect::Slide, 300, Easing::Linear)
        .unwrap()
        .expect("assignment");
    gate.wait_started();
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 300, Easing::Linear);
    submit_ws(&eng, 3, "DP-1", 4, Effect::Slide, 300, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert!(
        eng.active_transitions("DP-1").is_empty(),
        "later prepared requests must not start ahead of the blocked head"
    );
    assert_eq!(eng.diagnostics().counters.started_transitions, 0);

    gate.release();
    wait_prepared(&eng, "DP-1", 1);
    step_at(&eng, t0, 0, &mut events);
    let started = count_started_for(&events, "DP-1");
    assert_eq!(started, vec![1, 2, 3]);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 3);
    let by_seq: HashMap<u64, _> = active.iter().map(|t| (t.sequence_id, t)).collect();
    assert_eq!(by_seq[&1].destination_workspace.as_deref(), Some("2"));
    assert_eq!(by_seq[&2].destination_workspace.as_deref(), Some("3"));
    assert_eq!(by_seq[&3].destination_workspace.as_deref(), Some("4"));
    assert_eq!(by_seq[&2].source_workspace.as_deref(), Some("2"));
    assert_eq!(by_seq[&3].source_workspace.as_deref(), Some("3"));
    assert_eq!(
        by_seq[&1].source_wallpaper,
        files[0].to_string_lossy(),
        "first transition must start from the seeded workspace 1 image"
    );
    assert_eq!(
        by_seq[&2].source_wallpaper,
        files[1].to_string_lossy(),
        "seq 2 must own workspace 2 as its source, not a delayed query"
    );
    assert_eq!(
        by_seq[&3].source_wallpaper,
        files[2].to_string_lossy(),
        "seq 3 must own workspace 3 as its source"
    );

    advance(&eng, t0, 10, 400, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [200, 40, 60]);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_e_repeated_alternation_never_lets_old_destination_win() {
    let dir = temp_dir("e-alternate");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [230, 30, 30]);
    png(&b, 32, 24, [30, 30, 230]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [230, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 30, 230]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    let sequence = [2i32, 1, 2, 1];
    for (index, ws) in sequence.iter().enumerate() {
        let at = index as u64 * 50;
        if index > 0 {
            advance(&eng, t0, at - 40, at - 10, 10, &mut events);
        }
        submit_ws(
            &eng,
            (index + 1) as u64,
            "DP-1",
            *ws,
            Effect::Slide,
            300,
            Easing::Linear,
        );
        step_at(&eng, t0, at, &mut events);
    }
    advance(&eng, t0, 160, 700, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [230, 30, 30]);
    let last = backend.last("DP-1").unwrap();
    assert_eq!(&last.pixels[0..4], &[30, 30, 230, 255]);
    assert_eq!(eng.diagnostics().counters.started_transitions, 4);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 4);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    let calls_after_settle = backend.count();
    step_at(&eng, t0, 800, &mut events);
    assert_eq!(backend.count(), calls_after_settle);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_f_occluded_transition_renders_its_own_animation_and_reports_frames() {
    let dir = temp_dir("f-occluded");
    let backend = Arc::new(RecordingBackend::default());
    let mut entries = Vec::new();
    let mut images = Vec::new();
    let mut files = Vec::new();
    for (ws, rgb) in [(1, [200u8, 30, 30]), (2, [30, 200, 30]), (3, [30, 30, 200])] {
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 32, 24, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(32, 24, rgb)));
        entries.push((ws, p.clone()));
        files.push(p);
    }
    let preparer = PrefilledPreparer::with(images);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &entries);
    eng.seed_shown("DP-1", 1, &files[0].to_string_lossy());

    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Circle, 200, Easing::Linear);
    submit_ws(&eng, 2, "DP-1", 3, Effect::Circle, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(eng.active_transitions("DP-1").len(), 2);

    advance(&eng, t0, 20, 100, 10, &mut events);
    let mid = eng.active_transitions("DP-1");
    let first = mid.iter().find(|t| t.sequence_id == 1).unwrap();
    let second = mid.iter().find(|t| t.sequence_id == 2).unwrap();
    assert!((first.current_progress - 0.5).abs() < 0.03);
    assert!((second.current_progress - 0.5).abs() < 0.03);
    assert!(
        first.rendered_frames > 0,
        "occluded transition must render its own animation frames"
    );
    assert_eq!(first.rendered_frames, first.occluded_frames);
    assert_eq!(first.composited_frames, 0);
    assert_eq!(first.presented_frames, 0);
    assert!(second.rendered_frames > 0);
    assert_eq!(second.occluded_frames, 0);
    assert!(second.composited_frames > 0);
    assert!(second.presented_frames > 0);
    assert_eq!(first.destination_workspace.as_deref(), Some("2"));
    assert_eq!(second.destination_workspace.as_deref(), Some("3"));

    advance(&eng, t0, 110, 450, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    let completed: HashMap<u64, _> = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::TransitionCompleted {
                sequence_id,
                rendered_frames,
                composited_frames,
                occluded_frames,
                presented_frames,
                terminal_frame_rendered,
                progress,
                ..
            } => Some((
                *sequence_id,
                (
                    *rendered_frames,
                    *composited_frames,
                    *occluded_frames,
                    *presented_frames,
                    *terminal_frame_rendered,
                    *progress,
                ),
            )),
            _ => None,
        })
        .collect();
    let old = completed[&1];
    assert!(
        old.0 >= 5,
        "older transition rendered too few frames: {old:?}"
    );
    assert_eq!(old.1, 0, "occluded frames are not composited: {old:?}");
    assert_eq!(old.2, old.0, "every older frame was occluded: {old:?}");
    assert_eq!(
        old.3, 0,
        "older frames must not present over newer: {old:?}"
    );
    assert!(old.4, "older terminal frame must be rendered");
    assert_eq!(old.5, 1.0);
    let new = completed[&2];
    assert!(
        new.0 >= 5,
        "newer transition rendered too few frames: {new:?}"
    );
    assert_eq!(new.2, 0);
    assert!(new.3 > 0);
    assert!(new.4);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 200]);
    let counters = eng.diagnostics().counters;
    assert_eq!(counters.failed_transitions, 0);
    assert_eq!(counters.completed_transitions, 2);
    assert!(counters.occluded_frames > 0);
    assert!(counters.composited_frames > 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_f_exposed_transition_keeps_rendering_after_a_newer_event() {
    let dir = temp_dir("f-exposed");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    png(&a, 32, 24, [200, 30, 30]);
    png(&b, 32, 24, [30, 200, 30]);
    png(&c, 32, 24, [30, 30, 200]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [200, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 200, 30]),
        ),
        (
            c.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 30, 200]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b), (3, &c)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 300, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 20, 60, 10, &mut events);
    let before = eng.active_transitions("DP-1");
    assert_eq!(before.len(), 1);
    let rendered_before = before[0].rendered_frames;
    let presented_before = before[0].presented_frames;
    assert!(rendered_before > 0);
    assert!(presented_before > 0);

    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 300, Easing::Linear);
    step_at(&eng, t0, 70, &mut events);
    advance(&eng, t0, 80, 140, 10, &mut events);
    let during = eng.active_transitions("DP-1");
    let first = during.iter().find(|t| t.sequence_id == 1).unwrap();
    assert!(
        first.rendered_frames > rendered_before,
        "older transition must keep generating frames after a newer event"
    );
    assert!(first.occluded_frames > 0);
    assert_eq!(
        first.presented_frames, presented_before,
        "an occluded older transition must not present over the newer layer"
    );
    assert!(first.current_progress > 0.3);
    advance(&eng, t0, 150, 700, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_g_presentation_backpressure_does_not_shorten_visible_animation() {
    let dir = temp_dir("g-backpressure");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    png(&a, 32, 24, [210, 30, 30]);
    png(&b, 32, 24, [30, 210, 30]);
    png(&c, 32, 24, [30, 30, 210]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [210, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 210, 30]),
        ),
        (
            c.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 30, 210]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b), (3, &c)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    backend.set_backpressure_every(1);
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 20, 220, 10, &mut events);
    let active = eng.active_transitions("DP-1");
    let second = active
        .iter()
        .find(|t| t.sequence_id == 2)
        .expect("backpressured transition stays pending");
    assert_eq!(
        second.current_progress, 0.0,
        "waiting for the first presentation must not advance the animation clock"
    );
    assert!(!second.terminal_frame_rendered);
    assert_eq!(second.presented_frames, 0);
    assert!(eng.diagnostics().counters.backpressure_retries > 0);
    assert!(
        eng.diagnostics().counters.completed_transitions >= 1,
        "occluded older transition must not be blocked by the newer presentation"
    );

    backend.set_backpressure_every(0);
    step_at(&eng, t0, 230, &mut events);
    let second = eng
        .active_transitions("DP-1")
        .into_iter()
        .find(|t| t.sequence_id == 2)
        .unwrap();
    assert_eq!(
        second.current_progress, 0.0,
        "first successful presentation starts at progress zero"
    );
    assert_eq!(second.presented_frames, 1);
    assert!(!second.terminal_frame_rendered);
    advance(&eng, t0, 240, 430, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 210]);
    let completed = events
        .iter()
        .find_map(|e| match e {
            EngineEvent::TransitionCompleted {
                sequence_id,
                started_at,
                completed_at,
                ..
            } if *sequence_id == 2 => Some((*started_at, *completed_at)),
            _ => None,
        })
        .expect("second transition completed");
    let started = completed.0.expect("clock started on first presentation");
    assert_eq!(started, t0 + Duration::from_millis(230));
    assert_eq!(completed.1, t0 + Duration::from_millis(430));
    assert_eq!(
        completed.1.saturating_duration_since(started),
        Duration::from_millis(200)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_h_preparation_delay_does_not_shorten_visible_animation() {
    let dir = temp_dir("h-prep-delay");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [200, 40, 40]);
    png(&b, 32, 24, [40, 40, 200]);
    let gate = Arc::new(Gate::new());
    let preparer = GatedPreparer {
        images: Arc::new(HashMap::from([
            (
                a.to_string_lossy().into_owned(),
                decoded(32, 24, [200, 40, 40]),
            ),
            (
                b.to_string_lossy().into_owned(),
                decoded(32, 24, [40, 40, 200]),
            ),
        ])),
        gates: HashMap::from([(b.to_string_lossy().into_owned(), Arc::clone(&gate))]),
    };
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let event = WorkspaceEvent {
        sequence_id: 1,
        output_id: "DP-1".into(),
        workspace_id: 2,
        workspace: "2".into(),
        received_at: t0,
    };
    eng.submit_workspace_event(event, Effect::Slide, 200, Easing::Linear)
        .unwrap()
        .expect("assignment");
    gate.wait_started();
    let mut events = Vec::new();
    // Preparation is blocked through 500 ms of virtual time: no transition,
    // no rendered frame and no visible clock yet.
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 100, 300, 100, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(backend.count(), 0);
    gate.release();
    wait_prepared(&eng, "DP-1", 1);
    step_at(&eng, t0, 500, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].lifecycle_state, TransitionState::Running);
    assert_eq!(active[0].current_progress, 0.0);
    assert_eq!(active[0].presented_frames, 1);
    assert_eq!(active[0].started_at, Some(t0 + Duration::from_millis(500)));
    assert!(
        active[0].admission_to_first_submit_ms < 1.0,
        "frame should submit at admission: {}",
        active[0].admission_to_first_submit_ms
    );
    assert!(active[0].event_to_first_visible_ms >= 499.0);
    advance(&eng, t0, 550, 650, 100, &mut events);
    let mid = eng.active_transitions("DP-1");
    assert_eq!(mid.len(), 1);
    assert!(
        (mid[0].current_progress - 0.75).abs() < 0.03,
        "visible progress {}",
        mid[0].current_progress
    );
    step_at(&eng, t0, 700, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    let completed = events
        .iter()
        .find_map(|e| match e {
            EngineEvent::TransitionCompleted {
                sequence_id,
                started_at,
                completed_at,
                ..
            } if *sequence_id == 1 => Some((*started_at, *completed_at)),
            _ => None,
        })
        .expect("completion event");
    assert_eq!(completed.0, Some(t0 + Duration::from_millis(500)));
    assert_eq!(completed.1, t0 + Duration::from_millis(700));
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 40, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_i_delayed_first_presentation_waits_for_backend_without_shortening_animation() {
    let dir = temp_dir("i-present-delay");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [200, 40, 40]);
    png(&b, 32, 24, [40, 40, 200]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [200, 40, 40]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [40, 40, 200]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    backend.set_blocked(true);
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(backend.count(), 0);
    let blocked = &eng.active_transitions("DP-1")[0];
    assert_eq!(blocked.lifecycle_state, TransitionState::Created);
    assert_eq!(blocked.current_progress, 0.0);
    assert_eq!(blocked.presented_frames, 0);
    advance(&eng, t0, 20, 80, 20, &mut events);
    let blocked = &eng.active_transitions("DP-1")[0];
    assert_eq!(blocked.current_progress, 0.0);
    assert_eq!(blocked.lifecycle_state, TransitionState::Created);
    assert_eq!(backend.count(), 0);
    assert!(!eng.diagnostics().outputs["DP-1"].frame_callback_ready);

    backend.set_blocked(false);
    step_at(&eng, t0, 100, &mut events);
    let started = &eng.active_transitions("DP-1")[0];
    assert_eq!(started.lifecycle_state, TransitionState::Running);
    assert_eq!(started.current_progress, 0.0);
    assert_eq!(started.presented_frames, 1);
    assert_eq!(started.started_at, Some(t0 + Duration::from_millis(100)));
    assert!(
        (started.admission_to_first_submit_ms - 100.0).abs() < 1.0,
        "admission-to-first-submit {}",
        started.admission_to_first_submit_ms
    );
    assert!(
        (started.event_to_first_visible_ms - 100.0).abs() < 1.0,
        "event-to-first-visible {}",
        started.event_to_first_visible_ms
    );

    step_at(&eng, t0, 150, &mut events);
    let mid = &eng.active_transitions("DP-1")[0];
    assert!(
        (mid.current_progress - 0.25).abs() < 0.03,
        "visible progress {}",
        mid.current_progress
    );
    step_at(&eng, t0, 300, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    let completed = events
        .iter()
        .find_map(|e| match e {
            EngineEvent::TransitionCompleted {
                sequence_id,
                started_at,
                completed_at,
                ..
            } if *sequence_id == 1 => Some((*started_at, *completed_at)),
            _ => None,
        })
        .expect("completion event");
    assert_eq!(completed.0, Some(t0 + Duration::from_millis(100)));
    assert_eq!(completed.1, t0 + Duration::from_millis(300));
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 40, 200]);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Production paint-loop ticking (`step_presentations_live`) must timestamp
/// the visible clock with the real clock *after* synchronous build/present
/// work, not with the time captured at the beginning of the step.
#[test]
fn test_k_live_clock_starts_after_slow_presentation_work() {
    let dir = temp_dir("k-live-clock");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [200, 40, 40]);
    png(&b, 32, 24, [40, 40, 200]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [200, 40, 40]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [40, 40, 200]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    backend.set_present_delay_ms(60);
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    let call_at = Instant::now();
    let _ = eng.step_presentations_live();
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    let t = &active[0];
    let started = t.started_at.expect("clock started at first present");
    assert!(
        started.saturating_duration_since(call_at) >= Duration::from_millis(50),
        "clock started too early: {:?} after step start",
        started.saturating_duration_since(call_at)
    );
    assert!(
        t.first_submit_to_present_ms >= 50.0,
        "first-submit-to-present must include the blocking backend call: {}",
        t.first_submit_to_present_ms
    );
    assert!(
        t.event_to_first_visible_ms >= 50.0,
        "event-to-first-visible must include the blocking backend call: {}",
        t.event_to_first_visible_ms
    );
    assert_eq!(t.current_progress, 0.0);
    assert_eq!(t.presented_frames, 1);
    backend.set_present_delay_ms(0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Diagnostics must keep reporting an active transition while its frame is
/// being rendered/presented outside the output lock. Otherwise a status poll
/// sees a false active gap and can mistake the in-flight transition for done.
#[test]
fn test_l_presenting_transition_stays_visible_in_diagnostics() {
    let dir = temp_dir("l-presenting");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [200, 40, 40]);
    png(&b, 32, 24, [40, 40, 200]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [200, 40, 40]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [40, 40, 200]),
        ),
    ]);
    let eng = Arc::new(engine_with(
        &dir,
        backend.clone(),
        null_player(),
        Arc::new(preparer),
    ));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    backend.set_present_delay_ms(80);
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    let in_step = Arc::new(AtomicBool::new(true));
    let in_step_thread = Arc::clone(&in_step);
    let step_engine = Arc::clone(&eng);
    let step = std::thread::spawn(move || {
        let report = step_engine.step_presentations_live();
        in_step_thread.store(false, Ordering::SeqCst);
        report
    });
    let mut seen = false;
    let mut empty_while_stepping = 0usize;
    while in_step.load(Ordering::SeqCst) {
        let active = eng.diagnostics().outputs["DP-1"].active_transitions.clone();
        if !active.is_empty() {
            seen = true;
            assert_eq!(active[0].request_kind, RequestKind::Workspace);
        } else if seen {
            empty_while_stepping += 1;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let _ = step.join().unwrap();
    assert!(
        seen,
        "transition never visible in diagnostics during presentation"
    );
    assert_eq!(
        empty_while_stepping, 0,
        "active transition disappeared from diagnostics while presenting"
    );
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].current_progress, 0.0);
    assert_eq!(active[0].presented_frames, 1);
    backend.set_present_delay_ms(0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn terminal_frame_occluded_before_presentation_releases_after_newer_transition() {
    let dir = temp_dir("terminal-occluded");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    png(&a, 32, 24, [210, 30, 30]);
    png(&b, 32, 24, [30, 210, 30]);
    png(&c, 32, 24, [30, 30, 210]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [210, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 210, 30]),
        ),
        (
            c.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 30, 210]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b), (3, &c)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 100, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(eng.active_transitions("DP-1")[0].presented_frames, 1);
    backend.set_blocked(true);
    step_at(&eng, t0, 100, &mut events);
    let old = &eng.active_transitions("DP-1")[0];
    assert!(old.terminal_frame_rendered);
    assert_eq!(old.current_progress, 1.0);
    assert_eq!(old.presented_frames, 1);

    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 100, Easing::Linear);
    step_at(&eng, t0, 110, &mut events);
    let active = eng.active_transitions("DP-1");
    assert!(
        active.iter().all(|t| t.sequence_id != 1),
        "occluded terminal transition stayed active forever: {active:?}"
    );
    assert_eq!(eng.diagnostics().counters.completed_transitions, 1);
    assert_eq!(eng.diagnostics().counters.released_transitions, 1);

    backend.set_blocked(false);
    step_at(&eng, t0, 120, &mut events);
    step_at(&eng, t0, 220, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 2);
    assert_eq!(diag.counters.completed_transitions, 2);
    assert_eq!(diag.counters.released_transitions, 2);
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.outputs["DP-1"].active_frame_bytes, 0);
    assert_eq!(diag.outputs["DP-1"].active_render_targets, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 210]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_f_mixed_media_retains_resources_and_defers_player_changes() {
    let dir = temp_dir("f-media");
    let backend = Arc::new(RecordingBackend::default());
    let img = dir.join("one.png");
    let gif = dir.join("two.gif");
    let mp4 = dir.join("three.mp4");
    let mp4b = dir.join("four.mp4");
    png(&img, 32, 24, [180, 40, 40]);
    std::fs::write(&gif, b"gif").unwrap();
    std::fs::write(&mp4, b"mp4").unwrap();
    std::fs::write(&mp4b, b"mp4b").unwrap();
    let image_colors = [
        (&img, [180, 40, 40]),
        (&gif, [40, 180, 40]),
        (&mp4, [40, 40, 180]),
        (&mp4b, [200, 150, 30]),
    ];
    let preparer = PrefilledPreparer::with(
        image_colors
            .iter()
            .map(|(p, rgb)| (p.to_string_lossy().into_owned(), decoded(32, 24, *rgb))),
    );
    let player = Arc::new(NullPlayer {
        present: true,
        ..Default::default()
    });
    let eng = engine_with(&dir, backend.clone(), player.clone(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(
        &eng,
        "DP-1",
        &[(1, &img), (2, &gif), (3, &mp4), (4, &img), (5, &mp4b)],
    );
    eng.seed_shown("DP-1", 1, &img.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();

    // Image -> GIF -> Video: final video wins playback once.
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 50, &mut events);
    advance(&eng, t0, 60, 500, 10, &mut events);
    let calls = player.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|(_, p)| p.ends_with("three.mp4"))
            .count(),
        1,
        "final video must start exactly one player: {calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|(_, p)| p.ends_with("two.gif")).count(),
        1,
        "the admitted GIF transition owns one native decoder: {calls:?}"
    );
    assert_eq!(
        eng.diagnostics().outputs["DP-1"].playing_path.as_deref(),
        Some(mp4.to_string_lossy().as_ref())
    );

    // Video -> Image: the player must stay alive while the transition is
    // active, then stop once it completes.
    let stops_before = player.stops.lock().unwrap().len();
    submit_ws(&eng, 3, "DP-1", 4, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 510, &mut events);
    advance(&eng, t0, 520, 650, 10, &mut events);
    assert_eq!(
        player.stops.lock().unwrap().len(),
        stops_before,
        "player was stopped while the outgoing video transition was active"
    );
    advance(&eng, t0, 660, 800, 10, &mut events);
    assert!(
        player.stops.lock().unwrap().len() > stops_before,
        "player must stop after the still transition completes"
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [180, 40, 40]);

    // Image -> GIF final: one player for the GIF.
    submit_ws(&eng, 4, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 810, &mut events);
    advance(&eng, t0, 820, 1100, 10, &mut events);
    let calls = player.calls.lock().unwrap().clone();
    assert_eq!(
        calls.iter().filter(|(_, p)| p.ends_with("two.gif")).count(),
        2,
        "a later GIF assignment restarts its decoder after release: {calls:?}"
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 180, 40]);

    // Consecutive videos: the final video owns the player; no orphan/restart.
    submit_ws(&eng, 5, "DP-1", 3, Effect::Slide, 120, Easing::Linear);
    step_at(&eng, t0, 1110, &mut events);
    submit_ws(&eng, 6, "DP-1", 5, Effect::Slide, 120, Easing::Linear);
    step_at(&eng, t0, 1140, &mut events);
    advance(&eng, t0, 1150, 1400, 10, &mut events);
    let calls = player.calls.lock().unwrap().clone();
    assert_eq!(
        calls
            .iter()
            .filter(|(_, p)| p.ends_with("four.mp4"))
            .count(),
        1
    );
    assert_eq!(
        eng.diagnostics().outputs["DP-1"].playing_path.as_deref(),
        Some(mp4b.to_string_lossy().as_ref())
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [200, 150, 30]);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_g_multi_monitor_concurrency_and_isolation() {
    let dir = temp_dir("g-multi");
    let backend = Arc::new(RecordingBackend::default());
    let monitors = [
        ("DP-1", 40u32, 30u32),
        ("HDMI-A-1", 32u32, 24u32),
        ("DP-2", 20u32, 16u32),
    ];
    let mut images = Vec::new();
    let mut paths = HashMap::new();
    for (monitor, w, h) in monitors {
        for ws in 1..=3i32 {
            let rgb = [
                ((ws * 50) as u8).wrapping_add(monitor.len() as u8),
                180,
                40 * ws as u8,
            ];
            let p = dir.join(format!("{monitor}-{ws}.png"));
            png(&p, w, h, rgb);
            images.push((p.to_string_lossy().into_owned(), decoded(w, h, rgb)));
            paths.insert((monitor, ws), p);
        }
    }
    let preparer = PrefilledPreparer::with(images);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    for (monitor, w, h) in monitors {
        eng.set_output_size(monitor, w, h);
        let entries: Vec<(i32, &Path)> = (1..=3)
            .map(|ws| (ws, paths.get(&(monitor, ws)).unwrap().as_path()))
            .collect();
        assign(&eng, monitor, &entries);
        eng.seed_shown(monitor, 1, &paths[&(monitor, 1)].to_string_lossy());
    }
    let t0 = Instant::now();
    let mut events = Vec::new();
    let mut seq = 0u64;
    for round in 0..3u64 {
        for (mi, (monitor, _, _)) in monitors.iter().enumerate() {
            seq += 1;
            let ws = if round % 2 == 0 { 2 } else { 3 };
            submit_ws(&eng, seq, monitor, ws, Effect::Slide, 300, Easing::Linear);
            step_at(&eng, t0, round * 30 + mi as u64 * 5, &mut events);
            if round > 0 {
                advance(&eng, t0, (round - 1) * 30 + 10, round * 30, 10, &mut events);
            }
        }
    }
    assert_eq!(eng.active_transitions("DP-1").len(), 3);
    assert_eq!(eng.active_transitions("HDMI-A-1").len(), 3);
    assert_eq!(eng.active_transitions("DP-2").len(), 3);
    advance(&eng, t0, 100, 700, 10, &mut events);
    for (monitor, w, h) in monitors {
        let last = backend.last(monitor).unwrap();
        assert_eq!((last.width, last.height), (w, h));
        assert!(eng.active_transitions(monitor).is_empty());
        let expected = &paths[&(monitor, 2)];
        let decoded_expected = decode::load(&expected.to_string_lossy()).unwrap();
        assert_eq!(&last.pixels[0..4], &decoded_expected.rgba[0..4]);
    }
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    // Frames never crossed outputs.
    for frame in backend.frames.lock().unwrap().iter() {
        let expected_monitor = monitors
            .iter()
            .find(|(_, w, h)| *w == frame.width && *h == frame.height)
            .map(|(m, _, _)| *m);
        assert!(expected_monitor.is_some());
        assert_eq!(Some(frame.monitor.as_str()), expected_monitor);
    }
    // Removing an output drops its state without disturbing the others.
    eng.retain_monitors(&["DP-1".into(), "DP-2".into()]);
    assert!(eng.get_output_handle("HDMI-A-1").is_none());
    assert!(eng.get_output_handle("DP-1").is_some());
    assert_eq!(eng.active_transitions("DP-1").len(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_h_stress_keeps_lifecycle_bounded_and_final_correct() {
    let dir = temp_dir("h-stress");
    let backend = Arc::new(RecordingBackend::default());
    backend.set_backpressure_every(37);
    let monitors = [("DP-1", 32u32, 24u32), ("HDMI-A-1", 32u32, 24u32)];
    let mut images = Vec::new();
    let mut paths: HashMap<(String, i32), PathBuf> = HashMap::new();
    for (monitor, w, h) in monitors {
        for ws in 1..=8i32 {
            let rgb = [(ws * 27) as u8, (monitor.len() * 20) as u8, (ws * 17) as u8];
            let p = dir.join(format!("{monitor}-{ws}.png"));
            png(&p, w, h, rgb);
            images.push((p.to_string_lossy().into_owned(), decoded(w, h, rgb)));
            paths.insert((monitor.to_string(), ws), p);
        }
    }
    let preparer = PrefilledPreparer::with(images);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    for (monitor, w, h) in monitors {
        eng.set_output_size(monitor, w, h);
        let entries: Vec<(i32, &Path)> = (1..=8)
            .map(|ws| (ws, paths[&(monitor.to_string(), ws)].as_path()))
            .collect();
        assign(&eng, monitor, &entries);
        eng.seed_shown(
            monitor,
            1,
            &paths[&(monitor.to_string(), 1)].to_string_lossy(),
        );
    }
    let t0 = Instant::now();
    let mut events = Vec::new();
    let mut seq = 0u64;
    let mut last_ws = HashMap::from([("DP-1".to_string(), 1i32), ("HDMI-A-1".to_string(), 1i32)]);
    // Simulate a long random-looking deterministic sequence across two outputs.
    let effects = [
        Effect::Slide,
        Effect::Fade,
        Effect::Wipe,
        Effect::Circle,
        Effect::Zoom,
        Effect::Blur,
    ];
    for step_index in 0..360u64 {
        let monitor = monitors[(step_index as usize) % monitors.len()].0;
        let current = last_ws[monitor];
        let ws = ((current + 1 + (step_index as i32 % 3)) % 8) + 1;
        if ws == current {
            continue;
        }
        seq += 1;
        let effect = effects[(step_index as usize) % effects.len()];
        let duration = 150 + (step_index % 4) * 50;
        let at = step_index * 8;
        submit_ws(&eng, seq, monitor, ws, effect, duration, Easing::Linear);
        step_at(&eng, t0, at, &mut events);
        last_ws.insert(monitor.to_string(), ws);
        if step_index % 4 == 0 && step_index > 0 {
            advance(&eng, t0, at - 2, at - 2, 1, &mut events);
        }
    }
    advance(&eng, t0, 360 * 8 + 10, 360 * 8 + 2000, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(
        diag.counters.started_transitions,
        diag.counters.completed_transitions + diag.counters.discarded_transitions
    );
    assert_eq!(
        diag.counters.released_transitions,
        diag.counters.completed_transitions + diag.counters.discarded_transitions
    );
    assert!(diag.counters.max_concurrent_transitions <= MAX_ACTIVE_TRANSITIONS);
    assert!(diag.counters.discarded_transitions > 0);
    assert!(diag.counters.backpressure_retries > 0);
    assert!(diag
        .outputs
        .values()
        .all(|o| o.active_transitions.is_empty()));
    assert!(diag.outputs.values().all(|o| o.pending_transitions == 0));
    for (monitor, _, _) in monitors {
        let ws = last_ws[monitor];
        let expected = decode::load(&paths[&(monitor.to_string(), ws)].to_string_lossy()).unwrap();
        let last = backend.last(monitor).unwrap();
        assert_eq!(&last.pixels[0..4], &expected.rgba[0..4]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn global_cap_discards_oldest_active_across_multiple_outputs() {
    let dir = temp_dir("global-cap-multi");
    let backend = Arc::new(RecordingBackend::default());
    let mut images = Vec::new();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for ws in 1..=8i32 {
        let rgb = [20 + ws as u8 * 15, 220 - ws as u8 * 20, 100];
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 16, 12, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(16, 12, rgb)));
        entries.push((ws, p.clone()));
        files.push(p);
    }
    let eng = engine_with(
        &dir,
        backend.clone(),
        null_player(),
        Arc::new(PrefilledPreparer::with(images)),
    );
    for monitor in ["DP-1", "DP-2"] {
        eng.set_output_size(monitor, 16, 12);
        assign(&eng, monitor, &entries);
        eng.seed_shown(monitor, 1, &files[0].to_string_lossy());
    }
    let t0 = Instant::now();
    let mut events = Vec::new();
    let mut seq = 0u64;
    for step in 0..7i32 {
        let ws = step + 2;
        for monitor in ["DP-1", "DP-2"] {
            seq += 1;
            submit_ws(&eng, seq, monitor, ws, Effect::Slide, 500, Easing::Linear);
        }
    }
    step_at(&eng, t0, 0, &mut events);
    let diag = eng.diagnostics();
    let active: usize = diag
        .outputs
        .values()
        .map(|o| o.active_transitions.len())
        .sum();
    assert_eq!(active, MAX_ACTIVE_TRANSITIONS);
    assert_eq!(
        diag.counters.max_concurrent_transitions,
        MAX_ACTIVE_TRANSITIONS
    );
    assert_eq!(diag.counters.started_transitions, 14);
    assert_eq!(diag.counters.discarded_transitions, 4);
    assert_eq!(diag.counters.released_transitions, 4);
    assert_eq!(diag.counters.completed_transitions, 0);
    assert!(diag.outputs.values().all(|o| o.pending_transitions == 0));
    for seq in 1..=4 {
        assert_eq!(
            eng.request_result(seq).unwrap().state,
            RequestState::Discarded
        );
    }
    advance(&eng, t0, 10, 700, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.completed_transitions, 10);
    assert_eq!(diag.counters.discarded_transitions, 4);
    assert_eq!(diag.counters.released_transitions, 14);
    assert_eq!(
        diag.counters.started_transitions,
        diag.counters.completed_transitions + diag.counters.discarded_transitions
    );
    assert!(diag
        .outputs
        .values()
        .all(|o| o.active_transitions.is_empty()));
    let last_rgb = [20 + 8 * 15, 220 - 8 * 20, 100];
    assert_eq!(final_rgb(&backend, "DP-1"), last_rgb);
    assert_eq!(final_rgb(&backend, "DP-2"), last_rgb);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Runtime duration/easing/effect changes apply to future transitions only;
/// an already-running transition keeps its sealed duration, curve and pixels.
#[test]
fn test_j_runtime_animation_change_does_not_reset_active_transitions() {
    let dir = temp_dir("j-runtime-animation");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    png(&a, 48, 32, [220, 30, 30]);
    png(&b, 48, 32, [30, 220, 30]);
    png(&c, 48, 32, [30, 30, 220]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(48, 32, [220, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(48, 32, [30, 220, 30]),
        ),
        (
            c.to_string_lossy().into_owned(),
            decoded(48, 32, [30, 30, 220]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 48, 32);
    assign(&eng, "DP-1", &[(1, &a), (2, &b), (3, &c)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    eng.set_effect(Effect::Slide);
    eng.set_transition_ms(300);
    eng.set_easing(Easing::Linear);
    assert_eq!(eng.transition_ms(), 300);
    assert_eq!(eng.easing(), Easing::Linear);
    assert_eq!(eng.effect(), Effect::Slide);

    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 300, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 20, 100, 10, &mut events);
    let before = eng.active_transitions("DP-1");
    assert_eq!(before.len(), 1);
    assert!((before[0].current_progress - 0.333).abs() < 0.03);
    assert_eq!(before[0].duration_ms, 300);
    assert_eq!(before[0].easing, "linear");
    assert_eq!(before[0].effect, "slide");

    // Change every default while the old transition is mid-flight.
    eng.set_transition_ms(1000);
    eng.set_easing(Easing::EaseIn);
    eng.set_effect(Effect::Circle);
    assert_eq!(eng.transition_ms(), 1000);
    assert_eq!(eng.easing(), Easing::EaseIn);
    assert_eq!(eng.effect(), Effect::Circle);

    advance(&eng, t0, 110, 180, 10, &mut events);
    let mid = eng.active_transitions("DP-1");
    assert_eq!(mid.len(), 1);
    assert_eq!(mid[0].sequence_id, before[0].sequence_id);
    assert_eq!(mid[0].duration_ms, 300, "active duration was changed");
    assert_eq!(mid[0].easing, "linear", "active easing was changed");
    assert_eq!(mid[0].effect, "slide", "active effect was changed");
    assert!((mid[0].current_progress - 0.6).abs() < 0.03);

    advance(&eng, t0, 190, 320, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 220, 30]);

    // A transition submitted after the change uses the new defaults.
    submit_ws(&eng, 2, "DP-1", 3, Effect::Circle, 1000, Easing::EaseIn);
    step_at(&eng, t0, 330, &mut events);
    let after = eng.active_transitions("DP-1");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].duration_ms, 1000);
    assert_eq!(after[0].effect, "circle");
    assert_eq!(after[0].easing, "ease-in");
    advance(&eng, t0, 340, 830, 10, &mut events);
    assert_eq!(eng.active_transitions("DP-1").len(), 1);
    advance(&eng, t0, 840, 1340, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 220]);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

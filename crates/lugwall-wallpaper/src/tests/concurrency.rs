use super::*;

#[test]
fn latest_wins_4_to_3_to_4_discards_first_and_ends_on_4() {
    let dir = temp_dir("latest-4-3-4");
    let a = dir.join("ws4.png");
    let b = dir.join("ws3.png");
    let c = dir.join("ws2.png");
    png(&a, 32, 24, [220, 30, 30]);
    png(&b, 32, 24, [30, 220, 30]);
    png(&c, 32, 24, [30, 30, 220]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [220, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 220, 30]),
        ),
        (
            c.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 30, 220]),
        ),
    ]);
    let backend = Arc::new(RecordingBackend::default());
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(2, &c), (3, &b), (4, &a)]);
    eng.seed_shown("DP-1", 2, &c.to_string_lossy());

    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 10, 60, 10, &mut events);
    let before = &eng.active_transitions("DP-1")[0];
    assert!(before.current_progress > 0.2);

    submit_ws(&eng, 2, "DP-1", 4, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 80, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1, "only latest transition remains active");
    assert_eq!(active[0].sequence_id, 2);
    assert_eq!(active[0].source_workspace.as_deref(), Some("3"));
    assert_eq!(active[0].destination_workspace.as_deref(), Some("4"));
    assert_eq!(
        eng.request_result(1).unwrap().state,
        RequestState::Discarded
    );
    assert_eq!(eng.diagnostics().counters.discarded_transitions, 1);

    advance(&eng, t0, 90, 400, 10, &mut events);
    let diag = eng.diagnostics();
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(diag.counters.started_transitions, 2);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.discarded_transitions, 1);
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.released_transitions, 2);
    assert_eq!(final_rgb(&backend, "DP-1"), [220, 30, 30]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rapid_traversal_keeps_one_active_and_finishes_on_last_workspace() {
    let dir = temp_dir("latest-rapid");
    let backend = Arc::new(RecordingBackend::default());
    let mut entries = Vec::new();
    let mut images = Vec::new();
    let mut files = Vec::new();
    for ws in 1..=7i32 {
        let rgb = [20 + ws as u8 * 20, 200 - ws as u8 * 15, 100 + ws as u8 * 5];
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 32, 24, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(32, 24, rgb)));
        entries.push((ws, p.clone()));
        files.push(p);
    }
    let eng = engine_with(
        &dir,
        backend.clone(),
        null_player(),
        Arc::new(PrefilledPreparer::with(images)),
    );
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &entries);
    eng.seed_shown("DP-1", 1, &files[0].to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    for (index, ws) in (2..=7).enumerate() {
        submit_ws(
            &eng,
            (index + 1) as u64,
            "DP-1",
            ws,
            Effect::Slide,
            500,
            Easing::Linear,
        );
        step_at(&eng, t0, index as u64 * 40, &mut events);
        assert_eq!(eng.active_transitions("DP-1").len(), 1);
    }
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 6);
    assert_eq!(diag.counters.discarded_transitions, 5);
    assert_eq!(diag.counters.completed_transitions, 0);
    assert_eq!(diag.counters.released_transitions, 5);
    assert_eq!(diag.counters.max_concurrent_transitions, 1);
    let active = &diag.outputs["DP-1"].active_transitions[0];
    assert_eq!(active.sequence_id, 6);
    assert_eq!(active.destination_workspace.as_deref(), Some("7"));

    advance(&eng, t0, 210, 900, 10, &mut events);
    let diag = eng.diagnostics();
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, 6);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.discarded_transitions, 5);
    assert_eq!(diag.counters.released_transitions, 6);
    assert_eq!(
        diag.counters.started_transitions,
        diag.counters.completed_transitions + diag.counters.discarded_transitions
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [160, 95, 135]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn outputs_have_independent_transitions_and_switches() {
    let dir = temp_dir("outputs-isolated");
    let backend = Arc::new(RecordingBackend::default());
    let mut images = Vec::new();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for (ws, rgb) in [(1, [220, 30, 30]), (2, [30, 30, 220]), (3, [30, 220, 30])] {
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 32, 24, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(32, 24, rgb)));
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
        eng.set_output_size(monitor, 32, 24);
        assign(&eng, monitor, &entries);
        eng.seed_shown(monitor, 1, &files[0].to_string_lossy());
    }
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    submit_ws(&eng, 2, "DP-2", 2, Effect::Slide, 500, Easing::Linear);
    step_at(&eng, t0, 100, &mut events);
    assert_eq!(eng.active_transitions("DP-2")[0].current_progress, 0.0);
    assert!(eng.active_transitions("DP-1")[0].current_progress > 0.4);

    advance(&eng, t0, 110, 250, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    let dp2 = eng.active_transitions("DP-2");
    assert_eq!(dp2.len(), 1);
    assert!((dp2[0].current_progress - 0.3).abs() < 0.03);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 220]);

    // Switching DP-1 again must not disturb DP-2's in-flight transition.
    submit_ws(&eng, 3, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 260, &mut events);
    let dp2_before = eng.active_transitions("DP-2")[0].sequence_id;
    assert_eq!(dp2_before, 2);
    advance(&eng, t0, 270, 700, 10, &mut events);
    assert!(eng.active_transitions("DP-2").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 220, 30]);
    assert_eq!(final_rgb(&backend, "DP-2"), [30, 30, 220]);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, 3);
    assert_eq!(diag.counters.completed_transitions, 3);
    assert_eq!(diag.counters.discarded_transitions, 0);
    assert_eq!(diag.counters.released_transitions, 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn latest_request_wins_over_other_outputs_discarded_only_on_its_output() {
    let dir = temp_dir("outputs-prep");
    let backend = Arc::new(RecordingBackend::default());
    let mut images = Vec::new();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for (ws, rgb) in [(1, [180, 40, 40]), (2, [40, 180, 40]), (3, [40, 40, 180])] {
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
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 400, Easing::Linear);
    submit_ws(&eng, 2, "DP-2", 2, Effect::Slide, 400, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 10, 100, 10, &mut events);
    let dp2_progress = eng.active_transitions("DP-2")[0].current_progress;
    assert!(dp2_progress > 0.15);

    // A newer request on DP-1 discards only DP-1's active transition.
    submit_ws(&eng, 3, "DP-1", 3, Effect::Slide, 400, Easing::Linear);
    step_at(&eng, t0, 100, &mut events);
    assert_eq!(
        eng.request_result(1).unwrap().state,
        RequestState::Discarded
    );
    assert_eq!(eng.request_result(2).unwrap().state, RequestState::Prepared);
    assert_eq!(eng.active_transitions("DP-1")[0].sequence_id, 3);
    assert_eq!(eng.active_transitions("DP-2")[0].sequence_id, 2);
    advance(&eng, t0, 110, 700, 10, &mut events);
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 40, 180]);
    assert_eq!(final_rgb(&backend, "DP-2"), [40, 180, 40]);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 3);
    assert_eq!(diag.counters.completed_transitions, 2);
    assert_eq!(diag.counters.discarded_transitions, 1);
    assert_eq!(diag.counters.released_transitions, 3);
    assert_eq!(diag.counters.max_concurrent_transitions, 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn older_blocked_preparation_does_not_block_latest_request() {
    let dir = temp_dir("blocked-prep");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [200, 30, 30]);
    png(&b, 32, 24, [30, 30, 200]);
    let gate = Arc::new(Gate::new());
    let gate_path = a.to_string_lossy().into_owned();
    let preparer = GatedPreparer {
        images: Arc::new(HashMap::from([
            (gate_path.clone(), decoded(32, 24, [200, 30, 30])),
            (
                b.to_string_lossy().into_owned(),
                decoded(32, 24, [30, 30, 200]),
            ),
        ])),
        gates: HashMap::from([(gate_path, Arc::clone(&gate))]),
    };
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    eng.set_effect(Effect::Slide);
    let first = eng
        .submit_set(
            "DP-1",
            Some("1"),
            &a.to_string_lossy(),
            Effect::Slide,
            200,
            Easing::Linear,
            RequestKind::Workspace,
            false,
        )
        .unwrap();
    gate.wait_started();
    let second = eng
        .submit_set(
            "DP-1",
            Some("2"),
            &b.to_string_lossy(),
            Effect::Slide,
            200,
            Easing::Linear,
            RequestKind::Workspace,
            false,
        )
        .unwrap();
    wait_prepared(&eng, "DP-1", second);
    let t0 = Instant::now();
    let mut events = Vec::new();
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(
        eng.request_result(first).unwrap().state,
        RequestState::Discarded
    );
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].sequence_id, second);
    gate.release();
    std::thread::sleep(Duration::from_millis(20));
    step_at(&eng, t0, 50, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].sequence_id, second);
    advance(&eng, t0, 60, 300, 10, &mut events);
    assert_eq!(eng.diagnostics().counters.started_transitions, 1);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 1);
    assert_eq!(eng.diagnostics().counters.discarded_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn presentation_backpressure_does_not_shorten_visible_animation() {
    let dir = temp_dir("backpressure");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [210, 30, 30]);
    png(&b, 32, 24, [30, 210, 30]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [210, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 210, 30]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    backend.set_backpressure_every(1);
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 20, 220, 20, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].current_progress, 0.0);
    assert_eq!(active[0].presented_frames, 0);
    assert!(eng.diagnostics().counters.backpressure_retries > 0);
    backend.set_backpressure_every(0);
    step_at(&eng, t0, 230, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active[0].current_progress, 0.0);
    assert_eq!(active[0].presented_frames, 1);
    advance(&eng, t0, 240, 430, 10, &mut events);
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
    assert_eq!(completed.0, Some(t0 + Duration::from_millis(230)));
    assert_eq!(completed.1, t0 + Duration::from_millis(430));
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 210, 30]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preparation_delay_does_not_shorten_visible_animation() {
    let dir = temp_dir("prep-delay");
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
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 100, 300, 100, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(backend.count(), 0);
    gate.release();
    wait_prepared(&eng, "DP-1", 1);
    step_at(&eng, t0, 500, &mut events);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].current_progress, 0.0);
    assert_eq!(active[0].presented_frames, 1);
    assert_eq!(active[0].started_at, Some(t0 + Duration::from_millis(500)));
    advance(&eng, t0, 550, 650, 100, &mut events);
    let mid = eng.active_transitions("DP-1");
    assert!((mid[0].current_progress - 0.75).abs() < 0.03);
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
fn delayed_first_presentation_waits_for_backend() {
    let dir = temp_dir("present-delay");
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
    advance(&eng, t0, 20, 80, 20, &mut events);
    let blocked = &eng.active_transitions("DP-1")[0];
    assert_eq!(blocked.current_progress, 0.0);
    assert_eq!(blocked.presented_frames, 0);
    assert!(!eng.diagnostics().outputs["DP-1"].frame_callback_ready);
    backend.set_blocked(false);
    step_at(&eng, t0, 100, &mut events);
    let started = &eng.active_transitions("DP-1")[0];
    assert_eq!(started.current_progress, 0.0);
    assert_eq!(started.presented_frames, 1);
    assert_eq!(started.started_at, Some(t0 + Duration::from_millis(100)));
    step_at(&eng, t0, 150, &mut events);
    let mid = &eng.active_transitions("DP-1")[0];
    assert!((mid.current_progress - 0.25).abs() < 0.03);
    step_at(&eng, t0, 300, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 40, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_clock_starts_after_slow_presentation_work() {
    let dir = temp_dir("live-clock");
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
        "clock started too early: {:?}",
        started.saturating_duration_since(call_at)
    );
    assert!(t.first_submit_to_present_ms >= 50.0);
    assert_eq!(t.current_progress, 0.0);
    assert_eq!(t.presented_frames, 1);
    backend.set_present_delay_ms(0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn presenting_transition_stays_visible_in_diagnostics() {
    let dir = temp_dir("presenting");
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
    assert!(seen);
    assert_eq!(empty_while_stepping, 0);
    let active = eng.active_transitions("DP-1");
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].presented_frames, 1);
    backend.set_present_delay_ms(0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn latest_wins_does_not_resurrect_transition_during_slow_presentation() {
    let dir = temp_dir("present-race");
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
    let eng = Arc::new(engine_with(
        &dir,
        backend.clone(),
        null_player(),
        Arc::new(preparer),
    ));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b), (3, &c)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 150, Easing::Linear);
    backend.set_present_delay_ms(80);
    let step_engine = Arc::clone(&eng);
    let t0 = Instant::now();
    let step = std::thread::spawn(move || step_engine.step_presentations(t0));
    // Wait until the first transition is removed for presentation.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !eng.diagnostics().outputs["DP-1"]
            .active_transitions
            .is_empty()
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 150, Easing::Linear);
    let report = step.join().unwrap();
    let mut events = report.events;
    // The superseded transition must not be reinserted or completed.
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(
        eng.request_result(1).unwrap().state,
        RequestState::Discarded
    );
    step_at(&eng, t0, 100, &mut events);
    assert_eq!(eng.active_transitions("DP-1").len(), 1);
    assert_eq!(eng.active_transitions("DP-1")[0].sequence_id, 2);
    advance(&eng, t0, 110, 320, 10, &mut events);
    let diag = eng.diagnostics();
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(diag.counters.started_transitions, 2);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.discarded_transitions, 1);
    assert_eq!(diag.counters.released_transitions, 2);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 210]);
    backend.set_present_delay_ms(0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn runtime_animation_change_does_not_modify_active_transition() {
    let dir = temp_dir("runtime-animation");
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
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 300, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 20, 100, 10, &mut events);
    let before = eng.active_transitions("DP-1");
    assert_eq!(before.len(), 1);
    assert!((before[0].current_progress - 0.333).abs() < 0.03);

    eng.set_transition_ms(1000);
    eng.set_easing(Easing::EaseIn);
    eng.set_effect(Effect::Circle);
    advance(&eng, t0, 110, 180, 10, &mut events);
    let mid = eng.active_transitions("DP-1");
    assert_eq!(mid[0].sequence_id, before[0].sequence_id);
    assert_eq!(mid[0].duration_ms, 300);
    assert_eq!(mid[0].easing, "linear");
    assert_eq!(mid[0].effect, "slide");
    assert!((mid[0].current_progress - 0.6).abs() < 0.03);
    advance(&eng, t0, 190, 320, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());

    submit_ws(&eng, 2, "DP-1", 3, Effect::Circle, 1000, Easing::EaseIn);
    step_at(&eng, t0, 330, &mut events);
    let after = eng.active_transitions("DP-1");
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].duration_ms, 1000);
    assert_eq!(after[0].effect, "circle");
    assert_eq!(after[0].easing, "ease-in");
    advance(&eng, t0, 340, 1340, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 220]);
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mixed_media_latest_wins_static_dynamic_and_decoder_release() {
    let dir = temp_dir("mixed-media");
    let backend = Arc::new(RecordingBackend::default());
    let still = dir.join("one.png");
    let gif = dir.join("two.gif");
    let video = dir.join("three.mp4");
    let video2 = dir.join("four.mp4");
    png(&still, 32, 24, [180, 40, 40]);
    std::fs::write(&gif, b"gif").unwrap();
    std::fs::write(&video, b"mp4").unwrap();
    std::fs::write(&video2, b"mp4").unwrap();
    let preparer = PrefilledPreparer::with([
        (
            still.to_string_lossy().into_owned(),
            decoded(32, 24, [180, 40, 40]),
        ),
        (
            gif.to_string_lossy().into_owned(),
            decoded(32, 24, [40, 180, 40]),
        ),
        (
            video.to_string_lossy().into_owned(),
            decoded(32, 24, [40, 40, 180]),
        ),
        (
            video2.to_string_lossy().into_owned(),
            decoded(32, 24, [200, 150, 30]),
        ),
    ]);
    let player = Arc::new(NullPlayer {
        present: true,
        ..Default::default()
    });
    let eng = engine_with(&dir, backend.clone(), player.clone(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(
        &eng,
        "DP-1",
        &[(1, &still), (2, &gif), (3, &video), (4, &video2)],
    );
    eng.seed_shown("DP-1", 1, &still.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();

    // Static -> dynamic.
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 150, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(eng.active_transitions("DP-1").len(), 1);
    assert!(eng.diagnostics().outputs["DP-1"]
        .playback_paths
        .iter()
        .any(|p| p.ends_with("two.gif")));
    advance(&eng, t0, 10, 220, 10, &mut events);
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 180, 40]);
    assert_eq!(
        eng.diagnostics().outputs["DP-1"].playing_path.as_deref(),
        Some(gif.to_string_lossy().as_ref())
    );

    // Dynamic -> dynamic.
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 150, Easing::Linear);
    step_at(&eng, t0, 250, &mut events);
    let paths = &eng.diagnostics().outputs["DP-1"].playback_paths;
    assert!(paths.iter().any(|p| p.ends_with("two.gif")));
    assert!(paths.iter().any(|p| p.ends_with("three.mp4")));
    advance(&eng, t0, 260, 450, 10, &mut events);
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 40, 180]);
    assert_eq!(
        eng.diagnostics().outputs["DP-1"].playing_path.as_deref(),
        Some(video.to_string_lossy().as_ref())
    );

    // Dynamic -> static releases the decoder.
    submit_ws(&eng, 3, "DP-1", 1, Effect::Slide, 150, Easing::Linear);
    step_at(&eng, t0, 480, &mut events);
    assert!(eng.diagnostics().outputs["DP-1"]
        .playback_paths
        .iter()
        .any(|p| p.ends_with("three.mp4")));
    advance(&eng, t0, 490, 680, 10, &mut events);
    assert!(eng.diagnostics().outputs["DP-1"].playback_paths.is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [180, 40, 40]);

    // Dynamic -> dynamic superseded by another dynamic request: only the
    // latest transition completes, and the old decoder is released.
    submit_ws(&eng, 4, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 700, &mut events);
    submit_ws(&eng, 5, "DP-1", 4, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 720, &mut events);
    assert_eq!(
        eng.request_result(4).unwrap().state,
        RequestState::Discarded
    );
    assert_eq!(
        eng.diagnostics().outputs["DP-1"]
            .active_transitions
            .iter()
            .map(|t| t.sequence_id)
            .collect::<Vec<_>>(),
        vec![5]
    );
    advance(&eng, t0, 730, 980, 10, &mut events);
    let diag = eng.diagnostics();
    assert!(diag.outputs["DP-1"].active_transitions.is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [200, 150, 30]);
    assert_eq!(
        diag.outputs["DP-1"].playing_path.as_deref(),
        Some(video2.to_string_lossy().as_ref())
    );
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, 5);
    assert_eq!(diag.counters.completed_transitions, 4);
    assert_eq!(diag.counters.discarded_transitions, 1);
    assert_eq!(diag.counters.released_transitions, 5);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stress_on_multiple_outputs_keeps_one_active_each_and_final_correct() {
    let dir = temp_dir("stress");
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
    let effects = [
        Effect::Slide,
        Effect::Fade,
        Effect::Wipe,
        Effect::Circle,
        Effect::Zoom,
        Effect::Blur,
    ];
    for step_index in 0..180u64 {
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
        for (name, _, _) in monitors {
            assert!(eng.active_transitions(name).len() <= 1);
        }
    }
    advance(&eng, t0, 180 * 8 + 10, 180 * 8 + 2000, 10, &mut events);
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
    assert_eq!(diag.counters.max_concurrent_transitions, 2);
    assert!(diag.counters.discarded_transitions > 0);
    assert!(diag.counters.backpressure_retries > 0);
    assert!(diag
        .outputs
        .values()
        .all(|o| o.active_transitions.is_empty() && o.pending_transitions == 0));
    for (monitor, _, _) in monitors {
        let ws = last_ws[monitor];
        let expected = decode::load(&paths[&(monitor.to_string(), ws)].to_string_lossy()).unwrap();
        let last = backend.last(monitor).unwrap();
        assert_eq!(&last.pixels[0..4], &expected.rgba[0..4]);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

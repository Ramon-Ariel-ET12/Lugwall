use super::*;

// ---------------------------------------------------------------------------
// Additional lifecycle, resource, failure and regression coverage
// ---------------------------------------------------------------------------

#[test]
fn preparation_failure_is_explicit_and_never_reassociates_another_workspace() {
    let dir = temp_dir("prep-fail");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    png(&a, 20, 16, [200, 30, 30]);
    png(&b, 20, 16, [30, 30, 200]);
    png(&c, 20, 16, [30, 200, 30]);
    // The fake preparer intentionally has no image for c.png: preparation of
    // the third workspace fails while its assignment/header is still valid.
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(20, 16, [200, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(20, 16, [30, 30, 200]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 20, 16);
    assign(&eng, "DP-1", &[(1, &a), (2, &b), (3, &c)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 10, 300, 10, &mut events);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 200]);
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 310, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 1);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.failed_requests, 1);
    assert_eq!(diag.counters.discarded_transitions, 0);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 200]);
    let failed: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::RequestFailed {
                sequence_id, path, ..
            } if *sequence_id == 2 => Some(path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(failed, vec![c.to_string_lossy().into_owned()]);
    assert_eq!(eng.request_result(2).unwrap().state, RequestState::Failed);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn active_transition_retains_frames_when_cache_and_files_are_removed() {
    let dir = temp_dir("retain");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [220, 30, 30]);
    png(&b, 32, 24, [30, 30, 220]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(32, 24, [220, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(32, 24, [30, 30, 220]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    // Remove the source files while the transition is still active: the
    // admitted transition already owns its frames.
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    advance(&eng, t0, 10, 300, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 220]);
    let diag = eng.diagnostics();
    assert_eq!(diag.outputs["DP-1"].active_frame_bytes, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn frame_ready_gating_preserves_time_progress_and_resumes() {
    let dir = temp_dir("frame-ready");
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
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 200, Easing::Linear);
    backend.set_blocked(true);
    step_at(&eng, t0, 0, &mut events);
    let before = backend.count();
    advance(&eng, t0, 20, 180, 20, &mut events);
    assert_eq!(backend.count(), before, "blocked output must not present");
    let blocked = &eng.active_transitions("DP-1")[0];
    assert_eq!(
        blocked.current_progress, 0.0,
        "waiting for the first frame callback must not shorten the animation"
    );
    assert_eq!(blocked.lifecycle_state, TransitionState::Created);
    assert!(!eng.diagnostics().outputs["DP-1"].frame_callback_ready);
    backend.set_blocked(false);
    step_at(&eng, t0, 200, &mut events);
    let started = &eng.active_transitions("DP-1")[0];
    assert_eq!(started.current_progress, 0.0);
    assert_eq!(started.lifecycle_state, TransitionState::Running);
    assert_eq!(started.presented_frames, 1);
    // Once started, an unavailable callback does not reset the clock; frames
    // catch up with current time when the surface becomes ready again.
    backend.set_blocked(true);
    advance(&eng, t0, 220, 380, 20, &mut events);
    let progress = eng.active_transitions("DP-1")[0].current_progress;
    assert!((progress - 0.9).abs() < 0.03, "progress {progress}");
    backend.set_blocked(false);
    advance(&eng, t0, 400, 460, 20, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [40, 40, 200]);
    assert!(eng.diagnostics().outputs["DP-1"].frame_callback_ready);
    let _ = std::fs::remove_dir_all(&dir);
}

struct FailFinalBackend {
    inner: RecordingBackend,
    calls: AtomicUsize,
    fail_call: usize,
}

impl SurfaceBackend for FailFinalBackend {
    fn name(&self) -> &'static str {
        "fail-final"
    }
    fn available(&self) -> bool {
        true
    }
    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        self.inner.show(monitor, frame, width, height);
    }
    fn present_frame(
        &self,
        monitor: &str,
        frame: &Frame,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.fail_call {
            return Err(RenderError::Backpressure(
                "scripted final backpressure".into(),
            ));
        }
        self.inner.present_frame(monitor, frame, width, height)
    }
}

#[test]
fn final_frame_backpressure_is_retried_and_completes() {
    let dir = temp_dir("final-bp");
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [210, 30, 30]);
    png(&b, 32, 24, [30, 210, 30]);
    let backend = Arc::new(FailFinalBackend {
        inner: RecordingBackend::default(),
        calls: AtomicUsize::new(0),
        fail_call: 3, // initial frame, intermediate frame, then the final frame
    });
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
    let info = GraphicsInfo::cpu("cpu", backend.name(), "headless");
    let eng = Engine::open_with_graphics_and_preparer(
        &dir,
        dir.join("posters"),
        null_player(),
        backend.clone(),
        Arc::new(CpuRenderer),
        info,
        Arc::new(preparer),
    )
    .unwrap();
    eng.set_output_size("DP-1", 32, 24);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 150, Easing::Linear);
    // Step at 0, 60 (one frame), then 150 final is backpressured, then retry.
    step_at(&eng, t0, 0, &mut events);
    step_at(&eng, t0, 60, &mut events);
    step_at(&eng, t0, 150, &mut events);
    assert_eq!(eng.diagnostics().counters.backpressure_retries, 1);
    assert!(!eng.active_transitions("DP-1").is_empty());
    advance(&eng, t0, 170, 260, 20, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 1);
    assert_eq!(final_rgb(&backend.inner, "DP-1"), [30, 210, 30]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn latest_wins_replaces_active_transition_and_releases_frames() {
    let dir = temp_dir("cap");
    let backend = Arc::new(RecordingBackend::default());
    let count = 6i32;
    let mut prefill = Vec::new();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for ws in 1..=count {
        let rgb = [((ws * 17) % 230) as u8, ((ws * 31) % 230) as u8, 90];
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 16, 12, rgb);
        prefill.push((p.to_string_lossy().into_owned(), decoded(16, 12, rgb)));
        entries.push((ws, p.clone()));
        files.push(p);
    }
    let eng = engine_with(
        &dir,
        backend.clone(),
        null_player(),
        Arc::new(PrefilledPreparer::with(prefill)),
    );
    eng.set_output_size("DP-1", 16, 12);
    assign(&eng, "DP-1", &entries);
    eng.seed_shown("DP-1", 1, &files[0].to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();

    submit_ws(&eng, 1, "DP-1", 2, Effect::Slide, 400, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 10, 100, 10, &mut events);
    let first = &eng.active_transitions("DP-1")[0];
    assert!(first.current_progress > 0.15);
    assert!(eng.diagnostics().outputs["DP-1"].active_frame_bytes > 0);

    // A newer request immediately replaces the running transition: only one
    // transition exists, the old one is discarded and its buffers are freed.
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 400, Easing::Linear);
    let superseded = eng.diagnostics();
    assert_eq!(superseded.counters.discarded_transitions, 1);
    assert_eq!(superseded.counters.started_transitions, 1);
    assert!(superseded.outputs["DP-1"].active_transitions.is_empty());
    step_at(&eng, t0, 100, &mut events);
    let out = eng.diagnostics();
    assert_eq!(out.outputs["DP-1"].active_transitions.len(), 1);
    assert_eq!(out.outputs["DP-1"].active_transitions[0].sequence_id, 2);
    assert_eq!(out.counters.started_transitions, 2);
    assert_eq!(out.counters.discarded_transitions, 1);
    assert_eq!(out.counters.completed_transitions, 0);
    assert_eq!(out.counters.released_transitions, 1);
    assert_eq!(out.counters.max_concurrent_transitions, 1);
    assert_eq!(
        eng.request_result(1).unwrap().state,
        RequestState::Discarded
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EngineEvent::TransitionDiscarded { .. }))
            .count(),
        1
    );

    advance(&eng, t0, 110, 700, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, 2);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.discarded_transitions, 1);
    assert_eq!(diag.counters.released_transitions, 2);
    assert_eq!(
        diag.counters.started_transitions,
        diag.counters.completed_transitions + diag.counters.discarded_transitions
    );
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(diag.outputs["DP-1"].pending_transitions, 0);
    assert_eq!(diag.outputs["DP-1"].active_frame_bytes, 0);
    assert_eq!(diag.outputs["DP-1"].active_render_targets, 0);
    let last = backend.last("DP-1").unwrap();
    let expected = decoded(16, 12, [51, 93, 90]);
    assert_eq!(&last.pixels[0..4], &expected.rgba[0..4]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn retain_monitors_terminates_removed_output_transitions() {
    let dir = temp_dir("retain-removed");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 20, 16, [200, 40, 40]);
    png(&b, 20, 16, [40, 40, 200]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(20, 16, [200, 40, 40]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(20, 16, [40, 40, 200]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 20, 16);
    eng.set_output_size("DP-2", 20, 16);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    assign(&eng, "DP-2", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-2", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    submit_ws(&eng, 1, "DP-2", 2, Effect::Slide, 300, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(eng.active_transitions("DP-2").len(), 1);
    eng.retain_monitors(&["DP-1".to_string()]);
    assert!(eng.get_output_handle("DP-2").is_none());
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 1);
    assert_eq!(diag.counters.failed_transitions, 1);
    assert_eq!(diag.counters.released_transitions, 1);
    assert_eq!(eng.request_result(1).unwrap().state, RequestState::Failed);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_effect_finishes_on_the_destination_pixels() {
    let dir = temp_dir("effects");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 24, 16, [210, 40, 40]);
    png(&b, 24, 16, [40, 40, 210]);
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(24, 16, [210, 40, 40]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(24, 16, [40, 40, 210]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_output_size("DP-1", 24, 16);
    assign(&eng, "DP-1", &[(1, &a), (2, &b)]);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    let t0 = Instant::now();
    let mut events = Vec::new();
    let mut seq = 0u64;
    let mut at = 0u64;
    for effect in [
        Effect::Slide,
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Wipe,
        Effect::Circle,
        Effect::Split,
        Effect::Cut,
    ] {
        seq += 1;
        let ws = if seq % 2 == 1 { 2 } else { 1 };
        submit_ws(&eng, seq, "DP-1", ws, effect, 100, Easing::Linear);
        step_at(&eng, t0, at, &mut events);
        at += 150;
        advance(&eng, t0, at - 140, at, 10, &mut events);
        let expected = if ws == 2 {
            [40, 40, 210]
        } else {
            [210, 40, 40]
        };
        assert_eq!(final_rgb(&backend, "DP-1"), expected, "{effect:?}");
    }
    assert_prime_balanced(&eng);
    let _ = std::fs::remove_dir_all(&dir);
}

fn assert_prime_balanced(eng: &Engine) {
    let counters = eng.diagnostics().counters;
    assert_eq!(counters.failed_transitions, 0);
    assert_eq!(counters.started_transitions, counters.completed_transitions);
    assert_eq!(
        counters.released_transitions,
        counters.completed_transitions + counters.failed_transitions
    );
}

#[test]
fn repeated_requests_release_frames_and_redecode_replaced_files() {
    let dir = temp_dir("caches");
    let backend = Arc::new(RecordingBackend::default());
    let preparer = Arc::new(NativePreparer);
    let eng = engine_with(&dir, backend.clone(), null_player(), preparer);
    eng.set_effect(Effect::Cut);
    let mut paths = Vec::new();
    for i in 0..10u8 {
        let p = dir.join(format!("w{i}.png"));
        png(&p, 24, 16, [i * 20, 40, 210 - i * 10]);
        paths.push(p);
    }
    for path in &paths {
        eng.present("DP-1", None, &path.to_string_lossy()).unwrap();
    }
    assert_eq!(eng.diagnostics().outputs["DP-1"].active_frame_bytes, 0);
    assert!(eng.assignments_dir().is_dir());

    let replaced = dir.join("replace.png");
    png(&replaced, 24, 16, [200, 20, 20]);
    eng.present("DP-1", None, &replaced.to_string_lossy())
        .unwrap();
    assert_eq!(final_rgb(&backend, "DP-1"), [200, 20, 20]);
    std::thread::sleep(Duration::from_millis(5));
    png(&replaced, 24, 16, [20, 20, 200]);
    eng.present("DP-1", None, &replaced.to_string_lossy())
        .unwrap();
    assert_eq!(final_rgb(&backend, "DP-1"), [20, 20, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn animated_wallpaper_without_player_is_rejected() {
    let dir = temp_dir("no-player");
    let backend = Arc::new(RecordingBackend::default());
    let eng = Engine::open_with_preparer(
        &dir,
        dir.join("posters"),
        Arc::new(NullPlayer::default()),
        backend,
        Arc::new(PrefilledPreparer::default()),
    )
    .unwrap();
    let clip = dir.join("clip.mp4");
    std::fs::write(&clip, b"mp4").unwrap();
    let err = eng
        .submit_set(
            "DP-1",
            Some("1"),
            &clip.to_string_lossy(),
            Effect::Cut,
            200,
            Easing::Linear,
            RequestKind::Set,
            true,
        )
        .unwrap_err();
    assert!(matches!(err, EngineError::Player(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn seed_shown_records_frame_and_batch_failure_restores_previous_map() {
    let dir = temp_dir("seed-batch");
    let backend = Arc::new(RecordingBackend::default());
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    let c = dir.join("c.png");
    png(&a, 20, 16, [180, 30, 30]);
    png(&b, 20, 16, [30, 180, 30]);
    png(&c, 20, 16, [30, 30, 180]);
    // Native preparer decodes all valid images; c is only missing from the
    // batch map supplied to the engine later via a fake.
    let preparer = PrefilledPreparer::with([
        (
            a.to_string_lossy().into_owned(),
            decoded(20, 16, [180, 30, 30]),
        ),
        (
            b.to_string_lossy().into_owned(),
            decoded(20, 16, [30, 180, 30]),
        ),
    ]);
    let eng = engine_with(&dir, backend.clone(), null_player(), Arc::new(preparer));
    eng.set_effect(Effect::Cut);
    eng.seed_shown("DP-1", 1, &a.to_string_lossy());
    assert_eq!(eng.diagnostics().outputs["DP-1"].active_frame_bytes, 0);

    let entries = vec![
        ("1".to_string(), a.to_string_lossy().into_owned()),
        ("2".to_string(), b.to_string_lossy().into_owned()),
    ];
    let painted = eng
        .set_wallpapers_batch("DP-1", &entries, Some("2"))
        .unwrap();
    assert_eq!(painted.unwrap().workspace, "2");
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 180, 30]);

    // A batch whose active slot cannot be prepared rolls back to the previous
    // assignment map and repaints the previous active image.
    let bad = vec![("2".to_string(), c.to_string_lossy().into_owned())];
    let err = eng.set_wallpapers_batch("DP-1", &bad, Some("2"));
    assert!(err.is_err());
    assert_eq!(
        eng.get("DP-1", "2").as_deref(),
        Some(b.to_string_lossy().as_ref())
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 180, 30]);
    let _ = std::fs::remove_dir_all(&dir);
}

use super::*;

// ---------------------------------------------------------------------------
// Memory-budget regression coverage
// ---------------------------------------------------------------------------

struct CountingPreparer {
    calls: Arc<AtomicUsize>,
}

impl Preparer for CountingPreparer {
    fn prepare(&self, job: &PrepJob) -> Result<PreparedMedia, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        NativePreparer.prepare(job)
    }
}

#[test]
fn repeated_present_reprepares_and_releases_frames() {
    let dir = temp_dir("cache-hit");
    let backend = Arc::new(RecordingBackend::default());
    let path = dir.join("wall.png");
    png(&path, 64, 48, [200, 30, 30]);
    let calls = Arc::new(AtomicUsize::new(0));
    let preparer = Arc::new(CountingPreparer {
        calls: Arc::clone(&calls),
    });
    let eng = engine_with(&dir, backend.clone(), null_player(), preparer);
    eng.set_output_size("DP-1", 64, 48);
    eng.set_effect(Effect::Cut);
    let path_str = path.to_string_lossy().into_owned();
    eng.present("DP-1", None, &path_str).unwrap();
    eng.present("DP-1", None, &path_str).unwrap();
    // Full-resolution frames are not cached between requests; an idle daemon
    // retains no decoded frame after an instant cut.
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "frame cache must not retain pixels"
    );
    assert_eq!(eng.diagnostics().outputs["DP-1"].active_frame_bytes, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [200, 30, 30]);

    std::thread::sleep(Duration::from_millis(5));
    png(&path, 64, 48, [20, 30, 200]);
    eng.present("DP-1", None, &path_str).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(final_rgb(&backend, "DP-1"), [20, 30, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn latest_wins_releases_active_frames_on_supersede() {
    let dir = temp_dir("active-budget");
    let backend = Arc::new(RecordingBackend::default());
    let count = 5i32;
    let mut entries = Vec::new();
    let mut images = Vec::new();
    let mut files = Vec::new();
    for ws in 1..=count {
        let rgb = [((ws * 17) % 230) as u8, ((ws * 31) % 230) as u8, 90];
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
    for ws in 2..=count {
        submit_ws(
            &eng,
            (ws - 1) as u64,
            "DP-1",
            ws,
            Effect::Slide,
            200,
            Easing::Linear,
        );
        step_at(&eng, t0, (ws - 2) as u64 * 10, &mut events);
    }
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.max_concurrent_transitions, 1);
    assert_eq!(diag.outputs["DP-1"].active_transitions.len(), 1);
    assert_eq!(diag.outputs["DP-1"].pending_transitions, 0);
    assert_eq!(diag.outputs["DP-1"].active_transitions[0].sequence_id, 4);
    assert_eq!(diag.counters.discarded_transitions, 3);
    assert_eq!(diag.counters.started_transitions, 4);
    assert!(diag.outputs["DP-1"].active_frame_bytes > 0);
    advance(&eng, t0, 30, 500, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, 4);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.discarded_transitions, 3);
    assert_eq!(diag.counters.released_transitions, 4);
    assert!(diag
        .outputs
        .values()
        .all(|o| o.active_transitions.is_empty() && o.pending_transitions == 0));
    assert_eq!(diag.outputs["DP-1"].active_frame_bytes, 0);
    assert_eq!(diag.outputs["DP-1"].active_render_targets, 0);
    let last_rgb = [((count * 17) % 230) as u8, ((count * 31) % 230) as u8, 90];
    assert_eq!(final_rgb(&backend, "DP-1"), last_rgb);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_request_is_replaced_instead_of_queued() {
    let dir = temp_dir("pending-latest");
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
    let handle = eng.get_output_handle("DP-1").unwrap();
    {
        let out = locks::lock(&handle);
        assert!(out.pending.is_some());
        assert_eq!(out.pending.as_ref().unwrap().request.sequence_id, second);
    }
    wait_prepared(&eng, "DP-1", second);
    let t0 = Instant::now();
    let mut events = Vec::new();
    step_at(&eng, t0, 0, &mut events);
    assert_eq!(
        eng.request_result(first).unwrap().state,
        RequestState::Discarded
    );
    assert_eq!(eng.active_transitions("DP-1").len(), 1);
    assert_eq!(eng.active_transitions("DP-1")[0].sequence_id, second);
    gate.release();
    std::thread::sleep(Duration::from_millis(20));
    step_at(&eng, t0, 50, &mut events);
    assert_eq!(eng.active_transitions("DP-1").len(), 1);
    assert_eq!(eng.active_transitions("DP-1")[0].sequence_id, second);
    advance(&eng, t0, 60, 300, 10, &mut events);
    assert_eq!(eng.diagnostics().counters.started_transitions, 1);
    assert_eq!(eng.diagnostics().counters.completed_transitions, 1);
    assert_eq!(eng.diagnostics().counters.discarded_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

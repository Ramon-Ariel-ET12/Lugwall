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
fn bounded_cache_enforces_byte_budget() {
    let mut cache: Bounded<usize> = Bounded::new(8, 100);
    for i in 0..4 {
        cache.insert(FrameKey::cache(&format!("w{i}.png")), i, 40);
    }
    assert!(cache.bytes() <= 100, "bytes {}", cache.bytes());
    assert_eq!(cache.len(), 2, "oldest large entries must be evicted");
    // A single entry larger than the budget is still admitted alone and is
    // evicted as soon as another entry arrives.
    cache.insert(FrameKey::cache("huge.png"), 99, 150);
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.bytes(), 150);
    cache.insert(FrameKey::cache("next.png"), 100, 10);
    assert!(cache.bytes() <= 100);
    assert_eq!(cache.len(), 1);
    assert_eq!(cache.bytes(), 10);
}

#[test]
fn frame_cache_hit_skips_preparation_and_reuses_frame() {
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
    assert_eq!(calls.load(Ordering::SeqCst), 1, "cached frame re-decoded");
    assert_eq!(final_rgb(&backend, "DP-1"), [200, 30, 30]);

    std::thread::sleep(Duration::from_millis(5));
    png(&path, 64, 48, [20, 30, 200]);
    eng.present("DP-1", None, &path_str).unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "changed file not redecoded"
    );
    assert_eq!(final_rgb(&backend, "DP-1"), [20, 30, 200]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn active_transition_budget_queues_and_completes_all() {
    let dir = temp_dir("active-budget");
    let backend = Arc::new(RecordingBackend::default());
    let count = 7i32;
    let mut entries = Vec::new();
    let mut images = Vec::new();
    let mut files = Vec::new();
    for ws in 1..=count {
        let rgb = [((ws * 17) % 230) as u8, ((ws * 31) % 230) as u8, 90];
        let p = dir.join(format!("ws{ws}.png"));
        png(&p, 32, 24, rgb);
        images.push((p.to_string_lossy().into_owned(), decoded(1920, 1080, rgb)));
        entries.push((ws, p.clone()));
        files.push(p);
    }
    let eng = engine_with(
        &dir,
        backend.clone(),
        null_player(),
        Arc::new(PrefilledPreparer::with(images)),
    );
    eng.set_output_size("DP-1", 1920, 1080);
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
            80,
            Easing::Linear,
        );
    }
    step_at(&eng, t0, 0, &mut events);
    let diag = eng.diagnostics();
    assert!(diag.counters.max_concurrent_transitions <= MAX_ACTIVE_TRANSITIONS_PER_OUTPUT);
    assert!(
        diag.outputs["DP-1"].active_frame_bytes <= MAX_ACTIVE_FRAME_BYTES_PER_OUTPUT,
        "active reservation exceeded: {}",
        diag.outputs["DP-1"].active_frame_bytes
    );
    assert!(
        diag.outputs["DP-1"].pending_transitions > 0,
        "large frames must queue instead of all starting"
    );
    assert!(diag.counters.max_concurrent_transitions < MAX_ACTIVE_TRANSITIONS_PER_OUTPUT);
    advance(&eng, t0, 10, 1200, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, count as u64 - 1);
    assert_eq!(diag.counters.completed_transitions, count as u64 - 1);
    assert_eq!(diag.counters.released_transitions, count as u64 - 1);
    assert!(diag
        .outputs
        .values()
        .all(|o| o.active_transitions.is_empty() && o.pending_transitions == 0));
    let last_rgb = [((count * 17) % 230) as u8, ((count * 31) % 230) as u8, 90];
    assert_eq!(final_rgb(&backend, "DP-1"), last_rgb);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pending_preparation_byte_budget_defers_later_jobs() {
    let dir = temp_dir("pending-budget");
    let backend = Arc::new(RecordingBackend::default());
    let path = dir.join("wall.png");
    png(&path, 32, 24, [120, 80, 200]);
    let preparer = Arc::new(PrefilledPreparer::with([(
        path.to_string_lossy().into_owned(),
        decoded(32, 24, [120, 80, 200]),
    )]));
    let eng = engine_with(&dir, backend, null_player(), preparer);
    // 2560x1440 = 14.7 MiB per output frame; the 64 MiB pending budget admits
    // four in-flight reservations and defers the rest in sequence order.
    eng.set_output_size("DP-1", 2560, 1440);
    let path_str = path.to_string_lossy().into_owned();
    let mut sequences = Vec::new();
    for _ in 0..6 {
        sequences.push(
            eng.submit_set(
                "DP-1",
                Some("1"),
                &path_str,
                Effect::Slide,
                200,
                Easing::Linear,
                RequestKind::Workspace,
                false,
            )
            .unwrap(),
        );
    }
    let handle = eng.get_output_handle("DP-1").unwrap();
    let out = locks::lock(&handle);
    let scheduled = out
        .pending
        .values()
        .filter(|p| p.prep_scheduled || p.prepared.is_some())
        .count();
    assert!(
        scheduled < sequences.len(),
        "pending budget did not defer jobs"
    );
    assert!(
        out.pending_prep_scheduled_bytes <= MAX_PENDING_PREPARED_BYTES_PER_OUTPUT,
        "pending reservation exceeded: {}",
        out.pending_prep_scheduled_bytes
    );
    drop(out);
    drop(eng);
    let _ = std::fs::remove_dir_all(&dir);
}

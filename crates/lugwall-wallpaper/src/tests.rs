use super::*;
use crate::player::{NativePlayer, NullPlayer, PlaybackEvent, PlaybackFrame};
use crate::prep::{PreparedMedia, Preparer};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

fn temp_dir(tag: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("lugwall-test-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn png(path: &Path, w: u32, h: u32, rgb: [u8; 3]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
    img.save(path).unwrap();
}

fn decoded(w: u32, h: u32, rgb: [u8; 3]) -> Arc<Decoded> {
    let px = [rgb[2], rgb[1], rgb[0], 255];
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..w * h {
        rgba.extend_from_slice(&px);
    }
    Arc::new(Decoded {
        width: w,
        height: h,
        rgba,
    })
}

#[derive(Clone, Default)]
struct PrefilledPreparer {
    images: Arc<HashMap<String, Arc<Decoded>>>,
}

impl PrefilledPreparer {
    fn with(entries: impl IntoIterator<Item = (String, Arc<Decoded>)>) -> Self {
        Self {
            images: Arc::new(entries.into_iter().collect()),
        }
    }
}

impl Preparer for PrefilledPreparer {
    fn prepare(&self, job: &PrepJob) -> Result<PreparedMedia, String> {
        let image = self
            .images
            .get(&job.path)
            .cloned()
            .ok_or_else(|| format!("no fake image for {}", job.path))?;
        Ok(PreparedMedia {
            image,
            palette_path: PathBuf::from(&job.path),
            animated: is_animated(&job.path),
        })
    }
}

struct Gate {
    state: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Gate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }
    fn wait(&self) {
        let mut s = self.state.lock().unwrap();
        s.1 = true;
        self.cv.notify_all();
        while !s.0 {
            s = self.cv.wait(s).unwrap();
        }
    }
    fn release(&self) {
        let mut s = self.state.lock().unwrap();
        s.0 = true;
        self.cv.notify_all();
    }
    fn wait_started(&self) {
        let mut s = self.state.lock().unwrap();
        while !s.1 {
            s = self.cv.wait(s).unwrap();
        }
    }
}

struct GatedPreparer {
    images: Arc<HashMap<String, Arc<Decoded>>>,
    gates: HashMap<String, Arc<Gate>>,
}

impl Preparer for GatedPreparer {
    fn prepare(&self, job: &PrepJob) -> Result<PreparedMedia, String> {
        if let Some(gate) = self.gates.get(&job.path) {
            gate.wait();
        }
        let image = self
            .images
            .get(&job.path)
            .cloned()
            .ok_or_else(|| format!("no fake image for {}", job.path))?;
        Ok(PreparedMedia {
            image,
            palette_path: PathBuf::from(&job.path),
            animated: is_animated(&job.path),
        })
    }
}

#[derive(Debug, Clone)]
struct Presentation {
    monitor: String,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

#[derive(Default)]
struct RecordingBackend {
    frames: Mutex<Vec<Presentation>>,
    present_calls: AtomicUsize,
    backpressure_every: AtomicUsize,
    blocked: std::sync::atomic::AtomicBool,
}

impl RecordingBackend {
    fn set_backpressure_every(&self, every: usize) {
        self.backpressure_every.store(every, Ordering::SeqCst);
    }

    fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::SeqCst);
    }

    fn frames_for(&self, monitor: &str) -> Vec<Presentation> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.monitor == monitor)
            .cloned()
            .collect()
    }

    fn last(&self, monitor: &str) -> Option<Presentation> {
        self.frames_for(monitor).last().cloned()
    }

    fn count(&self) -> usize {
        self.frames.lock().unwrap().len()
    }
}

impl SurfaceBackend for RecordingBackend {
    fn name(&self) -> &'static str {
        "recording"
    }
    fn available(&self) -> bool {
        true
    }
    fn frame_ready(&self, _monitor: &str) -> bool {
        !self.blocked.load(Ordering::SeqCst)
    }
    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        self.frames.lock().unwrap().push(Presentation {
            monitor: monitor.to_string(),
            width,
            height,
            pixels: frame.to_vec(),
        });
    }
    fn present_frame(
        &self,
        monitor: &str,
        frame: &Frame,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        let n = self.present_calls.fetch_add(1, Ordering::SeqCst) + 1;
        let every = self.backpressure_every.load(Ordering::SeqCst);
        if every > 0 && n.is_multiple_of(every) {
            return Err(RenderError::Backpressure("scripted backpressure".into()));
        }
        match frame {
            Frame::Cpu(bytes) => {
                self.frames.lock().unwrap().push(Presentation {
                    monitor: monitor.to_string(),
                    width,
                    height,
                    pixels: bytes.as_ref().clone(),
                });
                Ok(())
            }
            #[cfg(feature = "gpu")]
            Frame::Gpu(tex) => {
                let bytes = tex
                    .readback()
                    .map_err(|e| RenderError::Present(e.to_string()))?;
                self.frames.lock().unwrap().push(Presentation {
                    monitor: monitor.to_string(),
                    width,
                    height,
                    pixels: bytes,
                });
                Ok(())
            }
        }
    }
}

fn engine_with(
    dir: &Path,
    backend: Arc<RecordingBackend>,
    player: Arc<dyn Player>,
    preparer: Arc<dyn Preparer>,
) -> Engine {
    let info = GraphicsInfo::cpu("cpu", backend.name(), "headless");
    Engine::open_with_graphics_and_preparer(
        dir,
        dir.join("posters"),
        player,
        backend,
        Arc::new(CpuRenderer),
        info,
        preparer,
    )
    .unwrap()
}

fn null_player() -> Arc<dyn Player> {
    Arc::new(NullPlayer {
        present: true,
        ..Default::default()
    })
}

fn assign<P: AsRef<Path>>(engine: &Engine, monitor: &str, pairs: &[(i32, P)]) {
    let entries: Vec<(String, String)> = pairs
        .iter()
        .map(|(ws, path)| (ws.to_string(), path.as_ref().to_string_lossy().into_owned()))
        .collect();
    engine
        .set_wallpapers_batch(monitor, &entries, None)
        .unwrap();
}

fn wait_prepared(engine: &Engine, output: &str, sequence_id: u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        engine.ingest_prep_results();
        let ready = engine
            .get_output_handle(output)
            .map(|h| {
                let out = locks::lock(&h);
                out.pending
                    .get(&sequence_id)
                    .map(|p| p.prepared.is_some())
                    .unwrap_or(true)
            })
            .unwrap_or(true);
        if ready {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "preparation of sequence {sequence_id} on {output} timed out"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn submit_ws(
    engine: &Engine,
    seq: u64,
    output: &str,
    ws: i32,
    effect: Effect,
    duration_ms: u64,
    easing: Easing,
) -> u64 {
    let event = WorkspaceEvent {
        sequence_id: seq,
        output_id: output.to_string(),
        workspace_id: ws,
        workspace: ws.to_string(),
        received_at: Instant::now(),
    };
    let seq = engine
        .submit_workspace_event(event, effect, duration_ms, easing)
        .unwrap()
        .expect("workspace must have an assignment");
    wait_prepared(engine, output, seq);
    seq
}

fn step_at(engine: &Engine, t0: Instant, ms: u64, events: &mut Vec<EngineEvent>) {
    let report = engine.step_presentations(t0 + Duration::from_millis(ms));
    events.extend(report.events);
}

fn advance(
    engine: &Engine,
    t0: Instant,
    from_ms: u64,
    to_ms: u64,
    step_ms: u64,
    events: &mut Vec<EngineEvent>,
) {
    let mut t = from_ms;
    while t <= to_ms {
        step_at(engine, t0, t, events);
        t += step_ms;
    }
}

fn final_rgb(backend: &RecordingBackend, monitor: &str) -> [u8; 3] {
    let p = backend.last(monitor).expect("a presented frame");
    // Engine order is B,G,R,A.
    [p.pixels[2], p.pixels[1], p.pixels[0]]
}

fn count_started_for(events: &[EngineEvent], output: &str) -> Vec<u64> {
    events
        .iter()
        .filter_map(|e| match e {
            EngineEvent::TransitionStarted {
                sequence_id,
                output_id,
                ..
            } if output_id == output => Some(*sequence_id),
            _ => None,
        })
        .collect()
}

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
fn test_g_presentation_backpressure_does_not_stop_animation_clocks() {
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
        .expect("backpressured final stays pending");
    assert_eq!(second.current_progress, 1.0);
    assert!(second.terminal_frame_rendered);
    assert!(second.rendered_frames > 0);
    assert_eq!(second.presented_frames, 0);
    assert!(
        second.rendered_frames >= 5,
        "animation frames must still be generated under backpressure: {}",
        second.rendered_frames
    );
    assert!(eng.diagnostics().counters.backpressure_retries > 0);
    assert!(
        eng.diagnostics().counters.completed_transitions >= 1,
        "occluded older transition must not be blocked by the newer presentation"
    );

    backend.set_backpressure_every(0);
    advance(&eng, t0, 240, 320, 20, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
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
        diag.counters.completed_transitions
    );
    assert_eq!(
        diag.counters.released_transitions,
        diag.counters.completed_transitions
    );
    assert!(diag.counters.max_concurrent_transitions <= MAX_ACTIVE_TRANSITIONS_PER_OUTPUT);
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
    submit_ws(&eng, 2, "DP-1", 3, Effect::Slide, 200, Easing::Linear);
    step_at(&eng, t0, 0, &mut events);
    advance(&eng, t0, 10, 300, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.started_transitions, 1);
    assert_eq!(diag.counters.completed_transitions, 1);
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.failed_requests, 1);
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
    // Evict every cache entry and remove the source files while the
    // transition is still active.
    locks::lock(&eng.frame_cache).map_clear();
    locks::write(&eng.preloaded).map_clear();
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    advance(&eng, t0, 10, 300, 10, &mut events);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(eng.diagnostics().counters.failed_transitions, 0);
    assert_eq!(final_rgb(&backend, "DP-1"), [30, 30, 220]);
    assert_eq!(eng.frame_cache_len(), 0);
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
    let progress = eng.active_transitions("DP-1")[0].current_progress;
    assert!((progress - 0.9).abs() < 0.03, "progress {progress}");
    assert!(!eng.diagnostics().outputs["DP-1"].frame_callback_ready);
    backend.set_blocked(false);
    advance(&eng, t0, 200, 260, 20, &mut events);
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
        fail_call: 2, // first is a transition frame; second is the final frame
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
fn active_transition_cap_queues_pending_without_cancelling_started_ones() {
    let dir = temp_dir("cap");
    let backend = Arc::new(RecordingBackend::default());
    let count = MAX_ACTIVE_TRANSITIONS_PER_OUTPUT + 4;
    let mut prefill = Vec::new();
    let mut entries = Vec::new();
    let mut files = Vec::new();
    for ws in 1..=count as i32 {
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
    for ws in 2..=count as i32 {
        submit_ws(
            &eng,
            (ws - 1) as u64,
            "DP-1",
            ws,
            Effect::Slide,
            200,
            Easing::Linear,
        );
    }
    step_at(&eng, t0, 0, &mut events);
    let diag = eng.diagnostics();
    let total_transitions = count - 1;
    let expected_pending = total_transitions - MAX_ACTIVE_TRANSITIONS_PER_OUTPUT;
    assert_eq!(
        diag.outputs["DP-1"].active_transitions.len(),
        MAX_ACTIVE_TRANSITIONS_PER_OUTPUT
    );
    assert_eq!(diag.outputs["DP-1"].pending_transitions, expected_pending);
    assert_eq!(
        diag.counters.max_concurrent_transitions,
        MAX_ACTIVE_TRANSITIONS_PER_OUTPUT
    );
    advance(&eng, t0, 10, 700, 10, &mut events);
    let diag = eng.diagnostics();
    assert_eq!(diag.counters.failed_transitions, 0);
    assert_eq!(diag.counters.started_transitions, count as u64 - 1);
    assert_eq!(diag.counters.completed_transitions, count as u64 - 1);
    assert_eq!(diag.counters.released_transitions, count as u64 - 1);
    assert!(eng.active_transitions("DP-1").is_empty());
    assert_eq!(diag.outputs["DP-1"].pending_transitions, 0);
    let last_png = &files[count - 1];
    let last_decoded = decoded(
        16,
        12,
        [
            (((count as i32) * 17) % 230) as u8,
            (((count as i32) * 31) % 230) as u8,
            90,
        ],
    );
    let last = backend.last("DP-1").unwrap();
    assert_eq!(&last.pixels[0..4], &last_decoded.rgba[0..4]);
    assert!(last_png.is_file());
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
fn caches_stay_bounded_and_replaced_file_content_is_redecoded() {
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
    for (index, path) in paths.iter().enumerate() {
        eng.present("DP-1", None, &path.to_string_lossy()).unwrap();
        if index == 0 {
            assert!(eng.frame_cache_len() <= FRAME_CACHE_CAP);
        }
    }
    assert!(eng.preloaded_count() <= PRELOADED_CAP);
    assert!(eng.frame_cache_len() <= FRAME_CACHE_CAP);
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
    assert!(eng.frame_cache_len() >= 1);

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

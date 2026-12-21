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
            image: Some(image),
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
            image: Some(image),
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
    present_delay_ms: AtomicUsize,
}

impl RecordingBackend {
    fn set_backpressure_every(&self, every: usize) {
        self.backpressure_every.store(every, Ordering::SeqCst);
    }

    fn set_blocked(&self, blocked: bool) {
        self.blocked.store(blocked, Ordering::SeqCst);
    }

    fn set_present_delay_ms(&self, delay_ms: usize) {
        self.present_delay_ms.store(delay_ms, Ordering::SeqCst);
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
        let delay = self.present_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay as u64));
        }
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

mod concurrency;
mod lifecycle;
mod media;
mod memory;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use lugwall_wallpaper::decode::Decoded;
use lugwall_wallpaper::player::NullPlayer;
use lugwall_wallpaper::render::{
    CpuRenderer, Frame, FrameRenderer, FrameTransition, GraphicsCapabilities, GraphicsInfo,
    RenderError, RendererKind,
};
use lugwall_wallpaper::transition::{Direction, Easing, Effect};
use lugwall_wallpaper::{Engine, NullBackend, SurfaceBackend};

fn temp_dir(tag: &str) -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("wf-graphics-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn png(path: &PathBuf, w: u32, h: u32, rgb: [u8; 3]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([rgb[0], rgb[1], rgb[2], 255]));
    img.save(path).unwrap();
}

fn null_player() -> Arc<dyn lugwall_wallpaper::player::Player> {
    Arc::new(NullPlayer {
        present: true,
        ..Default::default()
    })
}

type RecordedFrame = (String, u32, u32, Vec<u8>);

#[derive(Default)]
struct RecordingBackend {
    frames: Mutex<Vec<RecordedFrame>>,
}

impl SurfaceBackend for RecordingBackend {
    fn name(&self) -> &'static str {
        "recording"
    }

    fn available(&self) -> bool {
        true
    }

    fn show(&self, monitor: &str, frame: &[u8], width: u32, height: u32) {
        self.frames
            .lock()
            .unwrap()
            .push((monitor.to_string(), width, height, frame.to_vec()));
    }
}

/// Renderer that simulates a GPU device loss at a configurable stage.
struct FailingRenderer {
    cpu: CpuRenderer,
    fail_cover_fit: bool,
    calls: Mutex<usize>,
}

impl FrameRenderer for FailingRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::Gpu
    }

    fn cover_fit(&self, src: &Decoded, dst_w: u32, dst_h: u32) -> Result<Frame, RenderError> {
        *self.calls.lock().unwrap() += 1;
        if self.fail_cover_fit {
            return Err(RenderError::Gpu("simulated device lost".into()));
        }
        self.cpu.cover_fit(src, dst_w, dst_h)
    }

    fn blank(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        self.cpu.blank(width, height)
    }

    fn clone_frame(&self, src: &Frame) -> Result<Frame, RenderError> {
        self.cpu.clone_frame(src)
    }

    fn create_target(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        self.cpu.create_target(width, height)
    }

    fn transition(
        &self,
        old: &Frame,
        new: &Frame,
        width: u32,
        height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Result<Box<dyn FrameTransition>, RenderError> {
        let _ = (old, new, width, height, effect, direction, easing);
        Err(RenderError::Gpu("simulated device lost".into()))
    }

    fn frame_bytes(&self, frame: &Frame) -> Result<Vec<u8>, RenderError> {
        self.cpu.frame_bytes(frame)
    }
}

fn gpu_info_stub() -> GraphicsInfo {
    GraphicsInfo {
        requested: "gpu",
        selected: "gpu",
        api: Some("vulkan"),
        device_name: Some("test gpu".into()),
        device_type: Some("integrated_gpu".into()),
        vendor_id: Some(0),
        device_id: Some(0),
        driver_version: Some("test".into()),
        presentation: "dmabuf (explicit sync)".into(),
        dmabuf: true,
        explicit_sync: true,
        capabilities: GraphicsCapabilities {
            scaling: true,
            transitions: true,
            blur: true,
            dmabuf_export: true,
            explicit_sync: true,
        },
        fallback_reason: None,
    }
}

#[test]
fn renderer_failure_falls_back_to_cpu_and_repaints() {
    let dir = temp_dir("fallback");
    let backend = Arc::new(RecordingBackend::default());
    let renderer = Arc::new(FailingRenderer {
        cpu: CpuRenderer,
        fail_cover_fit: false,
        calls: Mutex::new(0),
    });
    let eng = Engine::open_with_graphics(
        &dir,
        dir.join("posters"),
        null_player(),
        backend.clone(),
        renderer,
        gpu_info_stub(),
    )
    .unwrap();
    eng.set_transition_ms(50);
    eng.set_effect(Effect::Fade);
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [10, 20, 30]);
    png(&b, 32, 24, [200, 100, 50]);
    eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
        .expect("initial paint falls back");
    eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
        .expect("second paint uses CPU");
    let info = eng.graphics_info();
    assert_eq!(info.selected, "cpu");
    assert!(
        info.fallback_reason
            .as_deref()
            .unwrap_or("")
            .contains("simulated device lost"),
        "{info:?}"
    );
    assert!(!info.capabilities.scaling);
    let frames = backend.frames.lock().unwrap();
    assert!(!frames.is_empty());
    let (_, _, _, last) = frames.last().unwrap();
    // Final frame is the incoming solid colour in B,G,R,A byte order.
    assert_eq!(&last[0..4], &[50, 100, 200, 255]);
    drop(frames);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cover_fit_failure_also_falls_back_and_clears_caches() {
    let dir = temp_dir("fallback-fit");
    let backend = Arc::new(RecordingBackend::default());
    let renderer = Arc::new(FailingRenderer {
        cpu: CpuRenderer,
        fail_cover_fit: true,
        calls: Mutex::new(0),
    });
    let eng = Engine::open_with_graphics(
        &dir,
        dir.join("posters"),
        null_player(),
        backend.clone(),
        renderer,
        gpu_info_stub(),
    )
    .unwrap();
    eng.set_effect(Effect::Cut);
    let a = dir.join("a.png");
    png(&a, 16, 16, [1, 2, 3]);
    eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
        .expect("cover-fit failure falls back");
    assert_eq!(eng.graphics_info().selected, "cpu");
    let frames = backend.frames.lock().unwrap();
    let (_, _, _, last) = frames.last().unwrap();
    assert_eq!(&last[0..4], &[3, 2, 1, 255]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cpu_renderer_engine_paints_multiple_monitors() {
    let dir = temp_dir("multi");
    let backend = Arc::new(NullBackend::default());
    let eng = Engine::open(&dir, dir.join("posters"), null_player(), backend.clone()).unwrap();
    eng.set_effect(Effect::Cut);
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 20, 10, [1, 2, 3]);
    png(&b, 12, 8, [4, 5, 6]);
    eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
        .unwrap();
    eng.set_wallpaper("HDMI-A-1", "1", &b.to_string_lossy())
        .unwrap();
    let (wa, ha, fa) = backend.last("DP-1").unwrap();
    let (wb, hb, fb) = backend.last("HDMI-A-1").unwrap();
    assert_eq!((wa, ha), (20, 10));
    assert_eq!((wb, hb), (12, 8));
    assert_eq!(&fa[0..4], &[3, 2, 1, 255]);
    assert_eq!(&fb[0..4], &[6, 5, 4, 255]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "gpu")]
#[test]
fn gpu_renderer_engine_paints_transitions_headless() {
    use lugwall_wallpaper::gpu_render::GpuRenderer;

    let gpu = match lugwall_gpu::Gpu::new() {
        Ok(gpu) => gpu,
        Err(e) => {
            eprintln!("no hardware GPU, skipping: {e}");
            return;
        }
    };
    let dir = temp_dir("gpu-engine");
    let backend = Arc::new(NullBackend::default());
    let renderer = Arc::new(GpuRenderer::new(gpu));
    let info = gpu_info_stub();
    let eng = Engine::open_with_graphics(
        &dir,
        dir.join("posters"),
        null_player(),
        backend.clone(),
        renderer,
        info,
    )
    .unwrap();
    eng.set_effect(Effect::Slide);
    eng.set_transition_ms(60);
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 64, 36, [10, 20, 30]);
    png(&b, 64, 36, [200, 150, 100]);
    eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
        .unwrap();
    let (_, _, first) = backend.last("DP-1").unwrap();
    assert_eq!(&first[0..4], &[30, 20, 10, 255]);
    eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
        .unwrap();
    let (_, _, last) = backend.last("DP-1").unwrap();
    assert_eq!(
        &last[0..4],
        &[100, 150, 200, 255],
        "final transition frame must be the incoming wallpaper"
    );
    // Repeated paints remain healthy and resources are released on drop.
    eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
        .unwrap();
    let (_, _, back) = backend.last("DP-1").unwrap();
    assert_eq!(&back[0..4], &[30, 20, 10, 255]);
    assert_eq!(eng.graphics_info().selected, "gpu");
    drop(eng);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Renderer whose transition fails after the first frame was presented.
struct MidFailRenderer {
    cpu: CpuRenderer,
}

struct MidFailJob {
    inner: Box<dyn FrameTransition>,
    rendered: usize,
}

impl FrameTransition for MidFailJob {
    fn prepare(&mut self) -> Result<(), RenderError> {
        self.inner.prepare()
    }

    fn render(
        &mut self,
        out: &mut Frame,
        old: &Frame,
        new: &Frame,
        progress: f64,
    ) -> Result<(), RenderError> {
        if self.rendered >= 1 {
            return Err(RenderError::Gpu("simulated failure mid-transition".into()));
        }
        self.rendered += 1;
        self.inner.render(out, old, new, progress)
    }
}

impl FrameRenderer for MidFailRenderer {
    fn kind(&self) -> RendererKind {
        RendererKind::Gpu
    }

    fn cover_fit(&self, src: &Decoded, dst_w: u32, dst_h: u32) -> Result<Frame, RenderError> {
        self.cpu.cover_fit(src, dst_w, dst_h)
    }

    fn blank(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        self.cpu.blank(width, height)
    }

    fn clone_frame(&self, src: &Frame) -> Result<Frame, RenderError> {
        self.cpu.clone_frame(src)
    }

    fn create_target(&self, width: u32, height: u32) -> Result<Frame, RenderError> {
        self.cpu.create_target(width, height)
    }

    fn transition(
        &self,
        old: &Frame,
        new: &Frame,
        width: u32,
        height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Result<Box<dyn FrameTransition>, RenderError> {
        let inner = self
            .cpu
            .transition(old, new, width, height, effect, direction, easing)?;
        Ok(Box::new(MidFailJob { inner, rendered: 0 }))
    }

    fn frame_bytes(&self, frame: &Frame) -> Result<Vec<u8>, RenderError> {
        self.cpu.frame_bytes(frame)
    }
}

#[test]
fn failure_during_animation_falls_back_and_finishes_with_cpu() {
    let dir = temp_dir("fallback-mid");
    let backend = Arc::new(RecordingBackend::default());
    let renderer = Arc::new(MidFailRenderer { cpu: CpuRenderer });
    let eng = Engine::open_with_graphics(
        &dir,
        dir.join("posters"),
        null_player(),
        backend.clone(),
        renderer,
        gpu_info_stub(),
    )
    .unwrap();
    eng.set_effect(Effect::Cut);
    let a = dir.join("a.png");
    let b = dir.join("b.png");
    png(&a, 32, 24, [10, 20, 30]);
    png(&b, 32, 24, [200, 150, 100]);
    eng.set_wallpaper("DP-1", "1", &a.to_string_lossy())
        .unwrap();
    eng.set_effect(Effect::Fade);
    eng.set_transition_ms(80);
    eng.set_wallpaper("DP-1", "2", &b.to_string_lossy())
        .expect("mid-animation failure falls back to CPU");
    let info = eng.graphics_info();
    assert_eq!(info.selected, "cpu");
    assert!(
        info.fallback_reason
            .as_deref()
            .unwrap_or("")
            .contains("mid-transition"),
        "{info:?}"
    );
    let frames = backend.frames.lock().unwrap();
    let (_, _, _, last) = frames.last().unwrap();
    assert_eq!(&last[0..4], &[100, 150, 200, 255]);
    assert!(
        frames.len() > 2,
        "expected animation frames before fallback"
    );
    drop(frames);
    // Later paints work on the CPU renderer without further failures.
    eng.set_wallpaper("DP-1", "3", &a.to_string_lossy())
        .unwrap();
    let frames = backend.frames.lock().unwrap();
    let (_, _, _, last) = frames.last().unwrap();
    assert_eq!(&last[0..4], &[30, 20, 10, 255]);
    let _ = std::fs::remove_dir_all(&dir);
}

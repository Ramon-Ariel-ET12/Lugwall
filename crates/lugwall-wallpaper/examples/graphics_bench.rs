//! CPU vs GPU graphics benchmark for the wallpaper pipeline.
//!
//! ```text
//! cargo run --release -p lugwall-wallpaper --features live,gpu --example graphics_bench
//! cargo run --release -p lugwall-wallpaper --features gpu --example graphics_bench  # GPU headless
//! ```
//!
//! Requires `--features gpu` (use `transition_bench` for a CPU-only renderer
//! benchmark). Options: `--warmup N`, `--iterations N`, `--samples N`,
//! `--live MONITOR`.
//!
//! Every measurement uses release builds and identical input fixtures on both
//! backends. GPU timings include queue submission and fence synchronisation
//! (the frame is complete when the call returns). Readback and presentation
//! transfers are measured separately unless a row says otherwise. CPU time is
//! sampled with `getrusage(RUSAGE_SELF)`; GPU busy percentage is sampled from
//! `/sys/class/drm/card*/device/gpu_busy_percent` when available.

fn main() {
    #[cfg(feature = "gpu")]
    bench::main();
    #[cfg(not(feature = "gpu"))]
    eprintln!(
        "graphics_bench requires --features gpu (use transition_bench for a CPU-only renderer benchmark)"
    );
}

#[cfg(feature = "gpu")]
mod bench {

    use std::hint::black_box;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use lugwall_wallpaper::decode::{cover_fit, Decoded};
    use lugwall_wallpaper::render::{CpuRenderer, Frame, FrameRenderer};
    use lugwall_wallpaper::transition::{Direction, Easing, Effect, Transition as CpuTransition};

    const DEFAULT_WARMUP: usize = 2;
    const DEFAULT_ITERATIONS: usize = 7;
    const DEFAULT_SAMPLES: usize = 12;
    const TRANSITION_EFFECTS: [Effect; 7] = [
        Effect::Slide,
        Effect::Fade,
        Effect::Zoom,
        Effect::Blur,
        Effect::Wipe,
        Effect::Circle,
        Effect::Split,
    ];
    const RESOLUTIONS: [(u32, u32); 3] = [(1920, 1080), (2560, 1440), (3840, 2160)];

    struct Config {
        warmup: usize,
        iterations: usize,
        samples: usize,
        live: Option<String>,
    }

    fn parse_args() -> Result<Config, String> {
        let mut config = Config {
            warmup: DEFAULT_WARMUP,
            iterations: DEFAULT_ITERATIONS,
            samples: DEFAULT_SAMPLES,
            live: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--help" | "-h" => {
                    println!(
                    "usage: graphics_bench [--warmup N] [--iterations N] [--samples N] [--live MONITOR]"
                );
                    std::process::exit(0);
                }
                "--live" => {
                    config.live = Some(
                        args.next()
                            .ok_or_else(|| "--live requires a monitor name".to_string())?,
                    );
                }
                "--warmup" | "--iterations" | "--samples" => {
                    let value: usize = args
                        .next()
                        .ok_or_else(|| format!("{arg} requires a value"))?
                        .parse()
                        .map_err(|e| format!("invalid value for {arg}: {e}"))?;
                    if value == 0 {
                        return Err(format!("{arg} must be greater than zero"));
                    }
                    match arg.as_str() {
                        "--warmup" => config.warmup = value,
                        "--iterations" => config.iterations = value,
                        _ => config.samples = value,
                    }
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(config)
    }

    #[derive(Clone, Copy)]
    struct Stats {
        median_ms: f64,
        p95_ms: f64,
        cpu_pct: f64,
    }

    fn percentile(sorted: &[f64], p: f64) -> f64 {
        if sorted.is_empty() {
            return 0.0;
        }
        let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn cpu_time_ms() -> f64 {
        unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut usage);
            (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as f64 * 1000.0
                + (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as f64 / 1000.0
        }
    }

    fn median_duration(mut samples: Vec<Duration>) -> Duration {
        samples.sort();
        samples[samples.len() / 2]
    }

    /// Run `reps` calls of `op` per iteration and return per-call statistics.
    fn measure(
        warmup: usize,
        iterations: usize,
        reps: usize,
        mut op: impl FnMut() -> u64,
    ) -> (Stats, u64) {
        let mut checksum = 0u64;
        let mut ms_samples = Vec::with_capacity(iterations * reps);
        let mut cpu_samples = Vec::with_capacity(iterations);
        for iteration in 0..(warmup + iterations) {
            let cpu0 = cpu_time_ms();
            let iter_start = Instant::now();
            for _ in 0..reps {
                let start = Instant::now();
                checksum ^= black_box(op());
                let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                if iteration >= warmup {
                    ms_samples.push(elapsed);
                }
            }
            let total = iter_start.elapsed().as_secs_f64() * 1000.0;
            let cpu = cpu_time_ms() - cpu0;
            if iteration >= warmup {
                cpu_samples.push(if total > 0.0 {
                    cpu / total * 100.0
                } else {
                    0.0
                });
            }
        }
        ms_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        cpu_samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let stats = Stats {
            median_ms: percentile(&ms_samples, 0.5),
            p95_ms: percentile(&ms_samples, 0.95),
            cpu_pct: percentile(&cpu_samples, 0.5),
        };
        (stats, checksum)
    }

    fn pattern(w: u32, h: u32, seed: u32) -> Vec<u8> {
        // Deterministic photo-like fixture: smooth gradients plus structured
        // detail and mild noise, so PNG/JPEG compression resembles real wallpapers
        // much better than pure LCG noise.
        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut state = seed ^ 0x9e37_79b9;
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (state >> 24) as u8;
                let r = ((x * 255 / w.max(1)) / 2) as u8
                    + (((x / 13 + y / 17 + seed) * 23) as u8 & 127);
                let g =
                    ((y * 255 / h.max(1)) / 2) as u8 + ((((x ^ y) / 7 + seed) * 11) as u8 & 127);
                let b = (((x + y) * 255 / (w + h).max(1)) as u8 / 2)
                    + ((((x * y / 31) + seed) * 7) as u8 & 127);
                out[i] = r.wrapping_add(noise & 15);
                out[i + 1] = g.wrapping_add(noise & 15);
                out[i + 2] = b.wrapping_add(noise & 15);
                out[i + 3] = 255;
            }
        }
        out
    }

    fn decoded(w: u32, h: u32, seed: u32) -> Decoded {
        Decoded {
            width: w,
            height: h,
            rgba: pattern(w, h, seed),
        }
    }

    struct Diff {
        mae: f64,
        max: u8,
        psnr: f64,
    }

    fn compare(a: &[u8], b: &[u8]) -> Diff {
        assert_eq!(a.len(), b.len(), "compared frames must have equal length");
        let mut sum = 0u64;
        let mut max = 0u8;
        let mut sq = 0.0f64;
        for (x, y) in a.iter().zip(b.iter()) {
            let d = x.abs_diff(*y);
            sum += d as u64;
            max = max.max(d);
            sq += (*x as f64 - *y as f64).powi(2);
        }
        let mse = sq / a.len() as f64;
        Diff {
            mae: sum as f64 / a.len() as f64,
            max,
            psnr: if mse == 0.0 {
                f64::INFINITY
            } else {
                10.0 * (255.0f64 * 255.0 / mse).log10()
            },
        }
    }

    fn cpu_model() -> String {
        if let Ok(text) = std::fs::read_to_string("/proc/cpuinfo") {
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("model name") {
                    if let Some((_, value)) = rest.split_once(':') {
                        return value.trim().to_string();
                    }
                }
            }
        }
        "unknown".to_string()
    }

    fn command_output(command: &str, args: &[&str]) -> String {
        Command::new(command)
            .args(args)
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "unavailable".to_string())
    }

    fn rss_mb() -> f64 {
        std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| {
                s.split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .map(|pages| pages as f64 * 4096.0 / (1024.0 * 1024.0))
            .unwrap_or(0.0)
    }

    fn sysfs_u64(pattern_dir: &str, file: &str) -> Option<u64> {
        for entry in std::fs::read_dir("/sys/class/drm").ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(pattern_dir) && name.contains('-') {
                continue;
            }
            let path = entry.path().join("device").join(file);
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Ok(value) = text.trim().parse::<u64>() {
                    return Some(value);
                }
            }
        }
        None
    }

    fn gpu_busy_path(
        preferred_render_node: Option<&std::path::Path>,
    ) -> Option<std::path::PathBuf> {
        if let Some(node) = preferred_render_node {
            if let Some(name) = node.file_name() {
                let path = std::path::Path::new("/sys/class/drm")
                    .join(name)
                    .join("device/gpu_busy_percent");
                if path.exists() {
                    return Some(path);
                }
            }
        }
        for entry in std::fs::read_dir("/sys/class/drm").ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("card") && !name.contains('-') {
                let path = entry.path().join("device/gpu_busy_percent");
                if path.exists() {
                    return Some(path);
                }
            }
        }
        None
    }

    struct GpuSampler {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<(u64, u64, u64)>>,
    }

    impl GpuSampler {
        fn start(path: std::path::PathBuf) -> Self {
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop_thread = std::sync::Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                let (mut count, mut sum, mut max) = (0u64, 0u64, 0u64);
                while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        if let Ok(value) = text.trim().parse::<u64>() {
                            count += 1;
                            sum += value;
                            max = max.max(value);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                (count, sum, max)
            });
            Self {
                stop,
                thread: Some(thread),
            }
        }

        fn finish(self) -> Option<(u64, f64, u64)> {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let (count, sum, max) = self.thread?.join().ok()?;
            if count == 0 {
                None
            } else {
                Some((count, sum as f64 / count as f64, max))
            }
        }
    }

    fn print_scaling(config: &Config, gpu: Option<&GpuContext>) {
        println!(
            "== scaling / cover-fit (per call, includes source upload; reps={}) ==",
            config.samples.min(3)
        );
        let cases: [(u32, u32, u32, u32, &str); 6] = [
            (1280, 720, 1920, 1080, "720p->1080p"),
            (2560, 1440, 1920, 1080, "1440p->1080p"),
            (3840, 2160, 1920, 1080, "4K->1080p"),
            (1920, 1080, 2560, 1440, "1080p->1440p"),
            (1920, 1080, 3840, 2160, "1080p->4K"),
            (3840, 2160, 2560, 1440, "4K->1440p"),
        ];
        println!(
            "{:<14} {:>11} {:>11} {:>11} {:>11} {:>10} {:>8}",
            "case", "cpu_med_ms", "cpu_p95", "gpu_med_ms", "gpu_p95", "speedup", "max_diff"
        );
        for (sw, sh, dw, dh, label) in cases {
            let src = decoded(sw, sh, 3);
            let cpu = CpuRenderer;
            let reps = config.samples.min(3);
            let (cpu_stats, _) = measure(config.warmup, config.iterations, reps, || {
                let frame = cpu.cover_fit(&src, dw, dh).unwrap();
                frame.as_cpu().map(|b| b[0]).unwrap_or(0) as u64
            });
            if let Some(ctx) = gpu {
                let (gpu_stats, _) = measure(config.warmup, config.iterations, reps, || {
                    let frame = ctx.renderer.cover_fit(&src, dw, dh).unwrap();
                    black_box(&frame);
                    1
                });
                let cpu_frame = cpu.cover_fit(&src, dw, dh).unwrap();
                let gpu_frame = ctx.renderer.cover_fit(&src, dw, dh).unwrap();
                let cpu_bytes = cpu_frame.as_cpu().unwrap();
                let gpu_bytes = ctx.renderer.frame_bytes(&gpu_frame).unwrap();
                let diff = compare(cpu_bytes, &gpu_bytes);
                println!(
                    "{:<14} {:>11.3} {:>11.3} {:>11.3} {:>11.3} {:>9.2}x {:>8}",
                    label,
                    cpu_stats.median_ms,
                    cpu_stats.p95_ms,
                    gpu_stats.median_ms,
                    gpu_stats.p95_ms,
                    cpu_stats.median_ms / gpu_stats.median_ms.max(0.000001),
                    diff.max
                );
                let _ = diff.mae;
                let _ = diff.psnr;
            } else {
                println!(
                    "{:<14} {:>11.3} {:>11.3} {:>11} {:>11} {:>10} {:>8}",
                    label, cpu_stats.median_ms, cpu_stats.p95_ms, "-", "-", "-", "-"
                );
            }
        }
        if let Some(ctx) = gpu {
            println!("== scaling warm (source already uploaded; GPU only) ==");
            for (sw, sh, dw, dh, _) in cases {
                let src = decoded(sw, sh, 3);
                let texture = ctx.gpu.upload(sw, sh, &src.rgba).unwrap();
                let (stats, _) = measure(
                    config.warmup,
                    config.iterations,
                    config.samples.min(3),
                    || {
                        let out = ctx.gpu.scale_cover(&texture, dw, dh).unwrap();
                        out.width() as u64 + out.height() as u64
                    },
                );
                println!(
                    "{:<14} {:>11.3} {:>11.3}",
                    format!("{sw}x{sh}->{dw}x{dh}"),
                    stats.median_ms,
                    stats.p95_ms
                );
            }
        }
        println!();
    }

    fn print_transitions(config: &Config, gpu: Option<&GpuContext>) {
        println!(
            "== transitions (per frame; prepare+target allocation timed separately; {} frame samples/iteration) ==",
            config.samples
        );
        println!(
            "{:<11} {:<7} {:>10} {:>9} {:>9} {:>7} {:>9} {:>9} {:>9} {:>8} {:>7} {:>8}",
            "resolution",
            "effect",
            "cpu_prep",
            "cpu_med",
            "cpu_p95",
            "cpu_cpu%",
            "gpu_prep",
            "gpu_med",
            "gpu_p95",
            "speedup",
            "gpu_cpu%",
            "max"
        );
        for (w, h) in RESOLUTIONS {
            let old = pattern(w, h, 17);
            let new = pattern(w, h, 43);
            let old_dec = Decoded {
                width: w,
                height: h,
                rgba: old.clone(),
            };
            let new_dec = Decoded {
                width: w,
                height: h,
                rgba: new.clone(),
            };
            #[cfg(feature = "gpu")]
            let gpu_frames = gpu.map(|ctx| {
                (
                    ctx.renderer.cover_fit(&old_dec, w, h).unwrap(),
                    ctx.renderer.cover_fit(&new_dec, w, h).unwrap(),
                )
            });
            for effect in TRANSITION_EFFECTS {
                let (cpu_prep, cpu) = measure_transition_cpu(config, &old, &new, w, h, effect);
                #[cfg(feature = "gpu")]
                if let (Some(ctx), Some((old_gpu, new_gpu))) = (gpu, gpu_frames.as_ref()) {
                    let (gpu_prep, gpu_stats) =
                        measure_transition_gpu(config, ctx, old_gpu, new_gpu, w, h, effect);
                    // Correctness at progress 0.5.
                    let mut cpu_check = vec![0u8; old.len()];
                    let mut tr_cpu = CpuTransition::new(
                        &old,
                        &new,
                        w,
                        h,
                        effect,
                        Direction::Forward,
                        Easing::EaseOut,
                    );
                    tr_cpu.prepare();
                    tr_cpu.render(&mut cpu_check, 0.5);
                    let mut gpu_check = ctx.renderer.create_target(w, h).unwrap();
                    let mut tr_gpu = ctx
                        .renderer
                        .transition(
                            old_gpu,
                            new_gpu,
                            w,
                            h,
                            effect,
                            Direction::Forward,
                            Easing::EaseOut,
                        )
                        .unwrap();
                    tr_gpu.prepare().unwrap();
                    tr_gpu
                        .render(&mut gpu_check, old_gpu, new_gpu, 0.5)
                        .unwrap();
                    let gpu_bytes = ctx.renderer.frame_bytes(&gpu_check).unwrap();
                    let diff = compare(&cpu_check, &gpu_bytes);
                    println!(
                    "{:<11} {:<7} {:>10.3} {:>9.3} {:>9.3} {:>6.0}% {:>9.3} {:>9.3} {:>9.3} {:>7.2}x {:>6.0}% {:>8}",
                    format!("{w}x{h}"),
                    effect.name(),
                    cpu_prep,
                    cpu.median_ms,
                    cpu.p95_ms,
                    cpu.cpu_pct,
                    gpu_prep,
                    gpu_stats.median_ms,
                    gpu_stats.p95_ms,
                    cpu.median_ms / gpu_stats.median_ms.max(0.000001),
                    gpu_stats.cpu_pct,
                    diff.max
                );
                } else {
                    println!(
                    "{:<11} {:<7} {:>10.3} {:>9.3} {:>9.3} {:>6.0}% {:>9} {:>9} {:>9} {:>8} {:>7} {:>8}",
                    format!("{w}x{h}"),
                    effect.name(),
                    cpu_prep,
                    cpu.median_ms,
                    cpu.p95_ms,
                    cpu.cpu_pct,
                    "-",
                    "-",
                    "-",
                    "-",
                    "-",
                    "-"
                );
                }
                #[cfg(not(feature = "gpu"))]
                {
                    let _ = (&old_dec, &new_dec);
                    println!(
                    "{:<11} {:<7} {:>10.3} {:>9.3} {:>9.3} {:>6.0}% {:>9} {:>9} {:>9} {:>8} {:>7} {:>8}",
                    format!("{w}x{h}"),
                    effect.name(),
                    cpu_prep,
                    cpu.median_ms,
                    cpu.p95_ms,
                    cpu.cpu_pct,
                    "-",
                    "-",
                    "-",
                    "-",
                    "-",
                    "-"
                );
                }
            }
        }
        println!();
    }

    fn measure_transition_cpu(
        config: &Config,
        old: &[u8],
        new: &[u8],
        w: u32,
        h: u32,
        effect: Effect,
    ) -> (f64, Stats) {
        let samples = config.samples;
        let mut preps = Vec::new();
        let mut frames = Vec::new();
        let mut cpu_pcts = Vec::new();
        for iteration in 0..(config.warmup + config.iterations) {
            let start = Instant::now();
            let mut out = vec![0u8; old.len()];
            let mut tr =
                CpuTransition::new(old, new, w, h, effect, Direction::Forward, Easing::EaseOut);
            tr.prepare();
            let prep = start.elapsed();
            let cpu0 = cpu_time_ms();
            let iter_start = Instant::now();
            for s in 1..=samples {
                let f0 = Instant::now();
                tr.render(&mut out, s as f64 / samples as f64);
                black_box(&*out);
                let frame = f0.elapsed().as_secs_f64() * 1000.0;
                if iteration >= config.warmup {
                    frames.push(frame);
                }
            }
            let elapsed = iter_start.elapsed();
            let cpu = cpu_time_ms() - cpu0;
            if iteration >= config.warmup {
                preps.push(prep);
                cpu_pcts.push(cpu / elapsed.as_secs_f64() / 1000.0 * 100.0);
            }
        }
        frames.sort_by(|a, b| a.partial_cmp(b).unwrap());
        cpu_pcts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let stats = Stats {
            median_ms: percentile(&frames, 0.5),
            p95_ms: percentile(&frames, 0.95),
            cpu_pct: percentile(&cpu_pcts, 0.5),
        };
        (median_duration(preps).as_secs_f64() * 1000.0, stats)
    }

    #[cfg(feature = "gpu")]
    fn measure_transition_gpu(
        config: &Config,
        ctx: &GpuContext,
        old: &Frame,
        new: &Frame,
        w: u32,
        h: u32,
        effect: Effect,
    ) -> (f64, Stats) {
        let samples = config.samples;
        let mut preps = Vec::new();
        let mut frames = Vec::new();
        let mut cpu_pcts = Vec::new();
        for iteration in 0..(config.warmup + config.iterations) {
            let start = Instant::now();
            let mut out = ctx.renderer.create_target(w, h).unwrap();
            let mut tr = ctx
                .renderer
                .transition(old, new, w, h, effect, Direction::Forward, Easing::EaseOut)
                .unwrap();
            tr.prepare().unwrap();
            let prep = start.elapsed();
            let cpu0 = cpu_time_ms();
            let iter_start = Instant::now();
            for s in 1..=samples {
                let f0 = Instant::now();
                tr.render(&mut out, old, new, s as f64 / samples as f64)
                    .unwrap();
                let frame = f0.elapsed().as_secs_f64() * 1000.0;
                if iteration >= config.warmup {
                    frames.push(frame);
                }
            }
            let elapsed = iter_start.elapsed();
            let cpu = cpu_time_ms() - cpu0;
            if iteration >= config.warmup {
                preps.push(prep);
                cpu_pcts.push(cpu / elapsed.as_secs_f64() / 1000.0 * 100.0);
            }
        }
        frames.sort_by(|a, b| a.partial_cmp(b).unwrap());
        cpu_pcts.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let stats = Stats {
            median_ms: percentile(&frames, 0.5),
            p95_ms: percentile(&frames, 0.95),
            cpu_pct: percentile(&cpu_pcts, 0.5),
        };
        (median_duration(preps).as_secs_f64() * 1000.0, stats)
    }

    fn print_transfers(config: &Config, gpu: Option<&GpuContext>) {
        println!(
            "== transfers and readback (1080p / 1440p / 4K; upload/copy reps={}, readback reps={}) ==",
            config.samples.min(3),
            config.samples.min(2)
        );
        for (w, h) in RESOLUTIONS {
            let pixels = pattern(w, h, 9);
            // CPU SHM-like transfer: pwrite into a preallocated unlinked temp file.
            let file = tempfile::tempfile().unwrap();
            let bytes = (w as usize) * (h as usize) * 4;
            file.set_len(bytes as u64).unwrap();
            use std::os::unix::fs::FileExt;
            let reps = config.samples.min(3);
            let (cpu_copy, _) = measure(config.warmup, config.iterations, reps, || {
                file.write_all_at(&pixels, 0).unwrap();
                pixels[0] as u64
            });
            if let Some(ctx) = gpu {
                let texture = ctx.gpu.upload(w, h, &pixels).unwrap();
                let (readback, _) = measure(
                    config.warmup,
                    config.iterations,
                    config.samples.min(2),
                    || {
                        let out = texture.readback().unwrap();
                        out[0] as u64
                    },
                );
                let (upload, _) = measure(config.warmup, config.iterations, reps, || {
                    let out = ctx.gpu.upload(w, h, &pixels).unwrap();
                    out.width() as u64
                });
                let dmabuf = ctx.gpu.dmabuf_target(w, h).unwrap();
                let (copy_into, _) = measure(config.warmup, config.iterations, reps, || {
                    ctx.gpu.copy_into(&texture, dmabuf.texture()).unwrap();
                    1
                });
                let blit_target = ctx.gpu.create_target(w, h).unwrap();
                let (blit, _) = measure(config.warmup, config.iterations, reps, || {
                    ctx.gpu.blit(&texture, &blit_target).unwrap();
                    blit_target.width() as u64
                });
                println!(
                "{:<11} cpu_shm_copy={:.3}ms(cpu {:.0}%)  gpu_upload={:.3}ms  gpu_dmabuf_copy={:.3}ms  gpu_blit_to_target={:.3}ms  gpu_readback={:.3}ms",
                format!("{w}x{h}"),
                cpu_copy.median_ms,
                cpu_copy.cpu_pct,
                upload.median_ms,
                copy_into.median_ms,
                blit.median_ms,
                readback.median_ms
            );
            } else {
                println!(
                    "{:<11} cpu_shm_copy={:.3}ms  gpu=unavailable",
                    format!("{w}x{h}"),
                    cpu_copy.median_ms
                );
            }
        }
        if let Some(ctx) = gpu {
            let thumb = pattern(160, 90, 7);
            let texture = ctx.gpu.upload(160, 90, &thumb).unwrap();
            let (roundtrip, _) = measure(
                config.warmup,
                config.iterations,
                config.samples.min(5),
                || {
                    let _ = texture.readback().unwrap();
                    1
                },
            );
            println!(
                "160x90 thumbnail: gpu_readback_med={:.3}ms (round trip exceeds CPU thumbnail sampling; see palette_bench)",
                roundtrip.median_ms
            );
        }
        println!();
    }

    #[cfg(feature = "gpu")]
    fn print_decode_and_end_to_end(config: &Config, gpu: Option<&GpuContext>) {
        println!("== shared CPU image decode (same cost for both backends) ==");
        for (w, h) in [(1920u32, 1080u32), (3840, 2160)] {
            let img = image::RgbaImage::from_raw(w, h, pattern(w, h, 5)).unwrap();
            let dynamic = image::DynamicImage::ImageRgba8(img);
            let mut png = Vec::new();
            dynamic
                .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
                .unwrap();
            let mut jpeg = Vec::new();
            dynamic
                .write_to(
                    &mut std::io::Cursor::new(&mut jpeg),
                    image::ImageFormat::Jpeg,
                )
                .unwrap();
            for (label, bytes) in [("png", &png), ("jpeg", &jpeg)] {
                let (decode, _) = measure(
                    config.warmup,
                    config.iterations,
                    config.samples.min(3),
                    || {
                        let img = image::load_from_memory(bytes).unwrap().to_rgba8();
                        img.as_raw()[0] as u64
                    },
                );
                println!(
                    "{:<11} {:<4} decode_med={:.2}ms p95={:.2}ms bytes={}",
                    format!("{w}x{h}"),
                    label,
                    decode.median_ms,
                    decode.p95_ms,
                    bytes.len()
                );
            }
        }
        println!();
        println!(
            "== end-to-end paint (cover-fit + prepare + {} frames + per-frame transfer; CPU pwrite vs single GPU->DMA-BUF copy, no live tri-buffer/sync) ==",
            config.samples
        );
        println!(
            "{:<11} {:>10} {:>10} {:>10} {:>10} {:>10} {:>8}",
            "resolution", "cpu_med", "cpu_p95", "gpu_med", "gpu_p95", "speedup", "max_diff"
        );
        for (w, h) in RESOLUTIONS {
            let old_dec = decoded(w, h, 17);
            let new_dec = decoded(w, h, 43);
            // CPU sink: SHM-like pwrite of every presented frame.
            let file = tempfile::tempfile().unwrap();
            file.set_len((w as usize * h as usize * 4) as u64).unwrap();
            use std::os::unix::fs::FileExt;
            let (cpu_stats, _) = measure(config.warmup, config.iterations, 1, || {
                let old_frame = cover_fit(&old_dec, w, h);
                let new_frame = cover_fit(&new_dec, w, h);
                let mut out = vec![0u8; old_frame.len()];
                let mut tr = CpuTransition::new(
                    &old_frame,
                    &new_frame,
                    w,
                    h,
                    Effect::Slide,
                    Direction::Forward,
                    Easing::EaseOut,
                );
                tr.prepare();
                for s in 1..=config.samples {
                    tr.render(&mut out, s as f64 / config.samples as f64);
                    file.write_all_at(&out, 0).unwrap();
                }
                out[0] as u64
            });
            if let Some(ctx) = gpu {
                let dmabuf = ctx.gpu.dmabuf_target(w, h).unwrap();
                let (gpu_stats, _) = measure(config.warmup, config.iterations, 1, || {
                    let old_frame = ctx.renderer.cover_fit(&old_dec, w, h).unwrap();
                    let new_frame = ctx.renderer.cover_fit(&new_dec, w, h).unwrap();
                    let mut out = ctx.renderer.create_target(w, h).unwrap();
                    let mut tr = ctx
                        .renderer
                        .transition(
                            &old_frame,
                            &new_frame,
                            w,
                            h,
                            Effect::Slide,
                            Direction::Forward,
                            Easing::EaseOut,
                        )
                        .unwrap();
                    tr.prepare().unwrap();
                    for s in 1..=config.samples {
                        tr.render(
                            &mut out,
                            &old_frame,
                            &new_frame,
                            s as f64 / config.samples as f64,
                        )
                        .unwrap();
                        // Presentation transfer: GPU copy into the exported buffer.
                        #[cfg(feature = "gpu")]
                        if let Frame::Gpu(target) = &out {
                            ctx.gpu.copy_into(target, dmabuf.texture()).unwrap();
                        }
                    }
                    1
                });
                // Compare the final frame actually copied into the DMA-BUF against
                // the CPU renderer's final transition frame.
                let old_cpu = cover_fit(&old_dec, w, h);
                let new_cpu = cover_fit(&new_dec, w, h);
                let mut cpu_final = vec![0u8; old_cpu.len()];
                let mut cpu_tr = CpuTransition::new(
                    &old_cpu,
                    &new_cpu,
                    w,
                    h,
                    Effect::Slide,
                    Direction::Forward,
                    Easing::EaseOut,
                );
                cpu_tr.prepare();
                cpu_tr.render(&mut cpu_final, 1.0);
                let dmabuf_bytes = dmabuf.texture().readback().unwrap();
                let diff = compare(&cpu_final, &dmabuf_bytes);
                println!(
                    "{:<11} {:>10.2} {:>10.2} {:>10.2} {:>10.2} {:>9.2}x {:>8}",
                    format!("{w}x{h}"),
                    cpu_stats.median_ms,
                    cpu_stats.p95_ms,
                    gpu_stats.median_ms,
                    gpu_stats.p95_ms,
                    cpu_stats.median_ms / gpu_stats.median_ms.max(0.000001),
                    diff.max
                );
            } else {
                println!(
                    "{:<11} {:>10.2} {:>10.2} {:>10} {:>10} {:>10} {:>8}",
                    format!("{w}x{h}"),
                    cpu_stats.median_ms,
                    cpu_stats.p95_ms,
                    "-",
                    "-",
                    "-",
                    "-"
                );
            }
        }
        println!();
    }

    #[cfg(feature = "gpu")]
    fn print_multi_monitor(config: &Config, gpu: Option<&GpuContext>) {
        let monitors = [(2560u32, 1440u32), (1920, 1080)];
        let frames = 6usize;
        println!(
            "== multi-monitor paint (1440p + 1080p sequential switch, {frames} frames/monitor, includes cover-fit + transfer) =="
        );
        let (cpu_stats, _) = measure(config.warmup, config.iterations, 1, || {
            let mut checksum = 0u64;
            for (w, h) in monitors {
                let old_dec = decoded(w, h, 17);
                let new_dec = decoded(w, h, 43);
                let old_frame = cover_fit(&old_dec, w, h);
                let new_frame = cover_fit(&new_dec, w, h);
                let mut out = vec![0u8; old_frame.len()];
                let mut tr = CpuTransition::new(
                    &old_frame,
                    &new_frame,
                    w,
                    h,
                    Effect::Slide,
                    Direction::Forward,
                    Easing::EaseOut,
                );
                tr.prepare();
                let file = tempfile::tempfile().unwrap();
                file.set_len(out.len() as u64).unwrap();
                use std::os::unix::fs::FileExt;
                for s in 1..=frames {
                    tr.render(&mut out, s as f64 / frames as f64);
                    file.write_all_at(&out, 0).unwrap();
                }
                checksum ^= out[0] as u64;
            }
            checksum
        });
        if let Some(ctx) = gpu {
            let dmabufs: Vec<_> = monitors
                .iter()
                .map(|&(w, h)| ctx.gpu.dmabuf_target(w, h).unwrap())
                .collect();
            let (gpu_stats, _) = measure(config.warmup, config.iterations, 1, || {
                let mut checksum = 0u64;
                for (idx, (w, h)) in monitors.iter().copied().enumerate() {
                    let old_dec = decoded(w, h, 17);
                    let new_dec = decoded(w, h, 43);
                    let old_frame = ctx.renderer.cover_fit(&old_dec, w, h).unwrap();
                    let new_frame = ctx.renderer.cover_fit(&new_dec, w, h).unwrap();
                    let mut out = ctx.renderer.create_target(w, h).unwrap();
                    let mut tr = ctx
                        .renderer
                        .transition(
                            &old_frame,
                            &new_frame,
                            w,
                            h,
                            Effect::Slide,
                            Direction::Forward,
                            Easing::EaseOut,
                        )
                        .unwrap();
                    tr.prepare().unwrap();
                    for s in 1..=frames {
                        tr.render(&mut out, &old_frame, &new_frame, s as f64 / frames as f64)
                            .unwrap();
                        if let Frame::Gpu(target) = &out {
                            ctx.gpu.copy_into(target, dmabufs[idx].texture()).unwrap();
                        }
                    }
                    checksum ^= 1;
                }
                checksum
            });
            println!(
                "dual 1440p+1080p: cpu_med={:.2}ms cpu_p95={:.2}ms gpu_med={:.2}ms gpu_p95={:.2}ms speedup={:.2}x",
                cpu_stats.median_ms,
                cpu_stats.p95_ms,
                gpu_stats.median_ms,
                gpu_stats.p95_ms,
                cpu_stats.median_ms / gpu_stats.median_ms.max(0.000001)
            );
        } else {
            println!(
                "dual 1440p+1080p: cpu_med={:.2}ms cpu_p95={:.2}ms gpu=unavailable",
                cpu_stats.median_ms, cpu_stats.p95_ms
            );
        }
        println!();
    }

    fn print_sustained_and_init(
        config: &Config,
        gpu: Option<&GpuContext>,
        init_ms: Option<(f64, f64)>,
    ) {
        println!("== resource initialization ==");
        if let Some((init, first_use)) = init_ms {
            println!(
                "gpu_device_init_ms={init:.2} gpu_first_use_pipeline_compile_ms={first_use:.2} gpu_cold_total_ms={:.2}",
                init + first_use
            );
            println!("  (device init = loader + physical device + device; first use compiles UNORM8/FLOAT32 scale, blur and transition pipelines)");
        } else {
            println!(
                "gpu_context_cold_init_ms=unavailable (compiled without gpu or no hardware GPU)"
            );
        }
        println!("cpu_renderer_init=costless (zero-initialized unit struct)");
        println!("pipeline_and_render_pass_cache=created lazily and reused for every later frame");
        if let Some(ctx) = gpu {
            let pixels = pattern(1920, 1080, 1);
            let _cold = ctx.gpu.upload(1920, 1080, &pixels).unwrap();
            let (warm_upload, _) = measure(
                config.warmup,
                config.iterations,
                config.samples.min(3),
                || {
                    let out = ctx.gpu.upload(1920, 1080, &pixels).unwrap();
                    out.width() as u64
                },
            );
            let target = ctx.gpu.create_target(1920, 1080).unwrap();
            let (create_target, _) = measure(
                config.warmup,
                config.iterations,
                config.samples.min(3),
                || {
                    let out = ctx.gpu.create_target(1920, 1080).unwrap();
                    let _ = &target;
                    out.width() as u64
                },
            );
            let old = pattern(1920, 1080, 2);
            let new = pattern(1920, 1080, 3);
            let old_tex = ctx.gpu.upload(1920, 1080, &old).unwrap();
            let new_tex = ctx.gpu.upload(1920, 1080, &new).unwrap();
            let (transition_create, _) = measure(
                config.warmup,
                config.iterations,
                config.samples.min(3),
                || {
                    let mut tr = lugwall_gpu::Transition::new(
                        &ctx.gpu,
                        &old_tex,
                        &new_tex,
                        lugwall_gpu::TransitionSpec {
                            effect: lugwall_gpu::Effect::Fade,
                            direction: lugwall_gpu::Direction::Forward,
                            easing: lugwall_gpu::Easing::EaseOut,
                        },
                    )
                    .unwrap();
                    tr.prepare().unwrap();
                    tr.render_into(&target, 0.5).unwrap();
                    1
                },
            );
            println!(
            "gpu_repeat_upload_1080p_ms={:.3} gpu_create_target_ms={:.3} gpu_transition_create_prepare_frame_ms={:.3}",
            warm_upload.median_ms, create_target.median_ms, transition_create.median_ms
        );
        }
        println!();
        println!("== sustained repeated rendering (1080p fade, 120 frames) ==");
        let (w, h) = (1920u32, 1080u32);
        let old = pattern(w, h, 1);
        let new = pattern(w, h, 2);
        let mut out = vec![0u8; old.len()];
        let mut tr = CpuTransition::new(
            &old,
            &new,
            w,
            h,
            Effect::Fade,
            Direction::Forward,
            Easing::Linear,
        );
        tr.prepare();
        let frames = 120usize;
        let cpu0 = cpu_time_ms();
        let start = Instant::now();
        let mut cpu_frame_times = Vec::with_capacity(frames);
        for i in 0..frames {
            let f0 = Instant::now();
            tr.render(&mut out, i as f64 / frames as f64);
            black_box(&*out);
            cpu_frame_times.push(f0.elapsed().as_secs_f64() * 1000.0);
        }
        let cpu_elapsed = start.elapsed();
        let cpu_used = cpu_time_ms() - cpu0;
        cpu_frame_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
            "cpu: total={:.1}ms avg={:.3}ms p95={:.3}ms cpu_util={:.0}%",
            cpu_elapsed.as_secs_f64() * 1000.0,
            cpu_elapsed.as_secs_f64() * 1000.0 / frames as f64,
            percentile(&cpu_frame_times, 0.95),
            cpu_used / (cpu_elapsed.as_secs_f64() * 1000.0) * 100.0
        );
        if let Some(ctx) = gpu {
            let old_dec = Decoded {
                width: w,
                height: h,
                rgba: old.clone(),
            };
            let new_dec = Decoded {
                width: w,
                height: h,
                rgba: new.clone(),
            };
            let old_f = ctx.renderer.cover_fit(&old_dec, w, h).unwrap();
            let new_f = ctx.renderer.cover_fit(&new_dec, w, h).unwrap();
            let mut gpu_out = ctx.renderer.create_target(w, h).unwrap();
            let mut gtr = ctx
                .renderer
                .transition(
                    &old_f,
                    &new_f,
                    w,
                    h,
                    Effect::Fade,
                    Direction::Forward,
                    Easing::Linear,
                )
                .unwrap();
            gtr.prepare().unwrap();
            let sampler =
                gpu_busy_path(ctx.gpu.info().render_node.as_deref()).map(GpuSampler::start);
            let cpu0 = cpu_time_ms();
            let start = Instant::now();
            let mut frame_times = Vec::with_capacity(frames);
            for i in 0..frames {
                let f0 = Instant::now();
                gtr.render(&mut gpu_out, &old_f, &new_f, i as f64 / frames as f64)
                    .unwrap();
                frame_times.push(f0.elapsed().as_secs_f64() * 1000.0);
            }
            let elapsed = start.elapsed();
            let gpu_used = cpu_time_ms() - cpu0;
            let busy = sampler.and_then(|s| s.finish());
            frame_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let busy_text = match busy {
                Some((count, avg, max)) => format!(
                    "gpu_busy_avg={avg:.1}% gpu_busy_max={max}% gpu_busy_samples={count} (~5ms polling)"
                ),
                None => "gpu_busy=n/a".into(),
            };
            println!(
                "gpu: total={:.1}ms avg={:.3}ms p95={:.3}ms cpu_util={:.0}% {busy_text}",
                elapsed.as_secs_f64() * 1000.0,
                elapsed.as_secs_f64() * 1000.0 / frames as f64,
                percentile(&frame_times, 0.95),
                gpu_used / (elapsed.as_secs_f64() * 1000.0) * 100.0,
            );
        }
        println!();
    }

    #[cfg(feature = "gpu")]
    struct GpuContext {
        gpu: lugwall_gpu::Gpu,
        renderer: lugwall_wallpaper::gpu_render::GpuRenderer,
    }

    #[cfg(feature = "gpu")]
    impl GpuContext {
        fn new() -> Option<(Self, f64, f64)> {
            let start = Instant::now();
            let gpu = match lugwall_gpu::Gpu::new() {
                Ok(gpu) => gpu,
                Err(e) => {
                    eprintln!("graphics_bench: GPU unavailable: {e}");
                    return None;
                }
            };
            let init = start.elapsed().as_secs_f64() * 1000.0;
            // First real use compiles the shader pipelines and render passes
            // lazily. Time that separately from device creation instead of hiding
            // it before the benchmark starts.
            let warm_start = Instant::now();
            let renderer = lugwall_wallpaper::gpu_render::GpuRenderer::new(gpu.clone());
            let _source = renderer.cover_fit(&decoded(64, 64, 9), 128, 96).ok()?;
            let old = renderer.cover_fit(&decoded(64, 64, 1), 64, 64).ok()?;
            let new = renderer.cover_fit(&decoded(64, 64, 2), 64, 64).ok()?;
            let mut target = renderer.create_target(64, 64).ok()?;
            let mut tr = renderer
                .transition(
                    &old,
                    &new,
                    64,
                    64,
                    Effect::Blur,
                    Direction::Forward,
                    Easing::Linear,
                )
                .ok()?;
            if tr.prepare().is_err() || tr.render(&mut target, &old, &new, 0.5).is_err() {
                return None;
            }
            let first_use = warm_start.elapsed().as_secs_f64() * 1000.0;
            Some((Self { gpu, renderer }, init, first_use))
        }
    }

    #[cfg(feature = "gpu")]
    fn gpu_context() -> Option<(GpuContext, f64, f64)> {
        GpuContext::new()
    }

    #[cfg(not(feature = "gpu"))]
    struct GpuContext;

    #[cfg(not(feature = "gpu"))]
    fn gpu_context() -> Option<(GpuContext, f64, f64)> {
        None
    }

    #[cfg(all(feature = "live", feature = "gpu"))]
    fn print_live_presentation(config: &Config, monitor: &str) {
        use lugwall_core::GraphicsKind;
        use lugwall_wallpaper::backend::select_graphics;

        let runtime = match select_graphics(GraphicsKind::Gpu) {
            Ok(runtime) => runtime,
            Err(e) => {
                println!("== live presentation skipped: {e} ==");
                return;
            }
        };
        println!("== live Wayland presentation on {monitor} ==");
        println!("info={:?}", runtime.info);
        let (w, h) = (1920u32, 1080u32);
        let old = decoded(w, h, 1);
        let new = decoded(w, h, 2);
        let old_f = runtime.renderer.cover_fit(&old, w, h).unwrap();
        let new_f = runtime.renderer.cover_fit(&new, w, h).unwrap();
        let mut out = runtime.renderer.create_target(w, h).unwrap();
        let mut tr = runtime
            .renderer
            .transition(
                &old_f,
                &new_f,
                w,
                h,
                Effect::Fade,
                Direction::Forward,
                Easing::Linear,
            )
            .unwrap();
        tr.prepare().unwrap();
        let mut present_times = Vec::new();
        for s in 0..config.samples {
            tr.render(
                &mut out,
                &old_f,
                &new_f,
                (s + 1) as f64 / config.samples as f64,
            )
            .unwrap();
            let start = Instant::now();
            let _ = runtime.backend.present_frame(monitor, &out, w, h);
            present_times.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        present_times.sort_by(|a, b| a.partial_cmp(b).unwrap());
        println!(
        "gpu_dmabuf_present_1080p: median={:.3}ms p95={:.3}ms (render excluded; includes GPU copy + sync/commit/flush, excludes compositor scanout)",
        percentile(&present_times, 0.5),
        percentile(&present_times, 0.95)
    );
        println!();
    }

    #[cfg(not(all(feature = "live", feature = "gpu")))]
    fn print_live_presentation(_config: &Config, _monitor: &str) {
        println!("== live presentation requires --features live,gpu ==");
    }

    pub fn main() {
        let config = match parse_args() {
            Ok(config) => config,
            Err(err) => {
                eprintln!("graphics_bench: {err}");
                std::process::exit(2);
            }
        };
        let profile = if cfg!(debug_assertions) {
            "debug (rebuild with --release for representative timings)"
        } else {
            "release"
        };
        println!("lugwall graphics benchmark");
        println!(
            "platform={} {} cpus={} cpu={}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::thread::available_parallelism()
                .map(|n| n.get().to_string())
                .unwrap_or_else(|_| "unknown".to_string()),
            cpu_model()
        );
        println!("rustc={}", command_output("rustc", &["--version"]));
        println!("profile={profile}");
        println!(
            "warmup={} iterations={} samples_per_iteration={} (heavy sections use fewer reps; see each header)",
            config.warmup, config.iterations, config.samples
        );
        let (gpu, init_ms) = match gpu_context() {
            Some((ctx, init, first_use)) => (Some(ctx), Some((init, first_use))),
            None => (None, None),
        };
        if let Some(ctx) = &gpu {
            let info = ctx.gpu.info();
            println!(
                "gpu={} ({}) api={} driver={} render_node={:?} dmabuf_export={} modifiers={:?}",
                info.device_name,
                info.device_type,
                info.api_version,
                info.driver_version,
                info.render_node,
                info.dmabuf_export,
                info.dmabuf_modifiers
            );
        } else {
            println!("gpu=unavailable or compiled without the gpu feature");
        }
        println!(
            "process_rss_mb={:.1} vram_used_mb={:?}",
            rss_mb(),
            sysfs_u64("card", "mem_info_vram_used").map(|b| b as f64 / 1048576.0)
        );
        println!();

        print_scaling(&config, gpu.as_ref());
        print_transitions(&config, gpu.as_ref());
        print_transfers(&config, gpu.as_ref());
        print_decode_and_end_to_end(&config, gpu.as_ref());
        print_multi_monitor(&config, gpu.as_ref());
        print_sustained_and_init(&config, gpu.as_ref(), init_ms);
        if let Some(monitor) = &config.live {
            print_live_presentation(&config, monitor);
        }
        println!(
            "process_rss_mb={:.1} vram_used_mb={:?}",
            rss_mb(),
            sysfs_u64("card", "mem_info_vram_used").map(|b| b as f64 / 1048576.0)
        );
        println!("note: GPU timings include queue submission and fence wait (every operation waits its fence); readback is reported separately. GPU busy sampling is driver-provided, ~5ms polling, whole-device (includes other processes). CPU decode is shared by both backends and is excluded from end-to-end paint. Palette extraction is CPU-only (see palette_bench). The headless transfer uses an exported linear DMA-BUF directly; --live presentation uses the negotiated compositor modifier and triple-buffer slot/commit path.");
        if cfg!(debug_assertions) {
            eprintln!("graphics_bench: warning: debug build; use --release");
        }
    }
} // mod bench

//! Renderer-only transition benchmark.
//!
//! Run in release mode:
//!
//! ```text
//! cargo run --release -p wallflux-wallpaper --example transition_bench
//! ```
//!
//! This measures [`Transition`] construction, [`Transition::prepare`] and
//! steady-state [`Transition::render`] on deterministic synthetic frames. It
//! does not measure the engine scheduler, frame cache, Wayland SHM copy, slot
//! waits, compositor commit or physical display presentation.

use std::hint::black_box;
use std::process::Command;
use std::time::{Duration, Instant};

use wallflux_wallpaper::transition::{Direction, Easing, Effect, Transition};

const RESOLUTIONS: [(u32, u32); 3] = [(1920, 1080), (2560, 1440), (3840, 2160)];
const EFFECTS: [Effect; 7] = [
    Effect::Slide,
    Effect::Fade,
    Effect::Zoom,
    Effect::Blur,
    Effect::Wipe,
    Effect::Circle,
    Effect::Split,
];
const TARGET_DURATION_MS: u64 = 200;
const DEFAULT_WARMUP: usize = 2;
const DEFAULT_ITERATIONS: usize = 7;
const DEFAULT_SAMPLES: usize = 12;

struct Config {
    warmup: usize,
    iterations: usize,
    samples: usize,
}

fn parse_args() -> Result<Config, String> {
    let mut config = Config {
        warmup: DEFAULT_WARMUP,
        iterations: DEFAULT_ITERATIONS,
        samples: DEFAULT_SAMPLES,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "usage: transition_bench [--warmup N] [--iterations N] [--samples N]\n\
                     defaults: warmup={DEFAULT_WARMUP}, iterations={DEFAULT_ITERATIONS}, samples={DEFAULT_SAMPLES}"
                );
                std::process::exit(0);
            }
            "--warmup" => &mut config.warmup,
            "--iterations" => &mut config.iterations,
            "--samples" => &mut config.samples,
            other => return Err(format!("unknown argument: {other}")),
        };
        let value = args
            .next()
            .ok_or_else(|| format!("{arg} requires a value"))?
            .parse::<usize>()
            .map_err(|e| format!("invalid value for {arg}: {e}"))?;
        if value == 0 {
            return Err(format!("{arg} must be greater than zero"));
        }
        *slot = value;
    }
    Ok(config)
}

fn make_frame(width: u32, height: u32, seed: u32) -> Vec<u8> {
    let bytes = (width as usize) * (height as usize) * 4;
    let mut frame = vec![0u8; bytes];
    let mut state = seed ^ 0x9e37_79b9;
    for i in (0..bytes).step_by(4) {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let pixel = state.to_le_bytes();
        frame[i] = pixel[0];
        frame[i + 1] = pixel[1];
        frame[i + 2] = pixel[2];
        frame[i + 3] = 255;
    }
    frame
}

fn median_duration(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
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

fn rustc_version() -> String {
    Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|version| version.trim().to_string())
        .unwrap_or_else(|| "unavailable".to_string())
}

fn main() {
    let config = match parse_args() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("transition_bench: {err}");
            std::process::exit(2);
        }
    };

    let profile = if cfg!(debug_assertions) {
        "debug (rebuild with --release for representative timings)"
    } else {
        "release"
    };
    println!("wallflux transition renderer benchmark");
    println!(
        "platform={} {} cpus={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism()
            .map(|n| n.get().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    );
    println!("cpu={}", cpu_model());
    println!("rustc={}", rustc_version());
    println!("profile={profile}");
    println!(
        "effects={} target_duration_ms={TARGET_DURATION_MS} sample_schedule=even_0..1 easing={} direction=Forward",
        EFFECTS
            .iter()
            .map(|effect| effect.name())
            .collect::<Vec<_>>()
            .join(","),
        Easing::EaseOut.name()
    );
    println!(
        "warmup={} iterations={} samples_per_iteration={}",
        config.warmup, config.iterations, config.samples
    );
    println!();
    println!(
        "{:<11} {:<7} {:>11} {:>11} {:>15} {:>18} {:>9}",
        "resolution",
        "effect",
        "construct_us",
        "prepare_ms",
        "steady_frame_ms",
        "steady_iter_ms",
        "checksum"
    );

    for (width, height) in RESOLUTIONS {
        let old = make_frame(width, height, 17);
        let new = make_frame(width, height, 43);
        let mut out = vec![0u8; old.len()];

        for effect in EFFECTS {
            let mut construct_samples = Vec::with_capacity(config.iterations);
            let mut prepare_samples = Vec::with_capacity(config.iterations);
            let mut steady_total_samples = Vec::with_capacity(config.iterations);
            let mut checksum = 0u8;

            for iteration in 0..(config.warmup + config.iterations) {
                let start = Instant::now();
                let mut transition = Transition::new(
                    &old,
                    &new,
                    width,
                    height,
                    effect,
                    Direction::Forward,
                    Easing::EaseOut,
                );
                let construct = start.elapsed();

                let start = Instant::now();
                transition.prepare();
                let prepare = start.elapsed();

                let start = Instant::now();
                for sample in 1..=config.samples {
                    let progress = sample as f64 / config.samples as f64;
                    transition.render(&mut out, progress);
                    black_box(out.as_slice());
                }
                let steady_total = start.elapsed();

                if iteration >= config.warmup {
                    construct_samples.push(construct);
                    prepare_samples.push(prepare);
                    steady_total_samples.push(steady_total);
                    checksum ^= out[0];
                }
            }

            black_box(checksum);
            let construct = median_duration(construct_samples);
            let prepare = median_duration(prepare_samples);
            let steady_total = median_duration(steady_total_samples);
            let steady_frame = steady_total / config.samples as u32;
            println!(
                "{:<11} {:<7} {:>11.3} {:>11.3} {:>15.3} {:>18.3} {:>9}",
                format!("{width}x{height}"),
                effect.name(),
                construct.as_secs_f64() * 1_000_000.0,
                prepare.as_secs_f64() * 1000.0,
                steady_frame.as_secs_f64() * 1000.0,
                steady_total.as_secs_f64() * 1000.0,
                checksum
            );
        }
    }

    println!();
    println!(
        "note: CPU renderer-only medians across measured iterations after warm-up. Excludes frame cache/cover-fit, engine scheduling and cancellation, backend/SHM copy, slot waits, Wayland commit/flush, compositor presentation and vblank."
    );
    println!(
        "steady_frame_ms is steady_iter_ms divided by samples_per_iteration; construction and preparation are excluded from steady-state numbers."
    );
    println!(
        "synthetic frames are deterministic LCG RGBA data; timings are reproducible in method, not identical across machines or load."
    );
    if cfg!(debug_assertions) {
        eprintln!("transition_bench: warning: debug build; use --release");
    }
}

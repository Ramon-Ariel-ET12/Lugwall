//! Source acquisition and color sampling.
//!
//! A wallpaper is reduced to a small set of opaque pixels; the most vivid
//! representative color becomes the palette source. Static images and animated
//! GIFs are decoded by the `image` crate (the GIF's first frame); videos are
//! reduced to their first frame by `ffmpeg` when it is installed.
//!
//! Original algorithm: downscale to a working size, bucket opaque pixels by
//! 5-bit RGB, then score each bucket by population × saturation × mid-lightness
//! preference. Ties and flat images fall back to the mean.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use wallflux_core::{media_kind, MediaKind};

use crate::error::ColorError;
use crate::rgb::Rgb;

/// Working thumbnail width; height follows aspect ratio.
const THUMB_W: u32 = 160;

/// Encoded input cap for palette extraction (64 MiB) and decoded pixel cap.
const MAX_ENCODED_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PALETTE_PIXELS: u64 = 64_000_000;
/// Bound on the first-frame PNG emitted by ffmpeg and on captured stderr.
const MAX_VIDEO_FRAME_BYTES: usize = 64 * 1024 * 1024;
const MAX_FFMPEG_STDERR: usize = 64 * 1024;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(15);

/// Downscaled opaque pixels plus the image mean.
#[derive(Debug)]
pub struct Sample {
    pub pixels: Vec<Rgb>,
    pub mean: Rgb,
}

/// Read the bytes the sampler decodes: the file itself, or the first frame of a
/// video.
///
/// The bytes also identify the source in the palette cache, so a video gets one
/// cache entry per actual first frame rather than per path.
pub fn source_bytes(path: &Path) -> Result<Vec<u8>, ColorError> {
    match media_kind(path) {
        MediaKind::Video => first_video_frame(path),
        MediaKind::Image | MediaKind::Gif => read_bounded(path),
    }
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, ColorError> {
    let label = path.display().to_string();
    let file = std::fs::File::open(path).map_err(|source| ColorError::ImageRead {
        path: label.clone(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| ColorError::ImageRead {
        path: label.clone(),
        source,
    })?;
    if meta.len() > MAX_ENCODED_BYTES {
        return Err(ColorError::ImageRead {
            path: label,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "encoded file is {} bytes (limit {MAX_ENCODED_BYTES})",
                    meta.len()
                ),
            ),
        });
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ENCODED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| ColorError::ImageRead {
            path: label.clone(),
            source,
        })?;
    if bytes.len() as u64 > MAX_ENCODED_BYTES {
        return Err(ColorError::ImageRead {
            path: label,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("encoded input exceeds {MAX_ENCODED_BYTES} bytes"),
            ),
        });
    }
    Ok(bytes)
}

/// Extract the first frame of a video as PNG bytes with a deadline and bounded
/// stdout/stderr capture. A wedged or output-flooding decoder must not hang or
/// exhaust the daemon.
fn first_video_frame(path: &Path) -> Result<Vec<u8>, ColorError> {
    if wallflux_core::cancel::is_stopped() {
        return Err(ColorError::VideoFrame {
            path: path.display().to_string(),
            detail: "daemon is stopping".into(),
        });
    }
    let label = path.display().to_string();
    let unavailable = |detail: String| ColorError::VideoFrame {
        path: label.clone(),
        detail,
    };
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-y", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-f", "image2pipe", "-vcodec", "png", "-"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            unavailable("ffmpeg is not installed (it is needed for a video's first frame)".into())
        } else {
            unavailable(e.to_string())
        }
    })?;
    let (status, stdout, stderr) = capture_bounded(child, FFMPEG_TIMEOUT).map_err(unavailable)?;
    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr).trim().to_string();
        return Err(unavailable(if detail.is_empty() {
            "ffmpeg extraction failed".into()
        } else {
            detail
        }));
    }
    if stdout.is_empty() {
        return Err(unavailable("ffmpeg produced no frame".into()));
    }
    Ok(stdout)
}

/// Wait for a child while draining both pipes into bounded buffers. On timeout
/// the whole process group is killed and reaped; an escaped descendant cannot
/// keep the reader blocked because pipes are polled non-blockingly.
fn capture_bounded(
    mut child: std::process::Child,
    timeout: Duration,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), String> {
    let pid = child.id() as i32;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        for fd in [
            stdout.as_ref().map(|p| p.as_raw_fd()),
            stderr.as_ref().map(|p| p.as_raw_fd()),
        ]
        .into_iter()
        .flatten()
        {
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
            }
        }
    }
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut overflow = false;
    loop {
        drain_pipe(
            &mut stdout,
            &mut out,
            MAX_VIDEO_FRAME_BYTES,
            &mut overflow,
            64 * 1024,
        );
        drain_pipe(
            &mut stderr,
            &mut err,
            MAX_FFMPEG_STDERR,
            &mut overflow,
            64 * 1024,
        );
        if wallflux_core::cancel::is_stopped() {
            kill_process_group(pid, &mut child);
            return Err("daemon is stopping".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // The child exited, but bytes it wrote just before exit may
                // still sit in the pipe buffer. Drain non-blocking until no
                // more data arrives or a bound is reached.
                loop {
                    let out_before = out.len();
                    let err_before = err.len();
                    drain_pipe(
                        &mut stdout,
                        &mut out,
                        MAX_VIDEO_FRAME_BYTES,
                        &mut overflow,
                        1024 * 1024,
                    );
                    drain_pipe(
                        &mut stderr,
                        &mut err,
                        MAX_FFMPEG_STDERR,
                        &mut overflow,
                        1024 * 1024,
                    );
                    if out.len() == out_before && err.len() == err_before {
                        break;
                    }
                }
                if (overflow && out.len() >= MAX_VIDEO_FRAME_BYTES)
                    || out.len() > MAX_VIDEO_FRAME_BYTES
                {
                    return Err("ffmpeg first frame exceeds the size limit".into());
                }
                return Ok((status, out, err));
            }
            Ok(None) => {}
            Err(e) => {
                kill_process_group(pid, &mut child);
                return Err(format!("cannot wait for ffmpeg: {e}"));
            }
        }
        let now = Instant::now();
        if now >= deadline {
            kill_process_group(pid, &mut child);
            return Err(format!("ffmpeg timed out after {}s", timeout.as_secs()));
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut fds: Vec<libc::pollfd> = Vec::with_capacity(2);
            if let Some(pipe) = stdout.as_ref() {
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                    revents: 0,
                });
            }
            if let Some(pipe) = stderr.as_ref() {
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                    revents: 0,
                });
            }
            if !fds.is_empty() {
                let wait_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, 20) as i32;
                let rc =
                    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms) };
                if rc < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    kill_process_group(pid, &mut child);
                    return Err(format!(
                        "cannot poll ffmpeg: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        #[cfg(not(unix))]
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn drain_pipe<R: Read>(
    pipe: &mut Option<R>,
    out: &mut Vec<u8>,
    cap: usize,
    overflow: &mut bool,
    budget: usize,
) {
    let Some(reader) = pipe.as_mut() else {
        return;
    };
    let mut buf = [0u8; 8192];
    let mut read_total = 0usize;
    while read_total < budget {
        match reader.read(&mut buf) {
            Ok(0) => {
                *pipe = None;
                break;
            }
            Ok(n) => {
                read_total += n;
                let room = cap.saturating_sub(out.len());
                let take = room.min(n);
                if take > 0 {
                    out.extend_from_slice(&buf[..take]);
                }
                if take < n {
                    *overflow = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                *pipe = None;
                break;
            }
        }
    }
}

fn kill_process_group(pid: i32, child: &mut std::process::Child) {
    #[cfg(unix)]
    if pid > 1 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Read and sample a wallpaper file.
pub fn sample_path(path: &Path) -> Result<Sample, ColorError> {
    let bytes = source_bytes(path)?;
    sample_bytes(&bytes, &path.display().to_string())
}

/// Sample already-read image bytes (PNG/JPEG/GIF, or a PNG video frame).
pub fn sample_bytes(bytes: &[u8], label: &str) -> Result<Sample, ColorError> {
    if bytes.len() as u64 > MAX_ENCODED_BYTES {
        return Err(ColorError::ImageDecode {
            path: label.to_string(),
            detail: format!("encoded input exceeds {MAX_ENCODED_BYTES} bytes"),
        });
    }
    // Validate the header dimensions before decoding: a small compressed image
    // can declare an enormous surface (decompression bomb).
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| ColorError::ImageDecode {
            path: label.to_string(),
            detail: e.to_string(),
        })?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|e| ColorError::ImageDecode {
            path: label.to_string(),
            detail: e.to_string(),
        })?;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| ColorError::ImageDecode {
            path: label.to_string(),
            detail: "image dimensions overflow".into(),
        })?;
    if pixels == 0 || pixels > MAX_PALETTE_PIXELS {
        return Err(ColorError::ImageDecode {
            path: label.to_string(),
            detail: format!("image too large: {pixels} pixels"),
        });
    }
    let img = image::load_from_memory(bytes).map_err(|e| ColorError::ImageDecode {
        path: label.to_string(),
        detail: e.to_string(),
    })?;
    let thumb = img.thumbnail(THUMB_W, THUMB_W);
    let rgba = thumb.to_rgba8();
    let mut pixels = Vec::with_capacity((rgba.width() * rgba.height()) as usize);
    let (mut acc_r, mut acc_g, mut acc_b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for px in rgba.pixels() {
        if px[3] < 128 {
            continue;
        }
        // `to_rgba8` yields straight alpha, so the sample uses the stored
        // colour as-is; scaling by alpha would only darken translucent pixels.
        let (r, g, b) = (px[0] as u64, px[1] as u64, px[2] as u64);
        pixels.push(Rgb::new(r as u8, g as u8, b as u8));
        acc_r += r;
        acc_g += g;
        acc_b += b;
        n += 1;
    }
    if pixels.is_empty() {
        return Err(ColorError::ImageDecode {
            path: label.to_string(),
            detail: "no opaque pixels".into(),
        });
    }
    let mean = Rgb::new((acc_r / n) as u8, (acc_g / n) as u8, (acc_b / n) as u8);
    Ok(Sample { pixels, mean })
}

/// Pick the source color from a sample.
///
/// Near-gray buckets are ignored while any saturated bucket exists, so a
/// colorful minority still beats a flat background; a fully gray image falls
/// back to its mean.
pub fn pick_source(sample: &Sample) -> Rgb {
    // 5-bit buckets keep near-identical pixels together while staying fast.
    // Bucket = (count, sum_r, sum_g, sum_b, sat_x1000, bonus_x1000).
    type Bucket = (u64, u64, u64, u64, u64, u64);
    let mut buckets: HashMap<(u8, u8, u8), Bucket> = HashMap::new();
    for px in &sample.pixels {
        let key = (px.r >> 3, px.g >> 3, px.b >> 3);
        let e = buckets.entry(key).or_insert((0, 0, 0, 0, 0, 0));
        e.0 += 1;
        e.1 += px.r as u64;
        e.2 += px.g as u64;
        e.3 += px.b as u64;
        let (_, s, l) = px.to_hsl();
        e.4 += (s * 1000.0) as u64;
        e.5 += (mid_bonus(l) * 1000.0) as u64;
    }
    let any_vivid = buckets.values().any(|b| b.4 / b.0 >= 200);
    let total = sample.pixels.len() as f64;
    let mut best: Option<(Rgb, f64)> = None;
    for (_, (count, sr, sg, sb, sat, bonus)) in buckets {
        let avg_sat = sat as f64 / count as f64 / 1000.0;
        if any_vivid && avg_sat < 0.2 {
            continue;
        }
        let n = count as f64;
        let population = n / total;
        let avg_bonus = bonus as f64 / n / 1000.0;
        let score = population * (0.25 + avg_sat + avg_bonus);
        let candidate = Rgb::new((sr / count) as u8, (sg / count) as u8, (sb / count) as u8);
        if best.as_ref().map(|(_, s)| score > *s).unwrap_or(true) {
            best = Some((candidate, score));
        }
    }
    match best {
        Some((c, _)) => c,
        None => sample.mean,
    }
}

/// Prefer colors away from pure black/white (they make dull themes).
fn mid_bonus(l: f64) -> f64 {
    1.0 - (2.0 * (l - 0.5)).abs().min(1.0) * 0.7
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheme::mean_luminance;

    fn solid_sample(rgb: Rgb, n: usize) -> Sample {
        Sample {
            pixels: vec![rgb; n],
            mean: rgb,
        }
    }

    #[test]
    fn vivid_beats_gray() {
        let mut pixels = vec![Rgb::new(120, 120, 120); 900];
        pixels.extend(vec![Rgb::new(200, 40, 60); 100]);
        let s = Sample {
            pixels,
            mean: Rgb::new(128, 112, 112),
        };
        let picked = pick_source(&s);
        let (_, sat, _) = picked.to_hsl();
        assert!(sat > 0.3, "picked {picked:?}");
    }

    #[test]
    fn solid_image_picks_itself() {
        let s = solid_sample(Rgb::new(10, 120, 200), 50);
        assert_eq!(pick_source(&s), Rgb::new(10, 120, 200));
    }

    #[test]
    fn translucent_pixels_are_ignored() {
        // A fully transparent image has nothing to sample.
        let mut img = image::RgbaImage::new(8, 8);
        for px in img.pixels_mut() {
            *px = image::Rgba([10, 20, 30, 0]);
        }
        let path = std::env::temp_dir().join(format!("wf-trans-{}.png", std::process::id()));
        img.save(&path).unwrap();
        let err = sample_path(&path).unwrap_err();
        assert!(err.to_string().contains("no opaque pixels"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// An animated GIF is sampled from its first frame.
    #[test]
    fn gif_is_sampled_from_the_first_frame() {
        let mut img = image::RgbaImage::new(16, 16);
        for px in img.pixels_mut() {
            *px = image::Rgba([10, 120, 200, 255]);
        }
        let path = std::env::temp_dir().join(format!("wf-gif-{}.gif", std::process::id()));
        img.save_with_format(&path, image::ImageFormat::Gif)
            .unwrap();
        let sample = sample_path(&path).unwrap();
        // The GIF encoder quantizes the palette, so allow a byte of drift.
        for (got, want) in [
            (sample.mean.r, 10),
            (sample.mean.g, 120),
            (sample.mean.b, 200),
        ] {
            assert!(
                got.abs_diff(want) <= 2,
                "sampled {:?}, expected ~#0a78c8",
                sample.mean
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn oversized_encoded_file_is_rejected_before_reading() {
        let path = std::env::temp_dir().join(format!("wf-big-{}.png", std::process::id()));
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_ENCODED_BYTES + 1).unwrap();
        let err = source_bytes(&path).unwrap_err().to_string();
        assert!(err.contains("limit") || err.contains("bytes"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn huge_declared_image_dimensions_are_rejected_before_decode() {
        fn crc32(data: &[u8]) -> u32 {
            let mut c = 0xffff_ffffu32;
            for &b in data {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        }
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // Patch the IHDR width/height and fix its CRC so the header itself is
        // valid while declaring a decompression-bomb surface.
        png[16..20].copy_from_slice(&100_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&100_000u32.to_be_bytes());
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        let err = sample_bytes(&png, "huge.png").unwrap_err().to_string();
        assert!(err.contains("too large"), "{err}");
    }

    #[test]
    fn luminance_orders() {
        assert!(mean_luminance(&[Rgb::new(255, 255, 255)]) > mean_luminance(&[Rgb::new(0, 0, 0)]));
    }
}

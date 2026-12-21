//! Native multimedia probing and decoding through FFmpeg's libraries.
//!
//! The C shim in `ffmpeg_shim.c` keeps the FFmpeg ABI behind a small stable
//! surface: open an input, inspect dimensions/duration, decode the next frame
//! as packed BGRA, and rewind for looping. Every decode runs outside the paint
//! thread; frames are immutable BGRA buffers owned by Rust.

use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::decode::{checked_frame_bytes, DecodeError, Decoded};

#[repr(C)]
struct LwMediaInfo {
    width: i32,
    height: i32,
    duration_us: i64,
}

enum LwMedia {}

extern "C" {
    fn lw_media_open(path: *const i8, err: *mut i8, err_len: usize) -> *mut LwMedia;
    fn lw_media_info(media: *const LwMedia, out: *mut LwMediaInfo) -> i32;
    fn lw_media_next_frame(
        media: *mut LwMedia,
        dst: *mut u8,
        dst_len: usize,
        pts_us: *mut i64,
        duration_us: *mut i64,
    ) -> i32;
    fn lw_media_rewind(media: *mut LwMedia) -> i32;
    fn lw_media_error(media: *const LwMedia) -> *const i8;
    fn lw_media_close(media: *mut LwMedia);
}

#[derive(Debug, Clone, Copy)]
pub struct MediaInfo {
    pub width: u32,
    pub height: u32,
    pub duration_us: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameTiming {
    pub pts_us: i64,
    pub duration_us: i64,
}

pub struct DecodedFrame {
    pub image: Arc<Decoded>,
    pub timing: FrameTiming,
}

pub struct MediaProbe {
    pub info: MediaInfo,
    pub first: Arc<Decoded>,
    pub animated: bool,
}

pub struct NativeDecoder {
    raw: NonNull<LwMedia>,
    info: MediaInfo,
}

// The decoder is only used by one worker thread at a time; FFmpeg contexts are
// not internally shared between threads.
unsafe impl Send for NativeDecoder {}

impl NativeDecoder {
    pub fn open(path: &Path) -> Result<Self, String> {
        let bytes = path.as_os_str().as_bytes();
        let c_path = CString::new(bytes).map_err(|_| "path contains a NUL byte".to_string())?;
        let mut err = [0i8; 512];
        let raw = unsafe { lw_media_open(c_path.as_ptr(), err.as_mut_ptr(), err.len()) };
        let raw = NonNull::new(raw).ok_or_else(|| {
            let message = unsafe { CStr::from_ptr(err.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            if message.is_empty() {
                "cannot open media".to_string()
            } else {
                message
            }
        })?;
        let mut raw_info = LwMediaInfo {
            width: 0,
            height: 0,
            duration_us: 0,
        };
        let rc = unsafe { lw_media_info(raw.as_ptr(), &mut raw_info) };
        if rc != 0 || raw_info.width <= 0 || raw_info.height <= 0 {
            unsafe { lw_media_close(raw.as_ptr()) };
            return Err("media has invalid dimensions".into());
        }
        if let Err(err) = checked_frame_bytes(raw_info.width as u32, raw_info.height as u32) {
            unsafe { lw_media_close(raw.as_ptr()) };
            return Err(err);
        }
        Ok(Self {
            raw,
            info: MediaInfo {
                width: raw_info.width as u32,
                height: raw_info.height as u32,
                duration_us: raw_info.duration_us.max(0),
            },
        })
    }

    pub fn info(&self) -> MediaInfo {
        self.info
    }

    fn error(&self) -> String {
        let ptr = unsafe { lw_media_error(self.raw.as_ptr()) };
        if ptr.is_null() {
            "unknown media error".into()
        } else {
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    /// Decode the next frame into caller-owned BGRA storage.
    pub fn next_frame_into(&mut self, buf: &mut [u8]) -> Result<Option<FrameTiming>, String> {
        let expected = checked_frame_bytes(self.info.width, self.info.height)?;
        if buf.len() < expected {
            return Err("frame buffer is too small".into());
        }
        let mut pts_us = 0i64;
        let mut duration_us = 0i64;
        let rc = unsafe {
            lw_media_next_frame(
                self.raw.as_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut pts_us,
                &mut duration_us,
            )
        };
        match rc {
            1 => Ok(Some(FrameTiming {
                pts_us: pts_us.max(0),
                duration_us: duration_us.max(0),
            })),
            0 => Ok(None),
            _ => Err(self.error()),
        }
    }

    pub fn next_frame(&mut self) -> Result<Option<DecodedFrame>, String> {
        let len = checked_frame_bytes(self.info.width, self.info.height)?;
        let mut rgba = vec![0u8; len];
        let Some(timing) = self.next_frame_into(&mut rgba)? else {
            return Ok(None);
        };
        Ok(Some(DecodedFrame {
            image: Arc::new(Decoded {
                width: self.info.width,
                height: self.info.height,
                rgba,
            }),
            timing,
        }))
    }

    /// Advance to the next frame without converting or retaining its pixels.
    /// Used to detect animation without allocating a second full-frame buffer.
    pub fn next_frame_discard(&mut self) -> Result<bool, String> {
        let mut pts_us = 0i64;
        let mut duration_us = 0i64;
        let rc = unsafe {
            lw_media_next_frame(
                self.raw.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut pts_us,
                &mut duration_us,
            )
        };
        match rc {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(self.error()),
        }
    }

    pub fn rewind(&mut self) -> Result<(), String> {
        let rc = unsafe { lw_media_rewind(self.raw.as_ptr()) };
        if rc == 0 {
            Ok(())
        } else {
            Err(self.error())
        }
    }
}

impl Drop for NativeDecoder {
    fn drop(&mut self) {
        unsafe { lw_media_close(self.raw.as_ptr()) };
    }
}

/// Open the input with the real decoder, extract its first frame and determine
/// whether it is animated by decoding a second frame. This is the capability
/// check: formats fail here when no native decoder exists, regardless of file
/// extension.
pub fn probe(path: &Path) -> Result<MediaProbe, String> {
    let mut decoder = NativeDecoder::open(path)?;
    let Some(first) = decoder.next_frame()? else {
        return Err("media contains no decodable frame".into());
    };
    // A second frame proves animation; discard it without a second allocation
    // so callers can start from the beginning without hidden decoder state.
    let second = decoder.next_frame_discard()?;
    let info = decoder.info();
    let mut probe = MediaProbe {
        info,
        first: first.image,
        animated: second,
    };
    if probe.animated && probe.info.duration_us <= 0 {
        // Estimate a loop duration from frame timing when the container does
        // not advertise one; the playback worker accumulates timestamps too.
        probe.info.duration_us = first.timing.duration_us.max(0);
    }
    Ok(probe)
}

/// Decode only the first frame of known animated media. Unlike [`probe`]
/// this does not decode a second frame: the extension already proves the
/// asset is animated, and avoiding the extra decode keeps the startup
/// decoder pool minimal while generating the poster.
pub fn first_frame(path: &Path) -> Result<(MediaInfo, Arc<Decoded>), String> {
    let mut decoder = NativeDecoder::open(path)?;
    let Some(frame) = decoder.next_frame()? else {
        return Err("media contains no decodable frame".into());
    };
    Ok((decoder.info(), frame.image))
}

/// Extension-based animation check.
///
/// Known still formats and known video/GIF extensions are classified without
/// loading FFmpeg: probing every existing file would map the multimedia stack
/// (and, for video, spin up a throwaway decoder) during request admission,
/// before the actual preparer/player needs it. Unsupported or corrupt media is
/// still rejected by the preparer when it is opened.
pub fn is_animated(path: &Path) -> bool {
    lugwall_core::is_animated_media(path)
}

pub fn poster_key(video: &Path) -> String {
    let meta = std::fs::metadata(video).ok();
    let (size, secs, nanos) = match meta {
        Some(m) => {
            let (secs, nanos) = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            (m.len(), secs, nanos as u64)
        }
        None => (0, 0, 0),
    };
    let mut h = Sha256::new();
    h.update(video.as_os_str().as_encoded_bytes());
    h.update([0]);
    h.update(size.to_le_bytes());
    h.update([0]);
    h.update(secs.to_le_bytes());
    h.update(nanos.to_le_bytes());
    format!("{:x}", h.finalize())
}

pub fn poster_path(cache_dir: &Path, video: &Path) -> PathBuf {
    cache_dir.join(format!("{}.jpg", poster_key(video)))
}

/// Write a cached JPEG poster from an already decoded first frame. No external
/// process is spawned; the `image` crate encodes the pixels directly.
///
/// The frame is consumed: when this is the last reference its BGRA buffer is
/// converted in place, avoiding a second full-resolution allocation during
/// startup.
pub fn write_poster(
    cache_dir: &Path,
    video: &Path,
    frame: Arc<Decoded>,
) -> Result<PathBuf, String> {
    let out = poster_path(cache_dir, video);
    if out.is_file() {
        return Ok(out);
    }
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("cannot create poster dir: {e}"))?;
    let frame = match Arc::try_unwrap(frame) {
        Ok(frame) => frame,
        Err(arc) => (*arc).clone(),
    };
    let len = checked_frame_bytes(frame.width, frame.height)?;
    if frame.rgba.len() != len {
        return Err("poster frame size mismatch".into());
    }
    // Decoded frames are BGRA; image's RgbaImage expects RGBA.
    let mut rgba = frame.rgba;
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let img = image::RgbaImage::from_raw(frame.width, frame.height, rgba)
        .ok_or_else(|| "cannot build poster image".to_string())?;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = (0..64)
        .find_map(|_| {
            let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut name = out.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".tmp.{}.{}", std::process::id(), seq));
            let tmp = cache_dir.join(name);
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .ok()?;
            Some((tmp, file))
        })
        .ok_or_else(|| "cannot allocate poster temp file".to_string())?;
    let (tmp_path, file) = tmp;
    let mut writer = std::io::BufWriter::new(file);
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 90);
    let encode_result = encoder
        .encode_image(&image::DynamicImage::ImageRgba8(img))
        .map_err(|e| format!("cannot encode poster: {e}"));
    drop(encoder);
    drop(writer);
    if let Err(err) = encode_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(e) = std::fs::rename(&tmp_path, &out) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot publish poster: {e}"));
    }
    Ok(out)
}

/// Write a small 160px-bounded PNG used only for palette sampling. This keeps
/// palette extraction off the full-resolution decoded buffer while animated
/// playback is active. The full poster remains available for pixel fallbacks.
pub fn write_palette_thumb(
    cache_dir: &Path,
    video: &Path,
    frame: &Decoded,
) -> Result<PathBuf, String> {
    let out = crate::player::palette_thumb_path(cache_dir, video);
    if out.is_file() {
        return Ok(out);
    }
    if frame.width == 0 || frame.height == 0 {
        return Err("empty frame for palette thumbnail".into());
    }
    let max_side = 160u32;
    let scale = (max_side as f64 / f64::from(frame.width.max(frame.height))).min(1.0);
    let tw = ((f64::from(frame.width) * scale).round() as u32).max(1);
    let th = ((f64::from(frame.height) * scale).round() as u32).max(1);
    let mut rgb = Vec::with_capacity((tw as usize) * (th as usize) * 3);
    let sw = frame.width;
    let sh = frame.height;
    for y in 0..th {
        let sy = (((f64::from(y) + 0.5) * f64::from(sh) / f64::from(th)) as u32).min(sh - 1);
        for x in 0..tw {
            let sx = (((f64::from(x) + 0.5) * f64::from(sw) / f64::from(tw)) as u32).min(sw - 1);
            let px = ((sy as usize) * (sw as usize) + sx as usize) * 4;
            let p = &frame.rgba[px..px + 4];
            rgb.push(p[2]);
            rgb.push(p[1]);
            rgb.push(p[0]);
        }
    }
    std::fs::create_dir_all(cache_dir).map_err(|e| format!("palette thumb dir: {e}"))?;
    let img = image::RgbImage::from_raw(tw, th, rgb)
        .ok_or_else(|| "palette thumbnail buffer mismatch".to_string())?;
    let file = std::fs::File::create(&out).map_err(|e| format!("palette thumb: {e}"))?;
    let mut writer = std::io::BufWriter::new(file);
    image::DynamicImage::ImageRgb8(img)
        .write_to(&mut writer, image::ImageFormat::Png)
        .map_err(|e| format!("palette thumb encode: {e}"))?;
    Ok(out)
}

pub fn decode_error(path: &Path, detail: impl Into<String>) -> DecodeError {
    DecodeError::Decode {
        path: path.to_string_lossy().into_owned(),
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[test]
    fn native_decoder_reads_probe_and_multiple_frames() {
        for name in ["two_frame.gif", "tiny.mp4"] {
            let path = fixture(name);
            let probe = probe(&path).unwrap();
            assert!(probe.animated, "{name} must be detected as animated");
            assert_eq!((probe.info.width, probe.info.height), (32, 24));
            let mut decoder = NativeDecoder::open(&path).unwrap();
            let mut timings = Vec::new();
            while let Some(frame) = decoder.next_frame().unwrap() {
                timings.push((
                    frame.timing.pts_us,
                    frame.timing.duration_us,
                    frame.image.width,
                ));
                if timings.len() >= 6 {
                    break;
                }
            }
            eprintln!("{name}: info={:?} timings={timings:?}", probe.info);
            assert!(timings.len() >= 2, "{name} must decode multiple frames");
            assert!(timings[1].0 > timings[0].0 || timings[1].1 > 0);
        }
    }

    #[test]
    fn native_decoder_rewinds_and_repeats_timeline() {
        let path = fixture("tiny.mp4");
        let mut decoder = NativeDecoder::open(&path).unwrap();
        let mut first = Vec::new();
        while let Some(frame) = decoder.next_frame().unwrap() {
            first.push((frame.timing.pts_us, frame.timing.duration_us));
            if first.len() >= 6 {
                break;
            }
        }
        assert!(first.len() >= 2);
        decoder.rewind().unwrap();
        let mut second = Vec::new();
        while let Some(frame) = decoder.next_frame().unwrap() {
            second.push((frame.timing.pts_us, frame.timing.duration_us));
            if second.len() >= 6 {
                break;
            }
        }
        assert_eq!(first, second);
        assert_eq!(second[0].0, 0);
    }

    #[test]
    fn static_png_probe_is_not_animated_and_writes_native_poster() {
        let dir = std::env::temp_dir().join(format!("lugwall-media-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let still = dir.join("still.png");
        let img = image::RgbaImage::from_pixel(8, 6, image::Rgba([10, 20, 30, 255]));
        img.save(&still).unwrap();
        let still_probe = probe(&still).unwrap();
        assert!(!still_probe.animated);
        assert_eq!((still_probe.info.width, still_probe.info.height), (8, 6));
        let gif = fixture("two_frame.gif");
        let gif_probe = probe(&gif).unwrap();
        assert!(gif_probe.animated);
        assert!(!still_probe.animated);
        let (info, first) = first_frame(&gif).unwrap();
        assert_eq!((info.width, info.height), (32, 24));
        assert_eq!((first.width, first.height), (32, 24));
        let thumb = write_palette_thumb(&dir, &gif, &gif_probe.first).unwrap();
        let thumb_img = image::open(&thumb).unwrap();
        assert!(thumb_img.width() <= 160 && thumb_img.height() <= 160);
        let poster = write_poster(&dir, &gif, gif_probe.first).unwrap();
        assert!(poster.is_file());
        let decoded = image::open(&poster).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (32, 24));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

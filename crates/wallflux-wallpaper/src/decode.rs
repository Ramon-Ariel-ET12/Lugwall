//! Still-image decoding and cover-fit scaling.
//!
//! Original implementation built on the `image` crate. Decoded pixels are RGBA
//! bytes (`Decoded`); the compositor backend converts to its native format.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot decode {path}: {detail}")]
    Decode { path: String, detail: String },
    #[error("image {path} too large: {pixels} pixels")]
    TooLarge { path: String, pixels: u64 },
}

/// True when `path` should be handed to the external player (GIF or video).
pub fn is_animated(path: &str) -> bool {
    wallflux_core::is_animated_media(Path::new(path))
}

/// Decoded still image in the compositor's byte order: ARGB8888
/// little-endian, i.e. B,G,R,A in memory.
///
/// The whole presentation path (cover-fit, transitions, SHM write) is
/// byte-order agnostic, so converting once at decode time removes a full-frame
/// R/B swap from every animation frame. Palette sampling reads the source file
/// itself and is unaffected.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Max decoded pixels (prevents accidental multi-hundred-megapixel decodes).
pub const MAX_PIXELS: u64 = 64_000_000;
/// Max encoded image bytes read into memory.
pub const MAX_ENCODED_BYTES: u64 = 64 * 1024 * 1024;

/// Checked frame byte count for any backend. Rejects zero and absurd sizes.
pub(crate) fn checked_frame_bytes(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err(format!("invalid frame size {width}x{height}"));
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "frame dimensions overflow".to_string())?;
    if pixels > MAX_PIXELS {
        return Err(format!(
            "frame {width}x{height} exceeds the {MAX_PIXELS}-pixel limit"
        ));
    }
    usize::try_from(
        pixels
            .checked_mul(4)
            .ok_or_else(|| "frame bytes overflow".to_string())?,
    )
    .map_err(|_| "frame bytes do not fit in memory".to_string())
}

/// Validate a still image without decoding its pixels: the file must be
/// readable, within the encoded-size cap, have a supported format and be
/// within the pixel limits. Used by batch assignment so an invalid entry
/// rejects the whole batch before anything is persisted or painted.
pub fn validate(path: &str) -> Result<(), DecodeError> {
    let file = std::fs::File::open(path).map_err(|source| DecodeError::Read {
        path: path.to_string(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| DecodeError::Read {
        path: path.to_string(),
        source,
    })?;
    if meta.len() > MAX_ENCODED_BYTES {
        return Err(DecodeError::Read {
            path: path.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "encoded image is {} bytes (limit {MAX_ENCODED_BYTES})",
                    meta.len()
                ),
            ),
        });
    }
    let (width, height) = image::ImageReader::new(std::io::BufReader::new(file))
        .with_guessed_format()
        .map_err(|e| DecodeError::Decode {
            path: path.to_string(),
            detail: e.to_string(),
        })?
        .into_dimensions()
        .map_err(|e| DecodeError::Decode {
            path: path.to_string(),
            detail: e.to_string(),
        })?;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| DecodeError::Decode {
            path: path.to_string(),
            detail: "image dimensions overflow".into(),
        })?;
    check_pixels(pixels, path)?;
    checked_frame_bytes(width, height).map_err(|detail| DecodeError::Decode {
        path: path.to_string(),
        detail,
    })?;
    Ok(())
}

/// Decode a still image file into RGBA.
pub fn load(path: &str) -> Result<Arc<Decoded>, DecodeError> {
    let file = std::fs::File::open(path).map_err(|source| DecodeError::Read {
        path: path.to_string(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| DecodeError::Read {
        path: path.to_string(),
        source,
    })?;
    if meta.len() > MAX_ENCODED_BYTES {
        return Err(DecodeError::Read {
            path: path.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "encoded image is {} bytes (limit {MAX_ENCODED_BYTES})",
                    meta.len()
                ),
            ),
        });
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ENCODED_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|source| DecodeError::Read {
            path: path.to_string(),
            source,
        })?;
    if bytes.len() as u64 > MAX_ENCODED_BYTES {
        return Err(DecodeError::Read {
            path: path.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("encoded image exceeds {MAX_ENCODED_BYTES} bytes"),
            ),
        });
    }
    decode_bytes(&bytes, path)
}

fn decode_bytes(bytes: &[u8], path: &str) -> Result<Arc<Decoded>, DecodeError> {
    let fail = |e: &dyn std::fmt::Display| DecodeError::Decode {
        path: path.to_string(),
        detail: e.to_string(),
    };
    if bytes.len() as u64 > MAX_ENCODED_BYTES {
        return Err(fail(&format!(
            "encoded image exceeds {MAX_ENCODED_BYTES} bytes"
        )));
    }
    let reader = || {
        image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| fail(&e))
    };
    // Read the dimensions from the header *before* decoding: checking after
    // `load_from_memory` only rejected an image once its full RGBA buffer
    // (potentially gigabytes) had already been allocated.
    let (width, height) = reader()?.into_dimensions().map_err(|e| fail(&e))?;
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| DecodeError::Decode {
            path: path.to_string(),
            detail: "image dimensions overflow".into(),
        })?;
    check_pixels(pixels, path)?;
    checked_frame_bytes(width, height).map_err(|detail| DecodeError::Decode {
        path: path.to_string(),
        detail,
    })?;
    let img = reader()?.decode().map_err(|e| fail(&e))?;
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    let mut bytes = rgba.into_raw();
    let expected = checked_frame_bytes(width, height).map_err(|detail| DecodeError::Decode {
        path: path.to_string(),
        detail,
    })?;
    if bytes.len() != expected {
        return Err(fail(&"decoded buffer size does not match dimensions"));
    }
    to_backend_order(&mut bytes);
    Ok(Arc::new(Decoded {
        width,
        height,
        rgba: bytes,
    }))
}

fn check_pixels(pixels: u64, path: &str) -> Result<(), DecodeError> {
    if pixels > MAX_PIXELS {
        return Err(DecodeError::TooLarge {
            path: path.to_string(),
            pixels,
        });
    }
    Ok(())
}

/// Swap R and B in place, converting RGBA to the compositor's ARGB8888
/// (BGRA in memory) layout.
fn to_backend_order(bytes: &mut [u8]) {
    let (pixels, rest) = bytes.as_chunks_mut::<4>();
    debug_assert!(rest.is_empty(), "RGBA buffers are whole pixels");
    for px in pixels {
        px.swap(0, 2);
    }
}

/// Scale `src` to fill `dst_w`×`dst_h` exactly (cover): resize so the smaller
/// ratio covers, then center-crop. Returns RGBA bytes.
pub fn cover_fit(src: &Decoded, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let filter = if dst_w >= src.width || dst_h >= src.height {
        // Lanczos3 keeps detail when a small wallpaper is scaled up to a large
        // output; bilinear visibly softens it.
        image::imageops::FilterType::Lanczos3
    } else {
        image::imageops::FilterType::Triangle
    };
    cover_fit_with(src, dst_w, dst_h, filter)
}

/// Cover-fit with an explicit resize filter.
fn cover_fit_with(
    src: &Decoded,
    dst_w: u32,
    dst_h: u32,
    filter: image::imageops::FilterType,
) -> Vec<u8> {
    if dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let Ok(out_bytes) = checked_frame_bytes(dst_w, dst_h) else {
        return Vec::new();
    };
    if src.width == 0 || src.height == 0 {
        return vec![0; out_bytes];
    }
    let Some(src_bytes) = checked_frame_bytes(src.width, src.height).ok() else {
        return Vec::new();
    };
    if src.width != dst_w || src.height != dst_h {
        // Validate the decoded buffer before `RgbaImage::from_raw` can panic.
        if src.rgba.len() != src_bytes {
            return Vec::new();
        }
    }
    // Native resolution (the common case for a 1080p wallpaper on a 1080p
    // output): copy the pixels. Resampling an identity transform through
    // Lanczos3 was the most expensive step of a switch — it allocated ~48 MB of
    // float intermediates per frame and left the allocator holding them.
    if src.width == dst_w && src.height == dst_h {
        return src.rgba.clone();
    }
    let img: image::RgbaImage =
        match image::RgbaImage::from_raw(src.width, src.height, src.rgba.clone()) {
            Some(img) => img,
            None => return Vec::new(),
        };
    // Crop the source to the target aspect ratio first, then resize that view
    // straight to the target: one resize instead of resize-then-crop (which
    // produced a full intermediate image and a second full-frame copy).
    let scale = (dst_w as f64 / src.width as f64).max(dst_h as f64 / src.height as f64);
    let crop_w = ((dst_w as f64 / scale).round() as u32).clamp(1, src.width);
    let crop_h = ((dst_h as f64 / scale).round() as u32).clamp(1, src.height);
    let x = (src.width - crop_w) / 2;
    let y = (src.height - crop_h) / 2;
    // `imageops::resize` needs an owned view (a `SubImage` does not implement
    // `GenericImageView` in this `image` version), so the crop is materialised.
    // `SubImage` derefs to `SubImageInner`, which implements
    // `GenericImageView`; resizing the view avoids materialising the crop
    // (one full-frame copy per non-native fit).
    let cropped = image::imageops::crop_imm(&img, x, y, crop_w, crop_h);
    let out = image::imageops::resize(&*cropped, dst_w, dst_h, filter).into_raw();
    if dst_w > src.width || dst_h > src.height {
        // A Lanczos upscale works on f32 buffers (~24 MB at 1080p). The
        // allocator keeps those pages resident, which showed up as ~50 MB per
        // wallpaper in the daemon's RSS. Hand them back once the frame exists.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        unsafe {
            libc::malloc_trim(0)
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, px: [u8; 4]) -> Decoded {
        Decoded {
            width: w,
            height: h,
            rgba: (0..w * h).flat_map(|_| px).collect(),
        }
    }

    #[test]
    fn animated_detection() {
        assert!(is_animated("/v/clip.mp4"));
        assert!(is_animated("/v/anim.GIF"));
        assert!(is_animated("/v/movie.webm"));
        assert!(!is_animated("/w/photo.jpg"));
        assert!(!is_animated("/w/photo.png"));
        assert!(!is_animated("/w/noext"));
    }

    #[test]
    fn cover_exact_size() {
        let src = solid(400, 300, [10, 20, 30, 255]);
        let out = cover_fit(&src, 1920, 1080);
        assert_eq!(out.len(), 1920 * 1080 * 4);
        // Cover-fit preserves the engine's B,G,R,A byte order; only decode
        // converts from RGBA.
        assert_eq!(&out[0..4], &[10, 20, 30, 255]);
    }

    /// At native resolution the pixels must pass through untouched: resampling
    /// an identity transform softened the wallpaper and cost ~48 MB of float
    /// intermediates per frame.
    #[test]
    fn cover_identity_is_lossless() {
        let mut rgba = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64u32 {
            for x in 0..64u32 {
                let v = if (x / 2 + y / 2) % 2 == 0 { 255 } else { 0 };
                rgba.extend_from_slice(&[v, (x * 4) as u8, (y * 4) as u8, 255]);
            }
        }
        let src = Decoded {
            width: 64,
            height: 64,
            rgba: rgba.clone(),
        };
        let out = cover_fit(&src, 64, 64);
        assert_eq!(out, rgba, "identity cover_fit must not resample");
    }

    /// Wide sources are centre-cropped to the target aspect ratio.
    #[test]
    fn cover_crops_to_the_target_aspect() {
        let mut rgba = Vec::new();
        for _y in 0..100u32 {
            for x in 0..300u32 {
                let c = match x / 100 {
                    0 => [255, 0, 0, 255],
                    1 => [0, 255, 0, 255],
                    _ => [0, 0, 255, 255],
                };
                rgba.extend_from_slice(&c);
            }
        }
        let src = Decoded {
            width: 300,
            height: 100,
            rgba,
        };
        let out = cover_fit(&src, 100, 100);
        assert_eq!(out.len(), 100 * 100 * 4);
        // The centre third (green) fills the square.
        assert_eq!(&out[0..4], &[0, 255, 0, 255]);
        let last = (100 * 100 - 1) * 4;
        assert_eq!(&out[last..last + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn cover_empty_guards() {
        let src = solid(0, 0, [0, 0, 0, 0]);
        assert_eq!(cover_fit(&src, 8, 8).len(), 8 * 8 * 4);
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(decode_bytes(b"not an image", "x.jpg").is_err());
    }

    /// The size guard must run on the header, not after a full decode.
    #[test]
    fn decodes_are_capped_by_pixel_count() {
        assert!(check_pixels(MAX_PIXELS, "ok.png").is_ok());
        assert!(matches!(
            check_pixels(MAX_PIXELS + 1, "huge.png"),
            Err(DecodeError::TooLarge { .. })
        ));
    }

    #[test]
    fn decode_png_roundtrip() {
        // 2x2 red PNG generated in-memory.
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        let d = decode_bytes(&buf, "red.png").unwrap();
        assert_eq!((d.width, d.height), (2, 2));
        // Red (255,0,0) in RGBA is stored as B,G,R,A = (0,0,255,255).
        assert_eq!(&d.rgba[0..4], &[0, 0, 255, 255]);
    }
}

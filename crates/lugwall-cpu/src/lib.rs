//! CPU rendering backend for Lugwall.
//!
//! Owns the software pixel path: cover-fit scaling and per-effect transition
//! rendering. `lugwall-wallpaper` owns media decoding, frame storage, pacing
//! and presentation; its `CpuRenderer` adapter calls the operations here. The
//! GPU backend (`lugwall-gpu`) implements the same [`Transition`] semantics
//! through shared contract types in `lugwall-core`.

mod transition;

pub use transition::Transition;

use lugwall_core::checked_frame_bytes;

/// Scale a packed BGRA frame to fill `dst_w`×`dst_h` exactly (cover): resize
/// so the smaller ratio covers, then center-crop. Returns BGRA bytes or an
/// empty vector for an invalid request size/source buffer.
pub fn cover_fit_bgra(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let filter = if dst_w >= src_w || dst_h >= src_h {
        image::imageops::FilterType::Lanczos3
    } else {
        image::imageops::FilterType::Triangle
    };
    if dst_w == 0 || dst_h == 0 {
        return Vec::new();
    }
    let Ok(out_bytes) = checked_frame_bytes(dst_w, dst_h) else {
        return Vec::new();
    };
    if src_w == 0 || src_h == 0 {
        return vec![0; out_bytes];
    }
    let Some(src_bytes) = checked_frame_bytes(src_w, src_h).ok() else {
        return Vec::new();
    };
    if src.len() != src_bytes {
        return Vec::new();
    }
    if src_w == dst_w && src_h == dst_h {
        return src.to_vec();
    }
    let Some(img) = image::RgbaImage::from_raw(src_w, src_h, src.to_vec()) else {
        return Vec::new();
    };
    let scale = (dst_w as f64 / src_w as f64).max(dst_h as f64 / src_h as f64);
    let crop_w = ((dst_w as f64 / scale).round() as u32).clamp(1, src_w);
    let crop_h = ((dst_h as f64 / scale).round() as u32).clamp(1, src_h);
    let x = (src_w - crop_w) / 2;
    let y = (src_h - crop_h) / 2;
    let cropped = image::imageops::crop_imm(&img, x, y, crop_w, crop_h);
    let out = image::imageops::resize(&*cropped, dst_w, dst_h, filter).into_raw();
    if dst_w > src_w || dst_h > src_h {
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

    #[test]
    fn cover_fit_handles_identity_crop_and_invalid_sizes() {
        let src = vec![128u8; 8 * 6 * 4];
        assert_eq!(cover_fit_bgra(&src, 8, 6, 8, 6).len(), 8 * 6 * 4);
        assert_eq!(cover_fit_bgra(&src, 8, 6, 4, 3).len(), 4 * 3 * 4);
        assert_eq!(cover_fit_bgra(&src, 8, 6, 0, 3).len(), 0);
        let mut short = src.clone();
        short.pop();
        assert!(cover_fit_bgra(&short, 8, 6, 4, 3).is_empty());
    }
}

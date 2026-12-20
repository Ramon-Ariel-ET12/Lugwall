//! Media classification hints shared by the engines.
//!
//! The wallpaper engine performs its own native decoder probe to decide whether
//! media is animated and which frames it contains; extension hints are used for
//! missing paths and for the palette engine's direct video sampling.

use std::path::Path;

/// What kind of media a wallpaper path is, by extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// A still image (PNG, JPEG, …).
    Image,
    /// An animated GIF: decoded natively by the wallpaper engine; the first
    /// frame is used for palettes.
    Gif,
    /// A video container: decoded natively by the wallpaper engine; the palette
    /// engine can sample a first frame for direct CLI generation.
    Video,
}

/// Video extensions (lowercase, without the dot).
const VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "avi", "mov", "m4v"];

/// Classify `path` by its extension. Unknown or missing extensions are stills.
pub fn media_kind(path: &Path) -> MediaKind {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext == "gif" {
        MediaKind::Gif
    } else if VIDEO_EXTS.contains(&ext.as_str()) {
        MediaKind::Video
    } else {
        MediaKind::Image
    }
}

/// Extension-based animated hint used when no native probe is available.
pub fn is_animated_media(path: &Path) -> bool {
    !matches!(media_kind(path), MediaKind::Image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_extension() {
        for (path, kind) in [
            ("/w/a.png", MediaKind::Image),
            ("/w/a.JPG", MediaKind::Image),
            ("/w/a", MediaKind::Image),
            ("/w/a.gif", MediaKind::Gif),
            ("/w/a.mp4", MediaKind::Video),
            ("/w/a.WEBM", MediaKind::Video),
        ] {
            assert_eq!(media_kind(Path::new(path)), kind, "{path}");
        }
        assert!(is_animated_media(Path::new("a.gif")));
        assert!(!is_animated_media(Path::new("a.png")));
    }
}

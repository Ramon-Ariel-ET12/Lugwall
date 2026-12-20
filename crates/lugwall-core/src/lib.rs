//! Shared foundation for Lugwall: configuration, XDG paths and the few domain
//! types both engines need.
//!
//! Nothing here knows how to paint a wallpaper or build a palette. The two
//! engines ([`lugwall_wallpaper`] and [`lugwall_colors`]) depend on this crate;
//! it depends on neither of them.

pub mod cancel;
pub mod config;
pub mod media;
pub mod paths;
pub mod render;

pub use config::{
    Config, ConfigError, EasingKind, GraphicsKind, GraphicsSection, PaletteSection,
    TemplateSection, ThemeSection, TransitionKind, VariantMode, WallpaperSection,
};
pub use media::{is_animated_media, media_kind, MediaKind};
pub use paths::{
    cache_dir, config_dir, config_path, expand_home, palette_cache_dir, palette_json_path,
    resolve_path, state_path, system_template_dirs, user_templates_dir,
};
pub use render::{
    checked_frame_bytes, direction_for, ease, Direction, Easing, Effect, TransitionSpec,
};

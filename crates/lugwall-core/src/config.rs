//! The single TOML configuration file.
//!
//! One file (`$XDG_CONFIG_HOME/lugwall/config.toml`) configures both engines
//! and the files Lugwall writes. Every key is optional and falls back to the
//! documented default, so a two-line configuration is valid.
//!
//! Lugwall knows no desktop technologies: a theme file is a
//! `[templates.<name>]` entry that says where the template lives and where the
//! rendered result goes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use crate::paths;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse config file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("invalid value for {key}: {detail}")]
    Invalid { key: String, detail: String },
    #[error("cannot persist config file {path}: {detail}")]
    Persist { path: PathBuf, detail: String },
}

impl ConfigError {
    fn invalid(key: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Invalid {
            key: key.into(),
            detail: detail.into(),
        }
    }
}

/// Workspace-switch animation of the wallpaper engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TransitionKind {
    #[default]
    Slide,
    Fade,
    #[serde(alias = "cut")]
    None,
    Zoom,
    Blur,
    Wipe,
    #[serde(alias = "circular")]
    Circle,
    Split,
}

impl TransitionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Slide => "slide",
            Self::Fade => "fade",
            Self::None => "none",
            Self::Zoom => "zoom",
            Self::Blur => "blur",
            Self::Wipe => "wipe",
            Self::Circle => "circle",
            Self::Split => "split",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "slide" => Some(Self::Slide),
            "fade" => Some(Self::Fade),
            "none" | "cut" => Some(Self::None),
            "zoom" => Some(Self::Zoom),
            "blur" => Some(Self::Blur),
            "wipe" => Some(Self::Wipe),
            "circle" | "circular" => Some(Self::Circle),
            "split" => Some(Self::Split),
            _ => None,
        }
    }
}

/// Progress curve used by the wallpaper transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum EasingKind {
    Linear,
    EaseIn,
    EaseOut,
    #[default]
    EaseInOut,
}

impl EasingKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::EaseIn => "ease-in",
            Self::EaseOut => "ease-out",
            Self::EaseInOut => "ease-in-out",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "linear" => Some(Self::Linear),
            "ease-in" | "ease_in" | "easein" => Some(Self::EaseIn),
            "ease-out" | "ease_out" | "easeout" => Some(Self::EaseOut),
            "ease-in-out" | "ease_in_out" | "easeinout" => Some(Self::EaseInOut),
            _ => None,
        }
    }
}

/// Graphics execution backend for wallpaper rendering.
///
/// `Auto` prefers hardware acceleration only when the complete path can stay
/// on the GPU (rendering and DMA-BUF presentation); `Cpu` never initializes a
/// GPU; `Gpu` requires a hardware GPU and reports a clear error when it cannot
/// be initialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GraphicsKind {
    #[default]
    Auto,
    Cpu,
    Gpu,
}

impl GraphicsKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "cpu" => Some(Self::Cpu),
            "gpu" => Some(Self::Gpu),
            _ => None,
        }
    }
}

/// Hardware acceleration selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(default)]
pub struct GraphicsSection {
    /// auto | cpu | gpu
    pub backend: GraphicsKind,
}

/// Which palette variant a generated theme uses.
///
/// `Auto` follows the wallpaper (a dark image yields the dark assignments);
/// `Dark`/`Light` force one variant regardless of the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VariantMode {
    #[default]
    Auto,
    Dark,
    Light,
}

impl VariantMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WallpaperSection {
    /// Where per-monitor assignment files live. `None` means
    /// `$XDG_CONFIG_HOME/lugwall/wallpapers`.
    pub dir: Option<PathBuf>,
    /// Decode threads at startup. 0 = one per CPU.
    pub preload_threads: usize,
    pub transition: TransitionKind,
    /// Animation length in milliseconds (clamped to 50..2000).
    pub duration_ms: u64,
    /// Progress curve applied to the transition.
    pub easing: EasingKind,
}

impl Default for WallpaperSection {
    fn default() -> Self {
        Self {
            dir: None,
            preload_threads: 0,
            transition: TransitionKind::default(),
            // The visible animation length in milliseconds. A config file
            // without this key inherits 600 ms; explicit values are preserved.
            duration_ms: 600,
            easing: EasingKind::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PaletteSection {
    /// Scheme variant, e.g. "vibrant". Empty = engine default.
    pub scheme: String,
    /// -1.0..=1.0 tonal spread adjustment.
    pub contrast: f64,
    /// Cache generated palettes by image content.
    pub cache: bool,
}

impl Default for PaletteSection {
    fn default() -> Self {
        Self {
            scheme: String::new(),
            contrast: 0.0,
            cache: true,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ThemeSection {
    /// Which palette variant (light or dark) a generated theme uses.
    pub variant_mode: VariantMode,
    /// Where the user's template copies live. `None` means
    /// `$XDG_CONFIG_HOME/lugwall/templates` (or `$LUGWALL_TEMPLATES_DIR`).
    pub templates_dir: Option<PathBuf>,
}

/// One `[templates.<name>]` entry: a source template, a destination, and the
/// optional hooks around the write.
///
/// `name` is a label and the lookup key for the template file. Lugwall has no
/// list of known template names: any UTF-8 text file can be a template.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TemplateSection {
    /// Source template. Empty = resolved by name: the user template directory
    /// first, then the system-wide defaults.
    #[serde(deserialize_with = "optional_path")]
    pub input_path: Option<PathBuf>,
    /// Rendered destination. Empty = include-only partial (never written).
    #[serde(deserialize_with = "optional_path")]
    pub output_path: Option<PathBuf>,
    /// Render order (lower runs first; ties by name).
    pub index: i32,
    /// Rewrite in place, keeping the inode, so a file watcher keeps its watch.
    pub in_place: bool,
    /// `sh -c` command run before the write, when the bytes changed.
    pub pre_hook: Option<String>,
    /// `sh -c` command run after the write, when the bytes changed.
    pub post_hook: Option<String>,
}

/// `""` is an absent path, not a path named "".
fn optional_path<'de, D>(deserializer: D) -> Result<Option<PathBuf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from))
}

/// Where each value came from, for `lugwall config get`.
#[derive(Debug, Clone, Default)]
struct Provenance {
    file_keys: BTreeSet<String>,
    env_keys: BTreeSet<String>,
}

/// Root of `config.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub wallpaper: WallpaperSection,
    #[serde(default)]
    pub graphics: GraphicsSection,
    #[serde(default)]
    pub palette: PaletteSection,
    #[serde(default)]
    pub theme: ThemeSection,
    /// The files Lugwall renders, keyed by template name.
    #[serde(default)]
    pub templates: BTreeMap<String, TemplateSection>,
    #[serde(skip)]
    provenance: Provenance,
    /// Directory of the loaded `config.toml`; relative paths resolve against it.
    #[serde(skip)]
    base_dir: PathBuf,
}

/// Dotted keys present in a TOML document (for provenance).
fn file_keys(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Ok(value) = text.parse::<toml::Value>() else {
        return out;
    };
    fn walk(prefix: &str, value: &toml::Value, out: &mut BTreeSet<String>) {
        if let toml::Value::Table(table) = value {
            for (key, value) in table {
                let dotted = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                out.insert(dotted.clone());
                walk(&dotted, value, out);
            }
        }
    }
    walk("", &value, &mut out);
    out
}

impl Config {
    /// Standard location: `$LUGWALL_CONFIG`, else
    /// `$XDG_CONFIG_HOME/lugwall/config.toml`.
    pub fn default_path() -> PathBuf {
        paths::config_path()
    }

    /// Load from `path`, or return defaults when the file does not exist.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source: e,
                })
            }
        };
        let mut cfg: Self = toml::from_str(&text).map_err(|source| ConfigError::Parse {
            path: path.to_path_buf(),
            source,
        })?;
        cfg.provenance.file_keys = file_keys(&text);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                cfg.base_dir = parent.to_path_buf();
            }
        }
        let raw_duration = cfg.wallpaper.duration_ms;
        cfg.wallpaper.duration_ms = raw_duration.clamp(50, 2000);
        if cfg.wallpaper.duration_ms != raw_duration {
            eprintln!(
                "lugwall: warning: wallpaper.duration_ms={raw_duration} is outside 50..2000; using {} ms",
                cfg.wallpaper.duration_ms
            );
        }
        cfg.normalize_paths();
        cfg.apply_env();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load from the standard location.
    pub fn load_default() -> Result<Self, ConfigError> {
        Self::load(&Self::default_path())
    }

    /// Expand `~` and resolve relative paths against the config directory
    /// exactly once, so every consumer sees the same absolute path (a relative
    /// `[wallpaper] dir` used to resolve against the process CWD, which differs
    /// between the daemon and a CLI run).
    fn normalize_paths(&mut self) {
        if let Some(dir) = &self.wallpaper.dir {
            let base = self.base_dir();
            self.wallpaper.dir =
                (!dir.as_os_str().is_empty()).then(|| paths::resolve_path(&base, dir));
        }
        if let Some(dir) = &self.theme.templates_dir {
            let base = self.base_dir();
            self.theme.templates_dir =
                (!dir.as_os_str().is_empty()).then(|| paths::resolve_path(&base, dir));
        }
        let specs: Vec<(String, Option<PathBuf>, Option<PathBuf>)> = self
            .templates
            .iter()
            .map(|(n, s)| (n.clone(), s.input_path.clone(), s.output_path.clone()))
            .collect();
        for (name, input, output) in specs {
            let base = self.base_dir();
            let Some(spec) = self.templates.get_mut(&name) else {
                continue;
            };
            spec.input_path = input.map(|p| paths::resolve_path(&base, &p));
            spec.output_path = output.map(|p| paths::resolve_path(&base, &p));
        }
    }

    /// Absolute anchor for relative paths: the directory holding the loaded
    /// `config.toml`, else the standard Lugwall config directory.
    pub fn config_dir(&self) -> PathBuf {
        if self.base_dir.as_os_str().is_empty() {
            paths::config_dir()
        } else {
            self.base_dir.clone()
        }
    }

    fn base_dir(&self) -> PathBuf {
        self.config_dir()
    }

    /// The user template directory: `$LUGWALL_TEMPLATES_DIR`,
    /// `[theme] templates_dir`, else `$XDG_CONFIG_HOME/lugwall/templates`.
    pub fn templates_dir(&self) -> PathBuf {
        if let Some(v) = std::env::var_os("LUGWALL_TEMPLATES_DIR") {
            let path = paths::expand_home_path(&PathBuf::from(v));
            if path.is_absolute() {
                return path;
            }
        }
        self.theme
            .templates_dir
            .clone()
            .unwrap_or_else(paths::user_templates_dir)
    }

    /// System-wide template directories (canonical default examples).
    pub fn system_template_dirs(&self) -> Vec<PathBuf> {
        paths::system_template_dirs()
    }

    /// Where per-monitor assignment files are stored.
    pub fn wallpapers_dir(&self) -> PathBuf {
        self.wallpaper
            .dir
            .clone()
            .unwrap_or_else(paths::wallpapers_dir)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if !(-1.0..=1.0).contains(&self.palette.contrast) {
            return Err(ConfigError::invalid(
                "palette.contrast",
                format!("expected -1.0..=1.0, got {}", self.palette.contrast),
            ));
        }
        for (name, spec) in &self.templates {
            if name.trim().is_empty() {
                return Err(ConfigError::invalid("templates", "empty template name"));
            }
            // A name is also the lookup key for a template file, so a path-like
            // one is refused unless the entry names its own input file.
            if spec.input_path.is_none() && !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return Err(ConfigError::invalid(
                    format!("templates.{name}"),
                    "template names without input_path may only contain letters, digits and _",
                ));
            }
        }
        Ok(())
    }

    /// Apply `$LUGWALL_*` overrides on top of the file.
    ///
    /// Supported: `LUGWALL_TRANSITION`, `LUGWALL_EASING`,
    /// `LUGWALL_GRAPHICS_BACKEND`, `LUGWALL_VARIANT_MODE`,
    /// `LUGWALL_WALLPAPER_DIR` (`LUGWALL_CONFIG` picks the file itself,
    /// `LUGWALL_TEMPLATES_DIR` the user template directory). A bad value is
    /// reported, not silently ignored.
    pub fn apply_env(&mut self) {
        let env = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        if let Some(v) = env("LUGWALL_TRANSITION") {
            match TransitionKind::parse(&v) {
                Some(kind) => {
                    self.wallpaper.transition = kind;
                    self.provenance
                        .env_keys
                        .insert("wallpaper.transition".into());
                }
                None => eprintln!(
                    "lugwall: ignoring LUGWALL_TRANSITION={v:?} (expected slide|fade|zoom|blur|wipe|circle|split|none)"
                ),
            }
        }
        if let Some(v) = env("LUGWALL_EASING") {
            match EasingKind::parse(&v) {
                Some(easing) => {
                    self.wallpaper.easing = easing;
                    self.provenance.env_keys.insert("wallpaper.easing".into());
                }
                None => eprintln!(
                    "lugwall: ignoring LUGWALL_EASING={v:?} (expected linear|ease-in|ease-out|ease-in-out)"
                ),
            }
        }
        if let Some(v) = env("LUGWALL_DURATION_MS") {
            match v.trim().parse::<u64>() {
                Ok(ms) if (50..=2000).contains(&ms) => {
                    self.wallpaper.duration_ms = ms;
                    self.provenance
                        .env_keys
                        .insert("wallpaper.duration_ms".into());
                }
                _ => eprintln!(
                    "lugwall: ignoring LUGWALL_DURATION_MS={v:?} (expected an integer in 50..2000)"
                ),
            }
        }
        if let Some(v) = env("LUGWALL_GRAPHICS_BACKEND") {
            match GraphicsKind::parse(&v) {
                Some(kind) => {
                    self.graphics.backend = kind;
                    self.provenance.env_keys.insert("graphics.backend".into());
                }
                None => eprintln!(
                    "lugwall: ignoring LUGWALL_GRAPHICS_BACKEND={v:?} (expected auto|cpu|gpu)"
                ),
            }
        }
        if let Some(v) = env("LUGWALL_VARIANT_MODE") {
            match VariantMode::parse(&v) {
                Some(mode) => {
                    self.theme.variant_mode = mode;
                    self.provenance.env_keys.insert("theme.variant_mode".into());
                }
                None => eprintln!(
                    "lugwall: ignoring LUGWALL_VARIANT_MODE={v:?} (expected auto|dark|light)"
                ),
            }
        }
        if let Some(v) = std::env::var_os("LUGWALL_WALLPAPER_DIR") {
            if !v.is_empty() {
                self.wallpaper.dir = Some(paths::expand_home_path(&PathBuf::from(v)));
                self.provenance.env_keys.insert("wallpaper.dir".into());
            }
        }
    }

    /// Atomically persist the runtime animation choices in `config.toml`.
    ///
    /// The file is edited as a TOML document, not regenerated from `Config`,
    /// so comments, formatting, template sections and unrelated user keys are
    /// preserved. A missing file is created with only `[wallpaper]`. The
    /// replacement is written to a sibling temporary file and renamed so a
    /// crash can never leave a truncated configuration behind.
    pub fn persist_wallpaper_animation(
        path: &Path,
        transition: TransitionKind,
        duration_ms: u64,
        easing: EasingKind,
    ) -> Result<(), ConfigError> {
        let duration_ms = duration_ms.clamp(50, 2000);
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(ConfigError::Persist {
                    path: path.to_path_buf(),
                    detail: format!("cannot read existing file: {e}"),
                })
            }
        };
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|e| ConfigError::Persist {
            path: path.to_path_buf(),
            detail: format!("existing file is not valid TOML: {e}"),
        })?;
        if !doc.contains_key("wallpaper") {
            doc["wallpaper"] = toml_edit::table();
        }
        let table = doc
            .get_mut("wallpaper")
            .and_then(toml_edit::Item::as_table_mut)
            .ok_or_else(|| ConfigError::Persist {
                path: path.to_path_buf(),
                detail: "existing 'wallpaper' key is not a table".into(),
            })?;
        table["transition"] = toml_edit::value(transition.as_str());
        table["duration_ms"] = toml_edit::value(duration_ms as i64);
        table["easing"] = toml_edit::value(easing.as_str());

        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent).map_err(|e| ConfigError::Persist {
                path: path.to_path_buf(),
                detail: format!("cannot create config directory: {e}"),
            })?;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml");
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
        if let Err(e) = std::fs::write(&tmp, doc.to_string()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(ConfigError::Persist {
                path: path.to_path_buf(),
                detail: format!("cannot write temporary file: {e}"),
            });
        }
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(ConfigError::Persist {
                path: path.to_path_buf(),
                detail: format!("cannot replace config file: {e}"),
            });
        }
        Ok(())
    }

    /// Flat `dotted.key -> (value, origin)` view for `lugwall config get`.
    /// Origin is `"env"`, `"file:<path>"`, or `"default"`.
    pub fn effective_view(&self, file: &Path) -> BTreeMap<String, (String, String)> {
        let file_label = format!("file:{}", file.display());
        let origin = |key: &str| -> String {
            if self.provenance.env_keys.contains(key) {
                "env".into()
            } else if self.provenance.file_keys.contains(key) {
                file_label.clone()
            } else {
                "default".into()
            }
        };
        let mut m = BTreeMap::new();
        let mut put = |k: &str, v: String| {
            m.insert(k.to_string(), (v, origin(k)));
        };
        put("wallpaper.dir", self.wallpapers_dir().display().to_string());
        put(
            "wallpaper.preload_threads",
            self.wallpaper.preload_threads.to_string(),
        );
        put(
            "wallpaper.duration_ms",
            self.wallpaper.duration_ms.to_string(),
        );
        put(
            "wallpaper.transition",
            self.wallpaper.transition.as_str().to_string(),
        );
        put(
            "wallpaper.easing",
            self.wallpaper.easing.as_str().to_string(),
        );
        put(
            "graphics.backend",
            self.graphics.backend.as_str().to_string(),
        );
        put(
            "palette.scheme",
            if self.palette.scheme.is_empty() {
                "(default)".into()
            } else {
                self.palette.scheme.clone()
            },
        );
        put("palette.contrast", self.palette.contrast.to_string());
        put("palette.cache", self.palette.cache.to_string());
        put(
            "theme.variant_mode",
            self.theme.variant_mode.as_str().to_string(),
        );
        put(
            "theme.templates_dir",
            self.templates_dir().display().to_string(),
        );
        for (name, spec) in &self.templates {
            let key = format!("templates.{name}");
            let path = |p: &Option<PathBuf>| {
                p.as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "(by name)".into())
            };
            put(&format!("{key}.input_path"), path(&spec.input_path));
            put(&format!("{key}.output_path"), path(&spec.output_path));
            put(&format!("{key}.index"), spec.index.to_string());
            put(&format!("{key}.in_place"), spec.in_place.to_string());
            put(
                &format!("{key}.pre_hook"),
                spec.pre_hook.clone().unwrap_or_default(),
            );
            put(
                &format!("{key}.post_hook"),
                spec.post_hook.clone().unwrap_or_default(),
            );
        }
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Process env is shared with every other test in this binary.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn temp_config(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("wf-cfg-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        (dir, path)
    }

    #[test]
    fn missing_file_gives_defaults() {
        let cfg = Config::load(Path::new("/nonexistent/lugwall.toml")).unwrap();
        assert!(cfg.palette.cache);
        assert_eq!(cfg.wallpaper.transition, TransitionKind::Slide);
        assert_eq!(cfg.wallpaper.duration_ms, 600);
        assert_eq!(cfg.wallpaper.easing, EasingKind::EaseInOut);
        assert_eq!(cfg.theme.variant_mode, VariantMode::Auto);
        assert_eq!(cfg.graphics.backend, GraphicsKind::Auto);
    }

    #[test]
    fn graphics_backend_parses_and_validates() {
        for (text, kind) in [
            ("auto", GraphicsKind::Auto),
            ("cpu", GraphicsKind::Cpu),
            ("gpu", GraphicsKind::Gpu),
        ] {
            assert_eq!(GraphicsKind::parse(text), Some(kind), "{text}");
            let cfg: Config = toml::from_str(&format!("[graphics]\nbackend = \"{text}\"\n"))
                .unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(cfg.graphics.backend, kind);
            assert!(cfg.validate().is_ok(), "{text}");
        }
        assert!(toml::from_str::<Config>("[graphics]\nbackend = \"vulkan\"\n").is_err());
        let cfg: Config = toml::from_str("[wallpaper]\ntransition = \"fade\"\n").unwrap();
        assert_eq!(cfg.graphics.backend, GraphicsKind::Auto);
    }

    #[test]
    fn variant_mode_parses() {
        let cfg: Config = toml::from_str("[theme]\nvariant_mode = \"light\"\n").unwrap();
        assert_eq!(cfg.theme.variant_mode, VariantMode::Light);
        let cfg: Config = toml::from_str("[theme]\nvariant_mode = \"dark\"\n").unwrap();
        assert_eq!(cfg.theme.variant_mode, VariantMode::Dark);
        assert!(toml::from_str::<Config>("[theme]\nvariant_mode = \"daemon\"\n").is_err());
    }

    /// The removed `[daemon]`/`[palette] mode`/template-action keys must not
    /// break an old config file: unknown keys are ignored.
    #[test]
    fn legacy_keys_are_ignored() {
        let cfg: Config = toml::from_str(
            "[daemon]\nautostart_theme = false\n[palette]\nmode = \"auto\"\n\
             [theme]\nicons = true\n[templates.kde]\nout = \"x\"\nkdeglobals = \"Lugwall\"\n",
        )
        .unwrap();
        assert_eq!(cfg.theme.variant_mode, VariantMode::Auto);
        assert!(cfg.templates.contains_key("kde"));
    }

    #[test]
    fn partial_sections_keep_documented_defaults() {
        let cfg: Config = toml::from_str("[wallpaper]\ntransition = \"fade\"\n").unwrap();
        assert_eq!(cfg.wallpaper.transition, TransitionKind::Fade);
        assert_eq!(cfg.wallpaper.duration_ms, 600);
        assert_eq!(cfg.wallpaper.easing, EasingKind::EaseInOut);
        assert!(cfg.palette.cache);
        assert_eq!(cfg.palette.contrast, 0.0);
    }

    #[test]
    fn transitions_and_easing_parse() {
        for (text, kind) in [
            ("slide", TransitionKind::Slide),
            ("fade", TransitionKind::Fade),
            ("none", TransitionKind::None),
            ("cut", TransitionKind::None),
            ("zoom", TransitionKind::Zoom),
            ("blur", TransitionKind::Blur),
            ("wipe", TransitionKind::Wipe),
            ("circle", TransitionKind::Circle),
            ("circular", TransitionKind::Circle),
            ("split", TransitionKind::Split),
        ] {
            assert_eq!(TransitionKind::parse(text), Some(kind), "{text}");
            let cfg: Config = toml::from_str(&format!("[wallpaper]\ntransition = \"{text}\"\n"))
                .unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(cfg.wallpaper.transition, kind);
        }
        for (text, kind) in [
            ("linear", EasingKind::Linear),
            ("ease-in", EasingKind::EaseIn),
            ("ease-out", EasingKind::EaseOut),
            ("ease-in-out", EasingKind::EaseInOut),
        ] {
            assert_eq!(EasingKind::parse(text), Some(kind), "{text}");
            let cfg: Config = toml::from_str(&format!("[wallpaper]\neasing = \"{text}\"\n"))
                .unwrap_or_else(|e| panic!("{text}: {e}"));
            assert_eq!(cfg.wallpaper.easing, kind);
        }
        assert!(toml::from_str::<Config>("[wallpaper]\neasing = \"bounce\"\n").is_err());
    }

    #[test]
    fn contrast_out_of_range_rejected() {
        let cfg: Config = toml::from_str("[palette]\ncontrast = 2.0\n").unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn path_like_template_names_need_an_explicit_input() {
        let cfg: Config =
            toml::from_str("[templates.\"../evil\"]\ninput_path = \"/tmp/x.css\"\n").unwrap();
        assert!(cfg.validate().is_ok(), "explicit input_path is fine");
        let cfg: Config =
            toml::from_str("[templates.\"../evil\"]\noutput_path = \"/tmp/x\"\n").unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn template_paths_resolve_against_the_config_dir() {
        let (dir, path) = temp_config("tpl");
        std::fs::write(
            &path,
            "[templates.gtk3]\ninput_path = \"mine/gtk3.css\"\n\
             [templates.waybar]\ninput_path = \"~/wb.css\"\noutput_path = \"/tmp/wb.css\"\nindex = 2\n\
             in_place = true\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(
            cfg.templates["gtk3"].input_path.as_deref(),
            Some(dir.join("mine/gtk3.css").as_path())
        );
        assert_eq!(cfg.templates["gtk3"].output_path, None);
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            cfg.templates["waybar"].input_path,
            Some(PathBuf::from(&home).join("wb.css"))
        );
        assert_eq!(cfg.templates["waybar"].index, 2);
        assert!(cfg.templates["waybar"].in_place);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_paths_are_absent() {
        let cfg: Config =
            toml::from_str("[templates.p]\ninput_path = \"\"\noutput_path = \"  \"\n").unwrap();
        assert_eq!(cfg.templates["p"].input_path, None);
        assert_eq!(cfg.templates["p"].output_path, None);
    }

    #[test]
    fn config_paths_expand_home() {
        let (dir, path) = temp_config("tilde");
        std::fs::write(
            &path,
            "[wallpaper]\ndir = \"~/Walls\"\n[theme]\ntemplates_dir = \"~/tpl\"\n",
        )
        .unwrap();
        let cfg = Config::load(&path).unwrap();
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            cfg.wallpapers_dir(),
            PathBuf::from(&home).join("Walls"),
            "wallpaper dir"
        );
        assert_eq!(
            cfg.theme.templates_dir,
            Some(PathBuf::from(&home).join("tpl"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A relative `[wallpaper] dir` belongs to the configuration file, not to
    /// whatever directory the process happens to run in.
    #[test]
    fn relative_wallpaper_dir_resolves_against_the_config() {
        let (dir, path) = temp_config("reldir");
        std::fs::write(&path, "[wallpaper]\ndir = \"walls\"\n").unwrap();
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.wallpapers_dir(), dir.join("walls"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_applies_env_overrides() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, path) = temp_config("env");
        std::fs::write(&path, "[wallpaper]\ntransition = \"fade\"\n").unwrap();
        std::env::set_var("LUGWALL_TRANSITION", "cut");
        std::env::set_var("LUGWALL_EASING", "linear");
        std::env::set_var("LUGWALL_DURATION_MS", "750");
        std::env::set_var("LUGWALL_VARIANT_MODE", "light");
        std::env::set_var("LUGWALL_GRAPHICS_BACKEND", "cpu");
        let cfg = Config::load(&path).unwrap();
        std::env::remove_var("LUGWALL_TRANSITION");
        std::env::remove_var("LUGWALL_EASING");
        std::env::remove_var("LUGWALL_DURATION_MS");
        std::env::remove_var("LUGWALL_VARIANT_MODE");
        std::env::remove_var("LUGWALL_GRAPHICS_BACKEND");
        assert_eq!(cfg.wallpaper.transition, TransitionKind::None);
        assert_eq!(cfg.wallpaper.easing, EasingKind::Linear);
        assert_eq!(cfg.wallpaper.duration_ms, 750);
        assert_eq!(cfg.theme.variant_mode, VariantMode::Light);
        assert_eq!(cfg.graphics.backend, GraphicsKind::Cpu);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_view_reports_real_origins() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, path) = temp_config("origin");
        std::fs::write(
            &path,
            "[palette]\nscheme = \"vibrant\"\n[templates.waybar]\noutput_path = \"out.css\"\n",
        )
        .unwrap();
        std::env::set_var("LUGWALL_TRANSITION", "cut");
        std::env::set_var("LUGWALL_EASING", "ease-in-out");
        let cfg = Config::load(&path).unwrap();
        std::env::remove_var("LUGWALL_TRANSITION");
        std::env::remove_var("LUGWALL_EASING");
        let view = cfg.effective_view(&path);
        let file_origin = format!("file:{}", path.display());
        assert_eq!(view["palette.scheme"].1, file_origin);
        assert_eq!(view["palette.scheme"].0, "vibrant");
        assert_eq!(view["wallpaper.transition"].1, "env");
        assert_eq!(view["wallpaper.transition"].0, "none", "cut alias");
        assert_eq!(view["wallpaper.easing"].1, "env");
        assert_eq!(view["wallpaper.easing"].0, "ease-in-out");
        assert_eq!(view["wallpaper.duration_ms"].1, "default");
        assert_eq!(view["templates.waybar.output_path"].1, file_origin);
        assert_eq!(
            view["templates.waybar.output_path"].0,
            dir.join("out.css").display().to_string()
        );
        assert_eq!(view["templates.waybar.input_path"].0, "(by name)");
        assert_eq!(view["theme.variant_mode"].1, "default");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_duration_and_easing_survive_and_missing_keys_inherit_defaults() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, path) = temp_config("explicit-animation");
        std::fs::write(
            &path,
            "[wallpaper]\ntransition = \"wipe\"\nduration_ms = 1250\neasing = \"linear\"\n",
        )
        .unwrap();
        let explicit = Config::load(&path).unwrap();
        assert_eq!(explicit.wallpaper.transition, TransitionKind::Wipe);
        assert_eq!(explicit.wallpaper.duration_ms, 1250);
        assert_eq!(explicit.wallpaper.easing, EasingKind::Linear);

        // Missing keys inherit the new defaults without touching the file.
        let (dir2, path2) = temp_config("inherit-animation");
        std::fs::write(&path2, "[wallpaper]\ntransition = \"circle\"\n").unwrap();
        let inherited = Config::load(&path2).unwrap();
        assert_eq!(inherited.wallpaper.transition, TransitionKind::Circle);
        assert_eq!(inherited.wallpaper.duration_ms, 600);
        assert_eq!(inherited.wallpaper.easing, EasingKind::EaseInOut);
        assert_eq!(
            std::fs::read_to_string(&path2).unwrap(),
            "[wallpaper]\ntransition = \"circle\"\n",
            "loading must not rewrite the user's file"
        );

        // Out-of-range values are clamped (observable warning on stderr) but
        // valid boundary values are preserved.
        std::fs::write(&path, "[wallpaper]\nduration_ms = 5000\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().wallpaper.duration_ms, 2000);
        std::fs::write(&path, "[wallpaper]\nduration_ms = 1\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().wallpaper.duration_ms, 50);
        std::fs::write(&path, "[wallpaper]\nduration_ms = 50\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().wallpaper.duration_ms, 50);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn persist_wallpaper_animation_preserves_unrelated_config_and_survives_reload() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, path) = temp_config("persist-animation");
        std::fs::write(
            &path,
            "# user comment\n[wallpaper]\ndir = \"~/Walls\"\ntransition = \"slide\"\n\n\
             [palette]\nscheme = \"vibrant\"\n\n\
             [templates.waybar]\noutput_path = \"~/out/waybar.css\"\n",
        )
        .unwrap();
        Config::persist_wallpaper_animation(
            &path,
            TransitionKind::Circle,
            1000,
            EasingKind::EaseIn,
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# user comment"), "{text}");
        assert!(text.contains("scheme = \"vibrant\""), "{text}");
        assert!(text.contains("waybar.css"), "{text}");
        assert!(!text.contains(".tmp."), "{text}");
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.wallpaper.transition, TransitionKind::Circle);
        assert_eq!(cfg.wallpaper.duration_ms, 1000);
        assert_eq!(cfg.wallpaper.easing, EasingKind::EaseIn);
        assert_eq!(cfg.palette.scheme, "vibrant");
        assert!(cfg.templates.contains_key("waybar"));

        // A missing config file is created with the animation section only.
        let (dir2, path2) = temp_config("persist-new");
        Config::persist_wallpaper_animation(&path2, TransitionKind::Wipe, 850, EasingKind::Linear)
            .unwrap();
        let created = Config::load(&path2).unwrap();
        assert_eq!(created.wallpaper.transition, TransitionKind::Wipe);
        assert_eq!(created.wallpaper.duration_ms, 850);
        assert_eq!(created.wallpaper.easing, EasingKind::Linear);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn effective_view_covers_all_keys() {
        let cfg = Config::default();
        let view = cfg.effective_view(Path::new("/tmp/x.toml"));
        for key in [
            "wallpaper.dir",
            "wallpaper.transition",
            "wallpaper.easing",
            "wallpaper.duration_ms",
            "palette.scheme",
            "palette.contrast",
            "palette.cache",
            "theme.variant_mode",
            "theme.templates_dir",
            "graphics.backend",
        ] {
            assert!(view.contains_key(key), "missing {key}");
        }
    }
}

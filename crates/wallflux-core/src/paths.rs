//! Filesystem locations, following the XDG base directory specification.
//!
//! Every path Wallflux reads or writes is derived here, so the standard
//! locations can be overridden in one place (and tests can point the whole
//! workspace at a temporary root through the usual environment variables).

use std::path::{Path, PathBuf};

/// `$HOME` as native bytes; falls back to the passwd entry when unset or
/// non-UTF-8. Never returns a relative path (which would resolve against the
/// caller's CWD and allow a planted `.config/wallflux` to be loaded).
fn home() -> PathBuf {
    if let Some(v) = std::env::var_os("HOME") {
        let path = PathBuf::from(v);
        if path.is_absolute() {
            return path;
        }
    }
    #[allow(deprecated)]
    if let Some(path) = std::env::home_dir() {
        if path.is_absolute() {
            return path;
        }
    }
    // Fail closed: an absolute nonexistent root makes XDG paths fail instead
    // of touching the current working directory.
    PathBuf::from("/nonexistent/wallflux-home")
}

/// One XDG directory: the environment variable when set, non-empty and
/// absolute, else `$HOME/<fallback>`.
pub fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    if let Some(v) = std::env::var_os(var) {
        let path = PathBuf::from(v);
        if !path.as_os_str().is_empty() && path.is_absolute() {
            return path;
        }
    }
    home().join(fallback)
}

/// Wallflux configuration root: `$XDG_CONFIG_HOME/wallflux`.
pub fn config_dir() -> PathBuf {
    xdg_dir("XDG_CONFIG_HOME", ".config").join("wallflux")
}

/// The configuration file: `$WALLFLUX_CONFIG`, else
/// `$XDG_CONFIG_HOME/wallflux/config.toml`.
pub fn config_path() -> PathBuf {
    if let Some(v) = std::env::var_os("WALLFLUX_CONFIG") {
        let path = expand_home_path(&PathBuf::from(v));
        if path.is_absolute() {
            return path;
        }
    }
    config_dir().join("config.toml")
}

/// Wallflux cache root: `$XDG_CACHE_HOME/wallflux`.
pub fn cache_dir() -> PathBuf {
    xdg_dir("XDG_CACHE_HOME", ".cache").join("wallflux")
}

/// Content-addressed palette cache (`<digest>.json` per generated palette).
///
/// The singular name is the historical location; keeping it means an existing
/// install has one cache directory, not a second one that nothing ever prunes.
pub fn palette_cache_dir() -> PathBuf {
    cache_dir().join("palette")
}

/// The exported palette: the JSON every consumer of the colors can read.
pub fn palette_json_path() -> PathBuf {
    cache_dir().join("palette.json")
}

/// Durable applied state (assignments summary, variant, last chain).
pub fn state_path() -> PathBuf {
    cache_dir().join("state.json")
}

/// Fixed wallpapers directory for assignments: `$XDG_CONFIG_HOME/wallflux/wallpapers`.
pub fn wallpapers_dir() -> PathBuf {
    config_dir().join("wallpapers")
}

/// The user's template directory: `$XDG_CONFIG_HOME/wallflux/templates`.
/// `$WALLFLUX_TEMPLATES_DIR` overrides it.
pub fn user_templates_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("WALLFLUX_TEMPLATES_DIR") {
        let path = expand_home_path(&PathBuf::from(v));
        if path.is_absolute() {
            return path;
        }
    }
    config_dir().join("templates")
}

/// System-wide template directories, in precedence order.
///
/// `$WALLFLUX_SYSTEM_TEMPLATES_DIR` replaces the list (separated by `:`) for
/// unpackaged installs and tests; otherwise every `$XDG_DATA_DIRS` entry
/// (default `/usr/local/share:/usr/share`) contributes `<dir>/wallflux/templates`.
pub fn system_template_dirs() -> Vec<PathBuf> {
    if let Some(v) = std::env::var_os("WALLFLUX_SYSTEM_TEMPLATES_DIR") {
        if !v.is_empty() {
            let paths: Vec<PathBuf> = std::env::split_paths(&v).collect();
            if !paths.is_empty() {
                return paths;
            }
        }
    }
    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/local/share:/usr/share"));
    std::env::split_paths(&data_dirs)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("wallflux/templates"))
        .collect()
}

/// Expand a leading `~` (or `~/...`) against `$HOME`.
pub fn expand_home(path: &str) -> PathBuf {
    expand_home_path(Path::new(path))
}

/// Lossless `Path` variant of [`expand_home`]. A `~user` prefix is intentionally
/// left untouched and later anchored to the config base, never expanded.
pub fn expand_home_path(path: &Path) -> PathBuf {
    if path == Path::new("~") {
        return home();
    }
    if let Ok(rest) = path.strip_prefix("~") {
        if !rest.as_os_str().is_empty() {
            return home().join(rest);
        }
    }
    path.to_path_buf()
}

/// Resolve a configured path: `~` is expanded, an absolute path is kept, and a
/// relative one is anchored at `base` (the directory holding `config.toml`).
pub fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    if path == Path::new("~") || path.strip_prefix("~").is_ok() {
        return expand_home_path(path);
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    base.join(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Process environment is global; these tests serialise on one lock.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EnvGuard {
        saved: Vec<(String, Option<std::ffi::OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn set(vars: &[(&str, Option<&str>)]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let saved = vars
                .iter()
                .map(|(k, _)| ((*k).to_string(), std::env::var_os(k)))
                .collect();
            for (k, v) in vars {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn xdg_locations_follow_the_environment() {
        let _env = EnvGuard::set(&[
            ("XDG_CONFIG_HOME", Some("/tmp/wf-cfg")),
            ("XDG_CACHE_HOME", Some("/tmp/wf-cache")),
            ("WALLFLUX_CONFIG", None),
            ("WALLFLUX_TEMPLATES_DIR", None),
            ("WALLFLUX_SYSTEM_TEMPLATES_DIR", None),
            ("XDG_DATA_DIRS", Some("/opt/share:/usr/share")),
        ]);
        assert_eq!(config_dir(), PathBuf::from("/tmp/wf-cfg/wallflux"));
        assert_eq!(
            config_path(),
            PathBuf::from("/tmp/wf-cfg/wallflux/config.toml")
        );
        assert_eq!(cache_dir(), PathBuf::from("/tmp/wf-cache/wallflux"));
        assert_eq!(
            palette_cache_dir(),
            PathBuf::from("/tmp/wf-cache/wallflux/palette")
        );
        assert_eq!(
            palette_json_path(),
            PathBuf::from("/tmp/wf-cache/wallflux/palette.json")
        );
        assert_eq!(
            user_templates_dir(),
            PathBuf::from("/tmp/wf-cfg/wallflux/templates")
        );
        assert_eq!(
            system_template_dirs(),
            vec![
                PathBuf::from("/opt/share/wallflux/templates"),
                PathBuf::from("/usr/share/wallflux/templates")
            ]
        );
    }

    #[test]
    fn explicit_overrides_win() {
        let _env = EnvGuard::set(&[
            ("WALLFLUX_CONFIG", Some("/tmp/alt/config.toml")),
            ("WALLFLUX_TEMPLATES_DIR", Some("/tmp/tpl")),
            (
                "WALLFLUX_SYSTEM_TEMPLATES_DIR",
                Some("/a/templates:/b/templates"),
            ),
        ]);
        assert_eq!(config_path(), PathBuf::from("/tmp/alt/config.toml"));
        assert_eq!(user_templates_dir(), PathBuf::from("/tmp/tpl"));
        assert_eq!(
            system_template_dirs(),
            vec![PathBuf::from("/a/templates"), PathBuf::from("/b/templates")]
        );
    }

    #[test]
    fn resolve_handles_tilde_absolute_and_relative() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_home("~/x"), PathBuf::from(&home).join("x"));
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("plain"), PathBuf::from("plain"));
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("~/waves/a.jpg")),
            PathBuf::from(&home).join("waves/a.jpg")
        );
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("/abs/a.jpg")),
            PathBuf::from("/abs/a.jpg")
        );
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("rel/a.jpg")),
            PathBuf::from("/base/rel/a.jpg")
        );
        // `~user` is not home expansion; it is anchored at the config base.
        assert_eq!(
            resolve_path(Path::new("/base"), Path::new("~other/a.jpg")),
            PathBuf::from("/base/~other/a.jpg")
        );
    }
}

//! Animated wallpaper playback and poster-frame cache.
//!
//! Original design: GIF/video files are played by the external `mpvpaper`
//! player (one instance per monitor, matched by exact argv token). Still poster
//! frames bridge transitions and feed palette generation. The [`Player`] trait
//! keeps this testable without the external binary.

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::decode::is_animated;

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("mpvpaper is not installed")]
    Missing,
    #[error("poster extraction failed: {0}")]
    Poster(String),
}

/// External animated-wallpaper player, injectable for tests.
pub trait Player: Send + Sync {
    fn name(&self) -> &'static str;
    fn available(&self) -> bool;
    /// Stop any playback on `monitor`.
    fn stop(&self, monitor: &str);
    /// Start playback of `path` fullscreen on `monitor`.
    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError>;
    /// Whether a previously started player for `monitor` is still alive.
    /// Test doubles keep the default; the real player probes its child.
    fn is_running(&self, _monitor: &str) -> bool {
        true
    }
}

/// Production player driving `mpvpaper`, mirroring its documented CLI:
/// `mpvpaper -o "<opts>" <monitor> <path>`.
pub struct MpvpaperPlayer {
    /// Extra mpv options string.
    pub options: String,
    children:
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, std::process::Child>>>,
    /// Children that were asked to stop and are reaped by the background
    /// thread (with SIGTERM -> SIGKILL escalation), never by the paint thread.
    stopping: std::sync::Arc<std::sync::Mutex<Vec<(std::time::Instant, std::process::Child)>>>,
    reaper_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    reaper: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Default for MpvpaperPlayer {
    fn default() -> Self {
        Self {
            options: "no-audio --loop --fs --panscan=1.0 --hwdec=auto-safe".into(),
            children: std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            stopping: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            reaper_stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reaper: std::sync::Mutex::new(None),
        }
    }
}

impl Drop for MpvpaperPlayer {
    fn drop(&mut self) {
        self.reaper_stop
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut slot) = self.reaper.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut kids) = self.children.lock() {
            for (_, mut child) in kids.drain() {
                kill_child(&mut child);
            }
        }
        if let Ok(mut stopping) = self.stopping.lock() {
            for (_, mut child) in stopping.drain(..) {
                kill_child(&mut child);
            }
        }
    }
}

#[cfg(unix)]
fn kill_child(child: &mut std::process::Child) {
    let pid = child.id() as i32;
    if pid > 1 {
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(not(unix))]
fn kill_child(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

impl MpvpaperPlayer {
    fn start_reaper(&self) {
        if let Ok(mut slot) = self.reaper.lock() {
            if slot.is_some() {
                return;
            }
            let kids = std::sync::Arc::clone(&self.children);
            let stopping = std::sync::Arc::clone(&self.stopping);
            let stop = std::sync::Arc::clone(&self.reaper_stop);
            let handle = std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    if let Ok(mut map) = kids.lock() {
                        map.retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
                    }
                    if let Ok(mut pending) = stopping.lock() {
                        let now = std::time::Instant::now();
                        let mut idx = 0;
                        while idx < pending.len() {
                            let (asked, child) = &mut pending[idx];
                            let exited = matches!(child.try_wait(), Ok(Some(_)));
                            if exited {
                                pending.remove(idx);
                                continue;
                            }
                            if now.saturating_duration_since(*asked)
                                >= std::time::Duration::from_millis(500)
                            {
                                let pid = child.id() as i32;
                                if pid > 1 {
                                    #[cfg(unix)]
                                    unsafe {
                                        libc::kill(-pid, libc::SIGKILL);
                                    }
                                }
                                let _ = child.kill();
                            }
                            idx += 1;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            });
            *slot = Some(handle);
        }
    }
}

impl Player for MpvpaperPlayer {
    fn name(&self) -> &'static str {
        "mpvpaper"
    }

    fn available(&self) -> bool {
        which("mpvpaper").is_some()
    }

    fn stop(&self, monitor: &str) {
        // Only our own child (and the process group we created for it) is
        // terminated: never kill unrelated mpvpaper instances by name. Signal
        // it and hand it to the reaper so the paint thread never blocks in wait.
        let removed = {
            let mut kids = crate::locks::lock(&self.children);
            kids.retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
            kids.remove(monitor)
        };
        if let Some(child) = removed {
            self.start_reaper();
            let pid = child.id() as i32;
            if pid > 1 {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-pid, libc::SIGTERM);
                }
            }
            #[cfg(not(unix))]
            let _ = child.kill();
            crate::locks::lock(&self.stopping).push((std::time::Instant::now(), child));
        }
    }

    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError> {
        if lugwall_core::cancel::is_stopped() {
            return Err(PlayerError::Poster("daemon is stopping".into()));
        }
        if !self.available() {
            return Err(PlayerError::Missing);
        }
        self.start_reaper();
        self.stop(monitor);
        let mut cmd = std::process::Command::new("mpvpaper");
        cmd.args(["-o", &self.options, monitor, path]);
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        match cmd.spawn() {
            Ok(child) => {
                crate::locks::lock(&self.children).insert(monitor.to_string(), child);
                Ok(())
            }
            Err(e) => Err(PlayerError::Poster(e.to_string())),
        }
    }

    fn is_running(&self, monitor: &str) -> bool {
        let mut kids = crate::locks::lock(&self.children);
        let Some(child) = kids.get_mut(monitor) else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(_)) => {
                kids.remove(monitor);
                false
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }
}

/// Test double: records calls, never spawns.
#[derive(Debug, Default)]
pub struct NullPlayer {
    pub calls: std::sync::Mutex<Vec<(String, String)>>,
    /// Monitors passed to `stop`, so tests can assert player release.
    pub stops: std::sync::Mutex<Vec<String>>,
    pub present: bool,
}

impl Player for NullPlayer {
    fn name(&self) -> &'static str {
        "null"
    }

    fn available(&self) -> bool {
        self.present
    }

    fn stop(&self, monitor: &str) {
        crate::locks::lock(&self.stops).push(monitor.to_string());
    }

    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError> {
        if !self.present {
            return Err(PlayerError::Missing);
        }
        crate::locks::lock(&self.calls).push((monitor.to_string(), path.to_string()));
        Ok(())
    }
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(bin))
            .find(|p| is_executable(p))
    })
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

// ---------------------------------------------------------------------------
// Poster cache
// ---------------------------------------------------------------------------

/// Cache key input for a video path: path + size + mtime (edits invalidate).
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

const POSTER_CACHE_CAP: usize = 16;
const POSTER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Ensure a JPEG poster exists for `video`; returns its path.
/// Uses `ffmpeg` (`-ss 1 -vframes 1`); missing ffmpeg or failure → error.
pub fn ensure_poster(cache_dir: &Path, video: &Path) -> Result<PathBuf, PlayerError> {
    if lugwall_core::cancel::is_stopped() {
        return Err(PlayerError::Poster("daemon is stopping".into()));
    }
    let out = poster_path(cache_dir, video);
    if out.is_file() {
        return Ok(out);
    }
    if which("ffmpeg").is_none() {
        return Err(PlayerError::Poster("ffmpeg not installed".into()));
    }
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| PlayerError::Poster(format!("cannot create poster dir: {e}")))?;
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (tmp, poster_file) = (0..64)
        .find_map(|_| {
            let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut name = out.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".tmp.{}.{}", std::process::id(), seq));
            let tmp = cache_dir.join(name);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            match opts.open(&tmp) {
                Ok(file) => Some(Ok((tmp, file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .ok_or_else(|| PlayerError::Poster("cannot allocate poster temp file".into()))
        .and_then(|r| r.map_err(|e| PlayerError::Poster(e.to_string())))?;
    // Write through the already-open file description via /proc/self/fd so an
    // attacker able to churn names in the cache directory cannot swap the temp
    // path for a symlink between creation and ffmpeg's open. The child inherits
    // this single descriptor (FD_CLOEXEC cleared only for it) and the parent
    // closes its copy immediately after spawn.
    #[cfg(target_os = "linux")]
    let output_arg = {
        use std::os::fd::AsRawFd;
        format!("/proc/self/fd/{}", poster_file.as_raw_fd())
    };
    #[cfg(not(target_os = "linux"))]
    let output_arg = tmp.to_string_lossy().into_owned();
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-y", "-loglevel", "error", "-ss", "1", "-i"])
        .arg(video)
        .args([
            "-vframes", "1", "-q:v", "3", "-c:v", "mjpeg", "-f", "image2",
        ])
        .arg(&output_arg)
        // A detached daemon's stdout may be a readiness pipe or /dev/null;
        // never let ffmpeg inherit (and write into) it.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // Clear FD_CLOEXEC only in the forked child immediately before exec, so a
    // concurrent spawn on another daemon thread cannot inherit this descriptor
    // during the window between clearing and spawning.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = poster_file.as_raw_fd();
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = match cmd.spawn() {
        Ok(child) => {
            drop(poster_file);
            child
        }
        Err(e) => {
            drop(poster_file);
            let _ = std::fs::remove_file(&tmp);
            return Err(PlayerError::Poster(e.to_string()));
        }
    };
    let deadline = std::time::Instant::now() + POSTER_TIMEOUT;
    let status = loop {
        if lugwall_core::cancel::is_stopped() {
            kill_child(&mut child);
            let _ = std::fs::remove_file(&tmp);
            return Err(PlayerError::Poster("daemon is stopping".into()));
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() >= deadline => {
                kill_child(&mut child);
                let _ = std::fs::remove_file(&tmp);
                return Err(PlayerError::Poster("ffmpeg extraction timed out".into()));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(10)),
            Err(e) => {
                kill_child(&mut child);
                let _ = std::fs::remove_file(&tmp);
                return Err(PlayerError::Poster(e.to_string()));
            }
        }
    };
    let ok = status.is_some_and(|s| s.success())
        && std::fs::metadata(&tmp)
            .map(|m| m.len() > 0)
            .unwrap_or(false);
    if !ok {
        let _ = std::fs::remove_file(&tmp);
        return Err(PlayerError::Poster("ffmpeg extraction failed".into()));
    }
    if let Err(e) = std::fs::rename(&tmp, &out) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PlayerError::Poster(e.to_string()));
    }
    prune_posters(cache_dir, &out);
    Ok(out)
}

fn prune_posters(cache_dir: &Path, keep: &Path) {
    let now = std::time::SystemTime::now();
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut posters: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".tmp.") {
            if let Ok(meta) = entry.metadata() {
                if meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .map(|age| age > POSTER_TIMEOUT)
                    .unwrap_or(false)
                {
                    let _ = std::fs::remove_file(&path);
                }
            }
            continue;
        }
        if path == keep || path.extension().and_then(|e| e.to_str()) != Some("jpg") {
            continue;
        }
        if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
            posters.push((modified, path));
        }
    }
    if posters.len() < POSTER_CACHE_CAP {
        return;
    }
    posters.sort_by_key(|(modified, _)| *modified);
    let excess = posters.len() - POSTER_CACHE_CAP + 1;
    for (modified, path) in posters.into_iter().take(excess) {
        let fresh = now
            .duration_since(modified)
            .map(|age| age < POSTER_TIMEOUT)
            .unwrap_or(false);
        if !fresh {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Path the daemon should use for palette generation for any wallpaper:
/// stills directly, animated items via their poster frame.
pub fn palette_source_for(wallpaper: &str) -> PaletteSource {
    if is_animated(wallpaper) {
        PaletteSource::PosterNeeded(PathBuf::from(wallpaper))
    } else {
        PaletteSource::Still(PathBuf::from(wallpaper))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteSource {
    Still(PathBuf),
    PosterNeeded(PathBuf),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poster_key_changes_with_content() {
        let dir = std::env::temp_dir().join(format!("wf-poster-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("v.mp4");
        std::fs::write(&f, b"one").unwrap();
        let k1 = poster_key(&f);
        // Bump mtime explicitly (same-second filesystems would otherwise tie).
        filetime_set(&f);
        std::fs::write(&f, b"two!").unwrap();
        let k2 = poster_key(&f);
        assert_ne!(k1, k2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn filetime_set(f: &Path) {
        let _ = std::process::Command::new("touch")
            .args(["-d", "@946684800", &f.to_string_lossy()])
            .status();
    }

    #[cfg(not(unix))]
    fn filetime_set(_f: &Path) {}

    #[test]
    fn poster_cache_prunes_old_entries() {
        let dir = std::env::temp_dir().join(format!("wf-poster-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..(POSTER_CACHE_CAP + 5) {
            let p = dir.join(format!("{i}.jpg"));
            std::fs::write(&p, b"jpg").unwrap();
            let _ = std::process::Command::new("touch")
                .args(["-d", "@946684800", &p.to_string_lossy()])
                .status();
        }
        let keep = dir.join("keep.jpg");
        std::fs::write(&keep, b"jpg").unwrap();
        prune_posters(&dir, &keep);
        let count = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jpg"))
            .count();
        assert!(count <= POSTER_CACHE_CAP + 1, "{count} posters kept");
        assert!(keep.is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn palette_source_routing() {
        assert!(matches!(
            palette_source_for("/w/a.jpg"),
            PaletteSource::Still(_)
        ));
        assert!(matches!(
            palette_source_for("/v/b.mp4"),
            PaletteSource::PosterNeeded(_)
        ));
    }

    #[test]
    fn null_player_records() {
        let p = NullPlayer {
            present: true,
            ..Default::default()
        };
        p.play("DP-1", "/v/a.mp4").unwrap();
        assert_eq!(crate::locks::lock(&p.calls).len(), 1);
    }
}

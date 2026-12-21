//! Native animated wallpaper playback and poster-frame cache.
//!
//! GIFs and videos are decoded by Lugwall itself through the FFmpeg libraries
//! wrapped in [`crate::media`]. Each `(monitor, path)` playback session runs a
//! decoder thread that produces timestamped, immutable frames for the engine;
//! the paint thread only schedules and composes them. No external player
//! process is spawned.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::decode::{is_animated, Decoded};
use crate::media::{self, NativeDecoder};

pub use crate::media::{poster_key, poster_path};

/// Small palette-sampling derivative of the poster. Palette extraction decodes
/// this thumbnail instead of the full-resolution fallback frame, so switching
/// to an animated wallpaper does not allocate a full RGB frame while playback
/// is already running.
pub fn palette_thumb_path(cache_dir: &Path, video: &Path) -> PathBuf {
    let poster = poster_path(cache_dir, video);
    let mut name = poster.file_stem().unwrap_or_default().to_os_string();
    name.push(".palette.png");
    poster.with_file_name(name)
}

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("native media decoder is unavailable")]
    Missing,
    #[error("poster extraction failed: {0}")]
    Poster(String),
}

/// One decoded frame plus its presentation timeline in the media loop.
#[derive(Clone)]
pub struct PlaybackFrame {
    pub image: Arc<Decoded>,
    pub pts_us: i64,
    pub duration_us: i64,
}

impl std::fmt::Debug for PlaybackFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaybackFrame")
            .field("width", &self.image.width)
            .field("height", &self.image.height)
            .field("pts_us", &self.pts_us)
            .field("duration_us", &self.duration_us)
            .finish()
    }
}

/// Asynchronous event from a native decoder session.
#[derive(Debug)]
pub enum PlaybackEvent {
    Frame(PlaybackFrame),
    Error(String),
}

/// Native playback service, injectable for deterministic tests.
pub trait Player: Send + Sync {
    fn name(&self) -> &'static str;
    fn available(&self) -> bool;
    /// Stop all playback for `monitor`.
    fn stop(&self, monitor: &str);
    /// Start native playback of `path` for `monitor`. Reuses an existing
    /// session for the same `(monitor, path)` instead of restarting it.
    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError>;
    /// Stop only one media source on `monitor`, leaving other concurrent
    /// transition sources untouched.
    fn stop_path(&self, _monitor: &str, _path: &str) {}
    /// Whether any previously started playback for `monitor` is still alive.
    fn is_running(&self, _monitor: &str) -> bool {
        true
    }
    /// Drain frames/errors produced by a session. Never blocks.
    fn poll(&self, _monitor: &str, _path: &str) -> Vec<PlaybackEvent> {
        Vec::new()
    }
    /// Wake callback used when a decoder publishes a frame.
    fn set_wake_hook(&self, _hook: Arc<dyn Fn() + Send + Sync>) {}
    /// A presented or discarded frame buffer is no longer needed; the native
    /// player may decode the next frame. Default is a no-op for test doubles.
    fn frame_consumed(&self, _monitor: &str, _path: &str) {}
    /// Pause decoding while a transition covers the layer. Test doubles keep
    /// their scripted events; the native player releases its FFmpeg decoder
    /// and frame pool until resumed or stopped.
    fn suspend(&self, _monitor: &str, _path: &str) {}
    /// Restart decoding for a path after a transition reveals it again.
    fn resume(&self, _monitor: &str, _path: &str) {}
}

type SessionKey = (String, String);

struct Session {
    cancel: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    rx: Receiver<PlaybackEvent>,
    ack_tx: mpsc::Sender<()>,
    handle: Option<JoinHandle<()>>,
}

/// Production native decoder service: one bounded decoder thread per active
/// `(monitor, media path)` pair.
type WakeHook = Arc<dyn Fn() + Send + Sync>;

pub struct NativePlayer {
    sessions: Arc<Mutex<HashMap<SessionKey, Session>>>,
    paused: Arc<Mutex<std::collections::HashSet<SessionKey>>>,
    retired: Arc<Mutex<Vec<JoinHandle<()>>>>,
    wake: Arc<Mutex<Option<WakeHook>>>,
}

impl Default for NativePlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl NativePlayer {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            paused: Arc::new(Mutex::new(std::collections::HashSet::new())),
            retired: Arc::new(Mutex::new(Vec::new())),
            wake: Arc::new(Mutex::new(None)),
        }
    }

    fn reap_finished(&self) {
        let mut retired = crate::locks::lock(&self.retired);
        let mut index = 0;
        while index < retired.len() {
            if retired[index].is_finished() {
                let handle = retired.remove(index);
                let _ = handle.join();
            } else {
                index += 1;
            }
        }
    }

    fn retire(&self, handles: Vec<JoinHandle<()>>) {
        if handles.is_empty() {
            return;
        }
        crate::locks::lock(&self.retired).extend(handles);
        self.reap_finished();
    }
}

impl Drop for NativePlayer {
    fn drop(&mut self) {
        let sessions = std::mem::take(&mut *crate::locks::lock(&self.sessions));
        let mut handles = Vec::new();
        for (_, session) in sessions {
            session.cancel.store(true, Ordering::SeqCst);
            drop(session.rx);
            if let Some(handle) = session.handle {
                handles.push(handle);
            }
        }
        handles.extend(std::mem::take(&mut *crate::locks::lock(&self.retired)));
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Player for NativePlayer {
    fn name(&self) -> &'static str {
        "native"
    }

    fn available(&self) -> bool {
        true
    }

    fn set_wake_hook(&self, hook: WakeHook) {
        *crate::locks::lock(&self.wake) = Some(hook);
    }

    fn stop(&self, monitor: &str) {
        crate::locks::lock(&self.paused).retain(|(m, _)| m != monitor);
        let removed: Vec<Session> = {
            let mut sessions = crate::locks::lock(&self.sessions);
            let keys: Vec<SessionKey> = sessions
                .keys()
                .filter(|(m, _)| m == monitor)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| sessions.remove(&key))
                .collect()
        };
        self.stop_sessions(removed);
    }

    fn stop_path(&self, monitor: &str, path: &str) {
        let key = (monitor.to_string(), path.to_string());
        crate::locks::lock(&self.paused).remove(&key);
        let removed = crate::locks::lock(&self.sessions).remove(&key);
        if let Some(session) = removed {
            self.stop_sessions(vec![session]);
        }
    }

    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError> {
        if lugwall_core::cancel::is_stopped() {
            return Err(PlayerError::Poster("daemon is stopping".into()));
        }
        if !Path::new(path).is_file() {
            return Err(PlayerError::Poster(format!("media file not found: {path}")));
        }
        self.reap_finished();
        let key = (monitor.to_string(), path.to_string());
        if crate::locks::lock(&self.paused).contains(&key) {
            return Ok(());
        }
        {
            let sessions = crate::locks::lock(&self.sessions);
            if let Some(session) = sessions.get(&key) {
                if session.running.load(Ordering::SeqCst) {
                    return Ok(());
                }
            }
        }
        let (tx, rx) = mpsc::sync_channel::<PlaybackEvent>(0);
        let (ack_tx, ack_rx) = mpsc::channel::<()>();
        let cancel = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let worker_cancel = Arc::clone(&cancel);
        let worker_running = Arc::clone(&running);
        let wake = Arc::clone(&self.wake);
        let path_owned = path.to_string();
        let handle = std::thread::spawn(move || {
            let notify = || {
                if let Some(cb) = crate::locks::lock(&wake).as_ref() {
                    cb();
                }
            };
            let mut loop_offset: i64 = 0;
            // Align the pacing clock to the first frame that reaches the
            // engine: engine origin is established on that same arrival.
            let mut session_start: Option<Instant> = None;
            let mut last_pts: i64 = 0;
            let mut last_duration: i64 = 1;
            let mut decoder = match NativeDecoder::open(Path::new(&path_owned)) {
                Ok(d) => d,
                Err(err) => {
                    notify();
                    let _ = tx.send(PlaybackEvent::Error(err));
                    worker_running.store(false, Ordering::SeqCst);
                    notify();
                    return;
                }
            };
            while !worker_cancel.load(Ordering::SeqCst) {
                match decoder.next_frame() {
                    Ok(Some(frame)) => {
                        last_pts = frame.timing.pts_us;
                        last_duration = frame.timing.duration_us.max(1);
                        let total_pts = loop_offset.saturating_add(last_pts);
                        let event = PlaybackEvent::Frame(PlaybackFrame {
                            image: frame.image,
                            pts_us: total_pts,
                            duration_us: last_duration,
                        });
                        // Pace the decoder to the media timeline instead of
                        // decoding frames hours ahead into queues. Keep the
                        // sleep interruptible so stopping playback is prompt.
                        let start = *session_start.get_or_insert_with(Instant::now);
                        let target = start + Duration::from_micros(total_pts.max(0) as u64);
                        while !worker_cancel.load(Ordering::SeqCst) {
                            let now = Instant::now();
                            if now >= target {
                                break;
                            }
                            std::thread::sleep((target - now).min(Duration::from_millis(8)));
                        }
                        if worker_cancel.load(Ordering::SeqCst) {
                            break;
                        }
                        // Rendezvous channel: wake the paint thread first,
                        // then block until it takes this frame. The worker
                        // holds at most one future buffer while the engine
                        // holds the presented frame.
                        notify();
                        if tx.send(event).is_err() {
                            break;
                        }
                        // Wait until the paint thread has presented or dropped
                        // this frame before decoding the next one. This keeps
                        // the live pipeline to one full-resolution CPU frame
                        // instead of piling decoded frames ahead of a stalled
                        // or slow presentation path.
                        match ack_rx.recv_timeout(Duration::from_millis(150)) {
                            Ok(()) => {}
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    Ok(None) => {
                        let span = decoder
                            .info()
                            .duration_us
                            .max(last_pts.saturating_add(last_duration))
                            .max(1);
                        loop_offset = loop_offset.saturating_add(span);
                        if decoder.rewind().is_err() {
                            break;
                        }
                        last_pts = 0;
                        last_duration = 1;
                    }
                    Err(err) => {
                        notify();
                        let _ = tx.send(PlaybackEvent::Error(err));
                        break;
                    }
                }
            }
            worker_running.store(false, Ordering::SeqCst);
            notify();
        });
        let mut sessions = crate::locks::lock(&self.sessions);
        let previous = sessions.insert(
            key,
            Session {
                cancel,
                running,
                rx,
                ack_tx,
                handle: Some(handle),
            },
        );
        drop(sessions);
        if let Some(previous) = previous {
            self.stop_sessions(vec![previous]);
        }
        Ok(())
    }

    fn frame_consumed(&self, monitor: &str, path: &str) {
        let sessions = crate::locks::lock(&self.sessions);
        if let Some(session) = sessions.get(&(monitor.to_string(), path.to_string())) {
            let _ = session.ack_tx.send(());
        }
    }

    fn suspend(&self, monitor: &str, path: &str) {
        let key = (monitor.to_string(), path.to_string());
        crate::locks::lock(&self.paused).insert(key.clone());
        let removed = crate::locks::lock(&self.sessions).remove(&key);
        if let Some(session) = removed {
            self.stop_sessions(vec![session]);
        }
        // Join promptly: the decoder's FFmpeg frame pool is the largest
        // allocation released while a transition is on screen.
        let handles: Vec<JoinHandle<()>> = std::mem::take(&mut *crate::locks::lock(&self.retired));
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn resume(&self, monitor: &str, path: &str) {
        let key = (monitor.to_string(), path.to_string());
        crate::locks::lock(&self.paused).remove(&key);
        let _ = self.play(monitor, path);
    }

    fn is_running(&self, monitor: &str) -> bool {
        let sessions = crate::locks::lock(&self.sessions);
        sessions
            .iter()
            .any(|((m, _), s)| m == monitor && s.running.load(Ordering::SeqCst))
    }

    fn poll(&self, monitor: &str, path: &str) -> Vec<PlaybackEvent> {
        let key = (monitor.to_string(), path.to_string());
        let sessions = crate::locks::lock(&self.sessions);
        let Some(session) = sessions.get(&key) else {
            return Vec::new();
        };
        // Pull at most one frame per step: the rendezvous channel and the
        // engine's single-slot pending queue bound live decoded frames.
        let mut out = Vec::new();
        for _ in 0..1 {
            match session.rx.try_recv() {
                Ok(event) => out.push(event),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        out
    }
}

impl NativePlayer {
    fn stop_sessions(&self, sessions: Vec<Session>) {
        let mut handles = Vec::new();
        for session in sessions {
            session.cancel.store(true, Ordering::SeqCst);
            drop(session.rx);
            if let Some(handle) = session.handle {
                handles.push(handle);
            }
        }
        self.retire(handles);
    }
}

/// Test double: records lifecycle calls and can deliver scripted frames.
#[derive(Debug, Default)]
pub struct NullPlayer {
    pub calls: Mutex<Vec<(String, String)>>,
    /// Monitors or `monitor:path` pairs passed to stop, so tests can assert
    /// media release and deferred player changes.
    pub stops: Mutex<Vec<String>>,
    pub present: bool,
    pub events: Mutex<HashMap<(String, String), Vec<PlaybackEvent>>>,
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

    fn stop_path(&self, monitor: &str, path: &str) {
        crate::locks::lock(&self.stops).push(format!("{monitor}:{path}"));
    }

    fn play(&self, monitor: &str, path: &str) -> Result<(), PlayerError> {
        if !self.present {
            return Err(PlayerError::Missing);
        }
        crate::locks::lock(&self.calls).push((monitor.to_string(), path.to_string()));
        Ok(())
    }

    fn poll(&self, monitor: &str, path: &str) -> Vec<PlaybackEvent> {
        let key = (monitor.to_string(), path.to_string());
        let mut events = crate::locks::lock(&self.events);
        events.remove(&key).unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Poster cache
// ---------------------------------------------------------------------------

const POSTER_CACHE_CAP: usize = 16;

/// Ensure a cached JPEG poster exists for an animated wallpaper, decoded and
/// encoded natively (no external process).
pub fn ensure_poster(cache_dir: &Path, video: &Path) -> Result<PathBuf, PlayerError> {
    if lugwall_core::cancel::is_stopped() {
        return Err(PlayerError::Poster("daemon is stopping".into()));
    }
    let out = poster_path(cache_dir, video);
    if out.is_file() {
        return Ok(out);
    }
    let probe = media::probe(video).map_err(PlayerError::Poster)?;
    let written =
        media::write_poster(cache_dir, video, probe.first).map_err(PlayerError::Poster)?;
    prune_posters(cache_dir, &written);
    Ok(written)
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
                    .map(|age| age > std::time::Duration::from_secs(15))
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
            .map(|age| age < std::time::Duration::from_secs(15))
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

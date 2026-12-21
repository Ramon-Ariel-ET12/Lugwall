//! JSON-RPC 2.0 over a Unix domain socket (newline-delimited).
//!
//! Original design. Every message is one JSON object per line, UTF-8:
//! - requests: `{"jsonrpc":"2.0","id":1,"method":"status","params":{...}}`
//! - responses: `{"jsonrpc":"2.0","id":1,"result":{...}}` or `{"...","error":{...}}`
//! - notifications: `{"jsonrpc":"2.0","method":"wallpaper.changed","params":{...}}`
//!
//! Method names, params and result shapes are part of Lugwall's public API and
//! are documented in `web/src/content/docs/reference/ipc.md`. The transport
//! here only frames them.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("socket io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("remote error {code}: {message}")]
    Remote { code: i64, message: String },
    #[error("daemon unreachable at {0}")]
    Unreachable(PathBuf),
}

/// Well-known method names.
///
/// Only commands that need the running daemon are here: painting wallpapers,
/// the daemon's own state, and the light/dark override. Palette generation,
/// template rendering and configuration reads are local CLI work.
pub mod methods {
    pub const WALLPAPER_SET: &str = "wallpaper.set";
    pub const WALLPAPER_SET_BATCH: &str = "wallpaper.set_batch";
    pub const WALLPAPER_GET: &str = "wallpaper.get";
    pub const WALLPAPER_LIST: &str = "wallpaper.list";
    pub const WALLPAPER_TRANSITION: &str = "wallpaper.transition";
    pub const WALLPAPER_PREVIEW: &str = "wallpaper.preview";
    pub const WALLPAPER_PREVIEW_CLEAR: &str = "wallpaper.preview_clear";
    pub const THEME_GET: &str = "theme.get";
    pub const THEME_SET: &str = "theme.set";
    pub const STATUS: &str = "status";
    pub const CACHE_INFO: &str = "cache.info";
    pub const CACHE_CLEAR: &str = "cache.clear";
    pub const DAEMON_RELOAD: &str = "daemon.reload";
    pub const DAEMON_QUIT: &str = "daemon.quit";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const PING: &str = "ping";
}

/// Well-known event (notification) names.
pub mod events {
    pub const WALLPAPER_CHANGED: &str = "wallpaper.changed";
    pub const PALETTE_CHANGED: &str = "palette.changed";
    pub const THEME_CHANGED: &str = "theme.changed";
    pub const ENGINE_STATUS_CHANGED: &str = "engine.status_changed";
    pub const PIPELINE_FAILED: &str = "pipeline.failed";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: Option<u64>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    pub fn ok(id: Option<u64>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Option<u64>, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0".into(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data: None,
            }),
        }
    }

    /// Standard codes used by Lugwall (JSON-RPC compatible ranges).
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const ENGINE_FAILED: i64 = -32000;
}

pub fn socket_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let path = PathBuf::from(dir);
        if !path.as_os_str().is_empty() && path.is_absolute() {
            return path.join("lugwall/lugwall.sock");
        }
    }
    // A pid-suffixed fallback could never be reached by a client (nor by the
    // readiness probe): use a stable per-user, non-world-writable location.
    if let Some(home) = std::env::var_os("HOME") {
        let path = PathBuf::from(home);
        if path.is_absolute() {
            return path.join(".cache/lugwall/lugwall.sock");
        }
    }
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/run/user/{uid}/lugwall/lugwall.sock"))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from("/tmp/lugwall/lugwall.sock")
    }
}

/// True when a live daemon answers `ping` on the socket.
/// Longest request line accepted from a client (1 MiB). A wall of unterminated
/// bytes used to grow one `String` until the daemon ran out of memory.
const MAX_LINE: u64 = 1 << 20;
/// Events queued for one subscriber before it is dropped. A client that stops
/// reading used to accumulate every event forever in an unbounded channel.
const EVENT_QUEUE: usize = 256;
/// Idle request connections are closed after this long, so a buggy client
/// cannot pin one thread per connection indefinitely.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum concurrent connection threads and event subscribers.
pub const MAX_CONNECTIONS: usize = 64;
pub const MAX_SUBSCRIBERS: usize = 32;
/// Maximum response/event line read by the client (16 MiB).
const MAX_REPLY_BYTES: u64 = 16 * 1024 * 1024;
/// Liveness probes must fail fast against a hung non-lugwall listener.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Client-side reply timeout. Must exceed the daemon's longest stage (a chain
/// includes palette generation and a template render pass), otherwise a slow
/// but successful chain would be reported as a transport error.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);

pub fn is_live(path: &Path) -> bool {
    let mut client = match Client::connect_with_timeout(path, PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(_) => return false,
    };
    client.call(methods::PING, Value::Null).is_ok()
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Blocking JSON-RPC client. One connection per call; cheap for a local socket.
pub struct Client {
    /// Kept across calls: a fresh `BufReader` per call could buffer bytes past
    /// the first reply line and silently drop them.
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    pub fn connect(path: &Path) -> Result<Self, IpcError> {
        Self::connect_with_timeout(path, REPLY_TIMEOUT)
    }

    pub fn connect_with_timeout(path: &Path, reply_timeout: Duration) -> Result<Self, IpcError> {
        let stream =
            UnixStream::connect(path).map_err(|_| IpcError::Unreachable(path.to_path_buf()))?;
        stream.set_read_timeout(Some(reply_timeout))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        })
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Value, IpcError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = Request {
            jsonrpc: "2.0".into(),
            id: Some(id),
            method: method.into(),
            params,
        };
        let mut line =
            serde_json::to_string(&req).map_err(|e| IpcError::Protocol(e.to_string()))?;
        line.push('\n');
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;

        let mut out = String::new();
        self.reader
            .by_ref()
            .take(MAX_REPLY_BYTES + 1)
            .read_line(&mut out)?;
        if out.len() as u64 > MAX_REPLY_BYTES {
            return Err(IpcError::Protocol("reply line too long".into()));
        }
        if out.trim().is_empty() {
            return Err(IpcError::Protocol("empty reply".into()));
        }
        let resp: Response =
            serde_json::from_str(&out).map_err(|e| IpcError::Protocol(e.to_string()))?;
        if let Some(err) = resp.error {
            return Err(IpcError::Remote {
                code: err.code,
                message: err.message,
            });
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

struct Subscriber {
    id: u64,
    tx: mpsc::SyncSender<String>,
    filter: Vec<String>,
}

#[derive(Default)]
struct HubInner {
    next_id: u64,
    subscribers: Vec<Subscriber>,
    /// Next operation sequence number handed out by [`EventHub::begin_operation`].
    next_seq: u64,
    /// Next sequence number whose events may be delivered.
    next_flush: u64,
    /// Completed operations waiting for an earlier sequence to finish.
    pending: BTreeMap<u64, Vec<(String, Value)>>,
    /// Once sealed, no event can be delivered after the final shutdown notice.
    closed: bool,
}

/// In-process fan-out for event subscribers.
///
/// Each subscriber may carry a filter: `events --event wallpaper.changed` used
/// to be accepted and ignored, so the client received everything.
///
/// Sequenced operations must use [`EventHub::begin_operation`]: sequence
/// allocation is ordered under the same lock that serialises the delivery
/// queue, so a later operation cannot overtake an earlier one even when its
/// worker finishes first. Direct [`EventHub::publish`] remains for unsequenced
/// notices (readiness, backend availability, tests).
pub struct EventHub {
    inner: Mutex<HubInner>,
}

/// One logically ordered operation that emits zero or more events.
///
/// Dropping the value finishes the operation (publishing any emitted events in
/// sequence order), so error paths still advance the delivery barrier.
pub struct EventOperation {
    hub: Arc<EventHub>,
    seq: u64,
    events: Vec<(String, Value)>,
    finished: bool,
}

impl EventOperation {
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Queue an event for this operation. The `seq` field is set automatically
    /// so every subscriber observes the operation's real sequence number.
    pub fn emit(&mut self, event: &str, mut params: Value) {
        if let Some(object) = params.as_object_mut() {
            object.insert("seq".into(), Value::from(self.seq));
        }
        self.events.push((event.to_string(), params));
    }

    pub fn finish(mut self) {
        self.finish_inner();
    }

    fn finish_inner(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let events = std::mem::take(&mut self.events);
        self.hub.commit_operation(self.seq, events);
    }
}

impl Drop for EventOperation {
    fn drop(&mut self) {
        self.finish_inner();
    }
}

/// Removes a subscriber from the hub when its connection ends (including EOF
/// while no events are being published).
pub struct Subscription {
    hub: Arc<EventHub>,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut inner = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.subscribers.retain(|s| s.id != self.id);
    }
}

/// Event names requested by an `events.subscribe` call (empty = all).
fn event_filter(params: &Value) -> Vec<String> {
    params
        .get("events")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn dispatch_event(inner: &mut HubInner, event: &str, params: Value) {
    let line = serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "method": event,
        "params": params,
    }))
    .expect("event serializable");
    inner.subscribers.retain(|sub| {
        if !sub.filter.is_empty() && !sub.filter.iter().any(|f| f == event) {
            return true; // subscribed to other events
        }
        // A subscriber that cannot keep up is dropped instead of growing the
        // queue without bound; its connection then ends and it can resubscribe.
        sub.tx.try_send(line.clone()).is_ok()
    });
}

impl EventHub {
    pub fn new() -> Arc<Self> {
        Self::new_at(1)
    }

    /// Create a hub whose first operation sequence number is `next_seq`
    /// (continuing after the last sequence persisted in state).
    pub fn new_at(next_seq: u64) -> Arc<Self> {
        let start = next_seq.max(1);
        Arc::new(Self {
            inner: Mutex::new(HubInner {
                next_seq: start,
                next_flush: start,
                ..HubInner::default()
            }),
        })
    }

    pub fn publish(self: &Arc<Self>, event: &str, params: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.closed {
            dispatch_event(&mut inner, event, params);
        }
    }

    /// Deliver the final shutdown notice and reject every later event, so a
    /// detached request handler cannot publish after `stopping`.
    pub fn seal_with_event(self: &Arc<Self>, event: &str, params: Value) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        dispatch_event(&mut inner, event, params);
        inner.closed = true;
    }

    /// Reserve the next sequence number for a logical operation. The returned
    /// operation's events are held until every earlier operation has finished.
    pub fn begin_operation(self: &Arc<Self>) -> EventOperation {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        EventOperation {
            hub: Arc::clone(self),
            seq,
            events: Vec::new(),
            finished: false,
        }
    }

    fn commit_operation(&self, seq: u64, events: Vec<(String, Value)>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed {
            return;
        }
        inner.pending.insert(seq, events);
        loop {
            let flush = inner.next_flush;
            let Some(batch) = inner.pending.remove(&flush) else {
                break;
            };
            for (event, params) in batch {
                dispatch_event(&mut inner, &event, params);
            }
            inner.next_flush = inner.next_flush.saturating_add(1);
        }
        // Defensive: discard stale entries if a sequence was already passed
        // (only possible if the persisted state and hub start ever diverge).
        let flush = inner.next_flush;
        inner.pending.retain(|&queued, _| queued >= flush);
    }

    #[cfg(test)]
    fn next_sequence(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_seq
    }

    fn subscribe(
        self: &Arc<Self>,
        filter: Vec<String>,
    ) -> Option<(Subscription, mpsc::Receiver<String>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.subscribers.len() >= MAX_SUBSCRIBERS {
            return None;
        }
        let id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        let (tx, rx) = mpsc::sync_channel(EVENT_QUEUE);
        inner.subscribers.push(Subscriber { id, tx, filter });
        Some((
            Subscription {
                hub: Arc::clone(self),
                id,
            },
            rx,
        ))
    }

    #[cfg(test)]
    fn subscriber_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .subscribers
            .len()
    }
}

/// Request handler implemented by the daemon.
pub trait Handler: Send + Sync + 'static {
    fn handle(&self, method: &str, params: &Value) -> Result<Value, RpcError>;

    /// True once a request (or a signal) asked the daemon to stop. The server
    /// checks it after writing a reply so `daemon.quit` is answered before the
    /// process shuts down, and the accept loop can leave cleanly.
    fn stopping(&self) -> bool {
        false
    }

    /// Called exactly once after `stopping()` became true: stop external work
    /// (players), publish the final event and wake the accept loop. Must be
    /// idempotent.
    fn on_shutdown(&self) {}

    /// Block until shutdown side effects (`on_shutdown`) have completed so the
    /// accept loop cannot exit the process while players/hooks are stopping.
    fn wait_for_shutdown(&self) {}
}

/// Exclusive per-socket startup lock. Acquire this before loading config,
/// opening engines or starting threads so a losing second instance fails
/// without touching the running daemon's state; pass it to [`Server::bind_with_lock`].
pub struct StartupLock {
    file: std::fs::File,
}

pub fn acquire_startup_lock(path: &Path) -> Result<StartupLock, IpcError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.exists() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut lock_name = path.file_name().unwrap_or_default().to_os_string();
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    let mut lock_opts = std::fs::OpenOptions::new();
    lock_opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_opts
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let lock = lock_opts.open(&lock_path)?;
    #[cfg(unix)]
    {
        // A shutting-down daemon may hold the flock for a brief moment while
        // its worker/players finish, then a new process (or `daemon restart`)
        // races in immediately. Retry a short bounded window instead of
        // reporting failure to a legitimate start; a truly running daemon still
        // makes the start fail after this ≤500 ms probe.
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            let busy = err.kind() == std::io::ErrorKind::WouldBlock
                || matches!(err.raw_os_error(), Some(libc::EAGAIN) | Some(libc::EINTR));
            if !busy || std::time::Instant::now() >= deadline {
                return Err(IpcError::Protocol(format!(
                    "another daemon is starting or running for {}",
                    path.display()
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(StartupLock { file: lock })
}

/// Non-blocking probe used by `daemon restart` to wait for the old process to
/// finish its shutdown side effects and release the exclusive startup lock.
pub fn startup_lock_busy(path: &Path) -> bool {
    let mut lock_name = path.file_name().unwrap_or_default().to_os_string();
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let Ok(lock) = opts.open(&lock_path) else {
        return false;
    };
    #[cfg(unix)]
    {
        let rc = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            unsafe {
                libc::flock(lock.as_raw_fd(), libc::LOCK_UN);
            }
            false
        } else {
            let err = std::io::Error::last_os_error();
            err.kind() == std::io::ErrorKind::WouldBlock
                || matches!(err.raw_os_error(), Some(libc::EAGAIN) | Some(libc::EINTR))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = lock;
        false
    }
}

struct ConnectionGuard(Arc<AtomicUsize>);
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Blocking multi-threaded server. Each connection gets a bounded thread; each
/// request on that connection is answered in order. `events.subscribe` parks the
/// connection as a subscriber until it disconnects.
pub struct Server {
    listener: UnixListener,
    active: Arc<AtomicUsize>,
    socket_path: PathBuf,
    /// Held until after the socket is unlinked (stable lock inode; never
    /// unlinked to avoid the flock-unlink race). Released explicitly before the
    /// remaining handler/engine teardown so a restart can bind promptly.
    _lock: Option<std::fs::File>,
}

impl Server {
    pub fn bind(path: &Path) -> Result<Self, IpcError> {
        let lock = acquire_startup_lock(path)?;
        Self::bind_with_lock(path, lock)
    }

    /// Bind using an already acquired startup lock (so the caller could acquire
    /// ownership before loading config or initializing engines/threads).
    pub fn bind_with_lock(path: &Path, lock: StartupLock) -> Result<Self, IpcError> {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            #[cfg(unix)]
            let is_socket = {
                use std::os::unix::fs::FileTypeExt;
                meta.file_type().is_socket()
            };
            #[cfg(not(unix))]
            let is_socket = false;
            if !is_socket {
                return Err(IpcError::Protocol(format!(
                    "refusing to replace non-socket path {}",
                    path.display()
                )));
            }
            if is_live(path) {
                return Err(IpcError::Protocol(format!(
                    "another daemon owns {}",
                    path.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.uid() != unsafe { libc::geteuid() } {
                    return Err(IpcError::Protocol(format!(
                        "refusing to remove socket owned by another user: {}",
                        path.display()
                    )));
                }
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
                let _ = std::fs::remove_file(path);
                return Err(IpcError::Io(e));
            }
        }
        Ok(Self {
            listener,
            active: Arc::new(AtomicUsize::new(0)),
            socket_path: path.to_path_buf(),
            _lock: Some(lock.file),
        })
    }

    pub fn run<H: Handler>(mut self, handler: Arc<H>, hub: Arc<EventHub>) -> Result<(), IpcError> {
        loop {
            // A shutdown request wakes this loop with a throw-away connection
            // (see `Daemon::on_shutdown`), then this check leaves cleanly.
            if handler.stopping() {
                break;
            }
            // Also bound the accept wait so shutdown cannot hang if the wake
            // connection fails (for example when the session directory or
            // socket path was already removed during teardown).
            #[cfg(unix)]
            {
                let mut pfd = libc::pollfd {
                    fd: self.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
                if rc == 0 {
                    continue;
                }
                if rc < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    eprintln!("lugwall: accept poll failed: {err}");
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            }
            let stream = match self.listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                // `accept` failing persistently (EMFILE, …) used to spin a core.
                Err(e) => {
                    eprintln!("lugwall: accept failed: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            };
            if handler.stopping() {
                break;
            }
            if self.active.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                drop(stream);
                continue;
            }
            self.active.fetch_add(1, Ordering::SeqCst);
            let guard = ConnectionGuard(Arc::clone(&self.active));
            let handler = Arc::clone(&handler);
            let hub = Arc::clone(&hub);
            std::thread::spawn(move || {
                let _guard = guard;
                serve_conn(stream, &*handler, &hub);
            });
        }
        // `daemon.quit` may have stopped the accept loop before its connection
        // thread finished `on_shutdown`; wait for players/hooks to be reaped.
        handler.wait_for_shutdown();
        // Unlink the socket while the startup lock is still held so a new
        // daemon cannot bind a replacement that we then remove. Release the
        // lock immediately afterwards instead of waiting for the remaining
        // handler/engine drops, so `daemon restart` can bind without a race.
        let _ = std::fs::remove_file(&self.socket_path);
        drop(self._lock.take());
        Ok(())
    }
}

fn peer_closed(stream: &UnixStream) -> bool {
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
    rc > 0 && (pfd.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR)) != 0
}

#[cfg(unix)]
fn peer_allowed(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    rc == 0 && cred.uid == unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn peer_allowed(_stream: &UnixStream) -> bool {
    true
}

fn serve_conn<H: Handler>(stream: UnixStream, handler: &H, hub: &Arc<EventHub>) {
    if !peer_allowed(&stream) {
        return;
    }
    let mut reader = match stream.try_clone() {
        Ok(s) => BufReader::new(s),
        Err(e) => {
            eprintln!("lugwall: cannot split connection: {e}");
            return;
        }
    };
    let mut writer = stream;
    if let Err(e) = reader.get_ref().set_read_timeout(Some(CONNECTION_TIMEOUT)) {
        eprintln!("lugwall: cannot set connection timeout: {e}");
    }
    if let Err(e) = writer.set_write_timeout(Some(CONNECTION_WRITE_TIMEOUT)) {
        eprintln!("lugwall: cannot set write timeout: {e}");
    }
    loop {
        let mut line = String::new();
        let read = reader.by_ref().take(MAX_LINE).read_line(&mut line);
        match read {
            Ok(0) => break, // EOF
            Ok(_) => {}
            Err(_) => break,
        }
        if line.len() as u64 >= MAX_LINE && !line.ends_with('\n') {
            let resp = Response::err(None, -32700, "request line too long");
            let _ = write_line(&mut writer, &resp);
            break;
        }
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let resp = Response::err(None, -32700, format!("parse error: {e}"));
                let _ = write_line(&mut writer, &resp);
                continue;
            }
        };

        if req.method == methods::EVENTS_SUBSCRIBE {
            // Register before acknowledging: a client that acts on the ack
            // must not miss an event published between ack and registration.
            let Some((subscription, rx)) = hub.subscribe(event_filter(&req.params)) else {
                let resp = Response::err(
                    req.id,
                    Response::ENGINE_FAILED,
                    "too many event subscribers",
                );
                let _ = write_line(&mut writer, &resp);
                continue;
            };
            let resp = Response::ok(req.id, serde_json::json!({"subscribed": true}));
            if write_line(&mut writer, &resp).is_err() {
                break;
            }
            loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(msg) => {
                        if writeln!(writer, "{msg}").is_err() || writer.flush().is_err() {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if peer_closed(&writer) {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            drop(subscription);
            break;
        }

        let resp = match handler.handle(&req.method, &req.params) {
            Ok(result) => Response::ok(req.id, result),
            Err(err) => Response {
                jsonrpc: "2.0".into(),
                id: req.id,
                result: None,
                error: Some(err),
            },
        };
        let wrote = write_line(&mut writer, &resp).is_ok();
        if handler.stopping() {
            // The reply is on the wire (or the client already went away); now
            // stop players, publish the final event and wake the accept loop.
            handler.on_shutdown();
            break;
        }
        if !wrote {
            break;
        }
    }
}

fn write_line(writer: &mut UnixStream, resp: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_string(resp).expect("response serializable");
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

/// Collected params helper: fetch an optional string field.
pub fn opt_str(params: &Value, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Collected params helper: fetch a required string field.
pub fn req_str(params: &Value, key: &str) -> Result<String, RpcError> {
    opt_str(params, key).ok_or_else(|| RpcError {
        code: Response::INVALID_PARAMS,
        message: format!("missing required param '{key}'"),
        data: None,
    })
}

#[cfg(test)]
mod tests;

use super::*;

/// The daemon has no public command surface: it runs as the hidden
/// `lugwall __daemon` mode of the main executable and is started and managed
/// by `lugwall daemon run|restart|status|stop`. The user service invokes the
/// hidden mode directly, so the flags below are a transport detail of the
/// launcher and the unit, not a second user interface.
pub(super) fn print_usage() {
    eprintln!(
        "lugwall __daemon [--foreground] [--socket PATH] [--config PATH] [--state PATH]\n\
         \n\
         This is the Lugwall daemon. Start it with `lugwall daemon run`\n\
         (or `lugwall daemon restart`), and inspect it with `lugwall status`.\n\
         \n\
         --foreground  stay attached (default when stdout is not a terminal)\n\
         --socket PATH override the IPC socket path\n\
         --config PATH override the config path\n\
         --state PATH  override the state file path"
    );
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DaemonArgs {
    pub(super) foreground: bool,
    pub(super) socket: Option<PathBuf>,
    pub(super) config: Option<PathBuf>,
    pub(super) state: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParsedDaemonArgs {
    Run(DaemonArgs),
    Help,
}

/// Parse the transport options after `lugwall __daemon`.
///
/// Arguments stay as `OsString` until a value is assigned to a `PathBuf`, so
/// filesystem paths keep arbitrary non-UTF-8 bytes on Unix. Only the unknown
/// argument error renders a lossy string for the user.
pub(super) fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<ParsedDaemonArgs, OsString> {
    let mut args = args.into_iter();
    let mut parsed = DaemonArgs::default();
    while let Some(arg) = args.next() {
        let flag = arg.as_os_str();
        if flag == OsStr::new("--foreground") {
            parsed.foreground = true;
        } else if flag == OsStr::new("--socket") {
            parsed.socket = args.next().map(PathBuf::from);
        } else if flag == OsStr::new("--config") {
            parsed.config = args.next().map(PathBuf::from);
        } else if flag == OsStr::new("--state") {
            parsed.state = args.next().map(PathBuf::from);
        } else if flag == OsStr::new("-h") || flag == OsStr::new("--help") {
            return Ok(ParsedDaemonArgs::Help);
        } else {
            return Err(arg);
        }
    }
    Ok(ParsedDaemonArgs::Run(parsed))
}

/// Entry point for the hidden `lugwall __daemon ...` mode.
///
/// `args` are the transport options after `__daemon`; the public CLI never
/// routes its daemon lifecycle commands through this function.
pub fn main(args: impl IntoIterator<Item = OsString>) {
    bound_glibc_arenas();
    let parsed = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(other) => {
            eprintln!(
                "lugwall: unexpected argument '{}' \
                 (start it with `lugwall daemon run`)",
                other.to_string_lossy()
            );
            std::process::exit(2);
        }
    };
    let DaemonArgs {
        foreground,
        socket,
        config,
        state,
    } = match parsed {
        ParsedDaemonArgs::Run(args) => args,
        ParsedDaemonArgs::Help => {
            print_usage();
            return;
        }
    };

    // Background by default: re-spawn detached with --foreground and block
    // until the child reports that it actually started (socket bound, engines
    // open). Otherwise `lugwall daemon run && lugwall status` raced, and every
    // startup failure was written to /dev/null while the wrapper exited 0.
    if !foreground {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                eprintln!("lugwall: cannot locate own binary: {e}");
                std::process::exit(1);
            }
        };
        let (reader, writer) = match std::io::pipe() {
            Ok(pipe) => pipe,
            Err(e) => {
                eprintln!("lugwall: cannot create the readiness pipe: {e}");
                std::process::exit(1);
            }
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("__daemon").arg("--foreground");
        if let Some(s) = &socket {
            cmd.arg("--socket").arg(s);
        }
        if let Some(c) = &config {
            cmd.arg("--config").arg(c);
        }
        if let Some(s) = &state {
            cmd.arg("--state").arg(s);
        }
        cmd.stdin(std::process::Stdio::null())
            // stdout is the one-line readiness channel (see `Ready`).
            .stdout(std::process::Stdio::from(writer))
            .stderr(std::process::Stdio::null())
            .env("LUGWALL_READY", "1");
        match cmd.spawn() {
            Ok(child) => std::process::exit(wait_for_ready(child, reader)),
            Err(e) => {
                eprintln!("lugwall: cannot detach: {e}");
                std::process::exit(1);
            }
        }
    }

    let mut ready = Ready::detect();
    if let Err(e) = serve(socket, config, state, &mut ready) {
        eprintln!("lugwall: {e}");
        ready.fail(&e);
        std::process::exit(1);
    }
}

/// How long the background parent waits for the child's readiness line.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Upper bound on the first palette/paint pass before readiness is published.
/// A cold video poster decode or a slow hook must not turn `lugwall daemon run`
/// into an indefinite block; 10 s is above a normal still-image startup and
/// below the parent's 15 s readiness timeout.
const STARTUP_PAINT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One-shot readiness channel for the background path.
///
/// The parent spawns the child with stdout on a pipe and `LUGWALL_READY=1`;
/// the child writes exactly one line (`ready` or `error <message>`) once it has
/// bound the socket. This makes startup failures visible to the caller's exit
/// code and stderr without `fork` or fd surgery.
pub(super) struct Ready {
    out: Option<std::io::Stdout>,
    sent: bool,
}

impl Ready {
    pub(super) fn detect() -> Self {
        Self {
            out: std::env::var_os("LUGWALL_READY").map(|_| std::io::stdout()),
            sent: false,
        }
    }

    pub(super) fn ready(&mut self) {
        if let Some(out) = self.out.as_mut().filter(|_| !self.sent) {
            let _ = writeln!(out, "ready");
            let _ = out.flush();
            self.sent = true;
        }
    }

    pub(super) fn fail(&mut self, message: &str) {
        if let Some(out) = self.out.as_mut().filter(|_| !self.sent) {
            let _ = writeln!(out, "error {message}");
            let _ = out.flush();
            self.sent = true;
        }
    }
}

/// Wait for the child's readiness line and translate it into an exit code.
/// A dead child (EOF before a line) contributes its own exit code.
pub(super) fn wait_for_ready(mut child: std::process::Child, reader: std::io::PipeReader) -> i32 {
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    std::thread::spawn({
        use std::io::BufRead;
        let mut lines = std::io::BufReader::new(reader).lines();
        move || loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if tx.send(Some(line)).is_err() {
                        break;
                    }
                }
                Some(Err(_)) | None => {
                    let _ = tx.send(None);
                    break;
                }
            }
        }
    });
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            eprintln!(
                "lugwall: no readiness signal within {}s; stopping the daemon",
                READY_TIMEOUT.as_secs()
            );
            let _ = child.kill();
            let _ = child.wait();
            return 1;
        }
        match rx.recv_timeout(left) {
            Ok(Some(line)) => {
                let line = line.trim();
                if line == "ready" {
                    return 0;
                }
                if let Some(message) = line.strip_prefix("error ") {
                    eprintln!("lugwall: {message}");
                    let _ = child.wait();
                    return 1;
                }
                // A descendant helper can write to the inherited stdout; the
                // protocol is prefix-matched and noise is ignored.
            }
            Ok(None) => {
                let status = child.wait();
                eprintln!("lugwall: daemon exited before reporting readiness");
                return status.ok().and_then(|s| s.code()).unwrap_or(1).max(1);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.wait();
                return status.ok().and_then(|s| s.code()).unwrap_or(1).max(1);
            }
        }
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(super) fn bound_glibc_arenas() {
    // The daemon runs several short-lived/native workers (FFmpeg decoders,
    // preparation workers) that allocate full-frame buffers. glibc otherwise
    // keeps a separate 64 MiB arena per thread after it exits, which dominated
    // RSS after playback cycles even though every frame was released. Bounding
    // the arena pool keeps allocation reuse predictable; it does not trim or
    // paper over retained Rust/C objects.
    // Also pin the mmap threshold: glibc otherwise raises it dynamically after
    // the first large free, so subsequent full-frame image buffers land in the
    // brk heap and stay resident for the daemon's lifetime even after they are
    // released. Buffers above the fixed threshold are unmapped on drop; the
    // animated pipeline reuses its frame buffers instead of relying on this.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 256 * 1024);
        libc::mallopt(libc::M_TOP_PAD, 0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(super) fn bound_glibc_arenas() {}

pub(super) fn serve(
    socket: Option<PathBuf>,
    config: Option<PathBuf>,
    state: Option<PathBuf>,
    ready: &mut Ready,
) -> Result<(), String> {
    let socket_path = socket.unwrap_or_else(crate::ipc::socket_path);
    // Acquire the exclusive startup lock before opening engines/caches or
    // starting threads: a losing second instance must fail before touching the
    // running daemon's state, and a restart cannot race the old process's
    // shutdown cleanup.
    let startup_lock = crate::ipc::acquire_startup_lock(&socket_path)
        .map_err(|e| format!("{e} (is another daemon running?)"))?;
    // Fail fast if an older daemon (or a live listener) already owns the
    // socket. The lock above is authoritative for new daemons.
    if crate::ipc::is_live(&socket_path) {
        return Err(format!(
            "another daemon owns {} (is another daemon running?)",
            socket_path.display()
        ));
    }
    let config_path = config.unwrap_or_else(Config::default_path);
    let state_path = state.unwrap_or_else(paths::state_path);
    let config = Config::load(&config_path).map_err(|e| e.to_string())?;
    // First run: populating the user template directory is safe (copies only
    // missing files) and keeps the system examples discoverable. This runs
    // before the first render, so a fresh install does not spend its first
    // startup reporting unresolved templates.
    if let Some(seeded) = app::seed_user_templates(&config) {
        eprintln!(
            "lugwall: seeded {} default templates into {} ({} already present)",
            seeded.copied.len(),
            config.templates_dir().display(),
            seeded.skipped.len()
        );
        for error in &seeded.errors {
            eprintln!("lugwall: cannot seed a template: {error}");
        }
    }
    let daemon = Daemon::from_config(config, config_path, state_path)?;
    *lugwall_wallpaper::locks::lock(&daemon.socket_path) = Some(socket_path.clone());

    // Signals: reload on HUP, orderly shutdown on TERM/INT. Calling
    // `process::exit` from this thread would skip player teardown and the
    // `daemon.quit` reply.
    {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        use signal_hook::iterator::Signals;
        let d = Arc::clone(&daemon);
        let mut signals =
            Signals::new([SIGTERM, SIGINT, SIGHUP]).map_err(|e| format!("signals: {e}"))?;
        std::thread::spawn(move || {
            for sig in signals.forever() {
                if sig == SIGHUP {
                    // A broken config edit must be visible, not silently ignored.
                    if let Err(e) = d.reload() {
                        eprintln!("lugwall: reload failed: {}", e.message);
                    }
                } else {
                    d.begin_stop();
                    d.perform_shutdown();
                }
            }
        });
    }

    // Follow workspace switches (best effort; the daemon works without it).
    {
        let daemon = Arc::clone(&daemon);
        lugwall_wallpaper::watch::watch(move |switch| daemon.pipeline.request_switch(switch));
    }

    let server =
        crate::ipc::Server::bind_with_lock(&socket_path, startup_lock).map_err(|e| match e {
            crate::ipc::IpcError::Protocol(msg) => format!("{msg} (is another daemon running?)"),
            other => other.to_string(),
        })?;
    // Restrict socket permissions to the owner.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    // Paint the active mapping before reporting ready: the shell starts when
    // `lugwall daemon run` returns, and a client-triggered fallback paint
    // before ours would animate twice. The wait is bounded so a cold decode or
    // a slow hook cannot block startup forever.
    match daemon
        .pipeline
        .startup_chain()
        .recv_timeout(STARTUP_PAINT_TIMEOUT)
    {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => eprintln!(
            "lugwall: startup paint did not finish within {}s; reporting ready",
            STARTUP_PAINT_TIMEOUT.as_secs()
        ),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            eprintln!("lugwall: the startup paint worker stopped before reporting ready")
        }
    }

    // Startup succeeded: tell the parent (background path) and subscribers.
    daemon.publish_ready();
    ready.ready();

    let hub = Arc::clone(&daemon.hub);
    let result = server.run(daemon, hub).map_err(|e| format!("ipc: {e}"));
    result
}

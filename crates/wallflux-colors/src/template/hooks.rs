//! Running template hooks (`sh -c`) with a hard timeout.
//!
//! A hook is a user command with a side effect (reload a bar, restart a
//! compositor), not part of producing the theme: a failing or wedged hook is
//! reported and never blocks the remaining templates.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// A hook that runs longer than this is killed with its whole process group.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum diagnostic output kept from a hook's stderr. Stdout is drained and
/// discarded: a noisy hook must not grow memory without bound while it runs.
const MAX_DIAGNOSTIC: usize = 64 * 1024;

/// Run `command` through `sh -c` in `cwd`, killing it after [`HOOK_TIMEOUT`].
pub fn run(command: &str, cwd: Option<&Path>) -> Result<(), String> {
    run_timeout_env(command, cwd, HOOK_TIMEOUT, &[])
}

/// Run a hook with additional environment variables (used to pass wallpaper
/// paths without splicing untrusted bytes into shell syntax).
pub fn run_env(command: &str, cwd: Option<&Path>, envs: &[(&str, &str)]) -> Result<(), String> {
    run_timeout_env(command, cwd, HOOK_TIMEOUT, envs)
}

/// [`run`] with an explicit timeout (tests use short ones).
pub fn run_timeout(command: &str, cwd: Option<&Path>, timeout: Duration) -> Result<(), String> {
    run_timeout_env(command, cwd, timeout, &[])
}

fn run_timeout_env(
    command: &str,
    cwd: Option<&Path>,
    timeout: Duration,
    envs: &[(&str, &str)],
) -> Result<(), String> {
    if wallflux_core::cancel::is_stopped() {
        return Err("daemon is stopping".into());
    }
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .envs(envs.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    // Own process group: killing on timeout must take the whole tree, not just
    // `sh` (a `cmd &` grandchild used to survive).
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot run sh -c: {e}"))?;
    let pid = child.id() as i32;
    let _active = ActiveHook::register(pid);
    let deadline = Instant::now() + timeout;

    let (timed_out, status, err) = match wait_bounded(&mut child, pid, deadline) {
        Ok(outcome) => outcome,
        Err(e) => {
            kill_group(pid, &mut child);
            return Err(e);
        }
    };
    let err = String::from_utf8_lossy(&err).trim().to_string();
    if timed_out {
        return Err(format!("timed out after {}s: {command}", timeout.as_secs()));
    }
    match status {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(if err.is_empty() {
            format!("exit {status}")
        } else {
            format!("exit {status}: {err}")
        }),
        None => Err(format!("cannot read the exit status: {err}")),
    }
}

/// Outcome of waiting for a hook: `(timed_out, exit_status, bounded_stderr)`.
fn wait_bounded(
    child: &mut Child,
    pid: i32,
    deadline: Instant,
) -> Result<(bool, Option<std::process::ExitStatus>, Vec<u8>), String> {
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if let Some(pipe) = stdout.as_ref() {
            set_nonblocking(pipe.as_raw_fd());
        }
        if let Some(pipe) = stderr.as_ref() {
            set_nonblocking(pipe.as_raw_fd());
        }
    }

    let mut err = Vec::new();
    let mut status = None;
    let mut timed_out = false;
    let mut pause = Duration::from_millis(1);

    loop {
        // Cap work per iteration so a continuously readable pipe (`yes >&2`)
        // cannot keep us inside the drain loop past the deadline.
        drain_pipe(&mut stdout, None, 64 * 1024);
        drain_pipe(&mut stderr, Some(&mut err), 64 * 1024);
        if wallflux_core::cancel::is_stopped() {
            kill_group(pid, child);
            return Err("daemon is stopping".into());
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(Some(code)) => {
                    status = Some(code);
                    // Do not signal the group after reaping (the PID could be
                    // reused); dropping the pipe handles below is sufficient to
                    // stop waiting for any background descendant.
                    drain_pipe(&mut stdout, None, 64 * 1024);
                    drain_pipe(&mut stderr, Some(&mut err), 64 * 1024);
                    break;
                }
                Ok(None) => {}
                Err(e) => return Err(format!("cannot wait for sh -c: {e}")),
            }
        } else {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            kill_group(pid, child);
            timed_out = true;
            status = child.wait().ok();
            // Do not wait for EOF: a descendant that escaped the group may
            // still hold the write end. Just read what is already buffered.
            drain_pipe(&mut stdout, None, 64 * 1024);
            drain_pipe(&mut stderr, Some(&mut err), 64 * 1024);
            break;
        }

        let remaining = deadline.saturating_duration_since(now);
        // Poll the pipes when they are open. This drains arbitrary output
        // without blocking the timeout.
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut fds: Vec<libc::pollfd> = Vec::with_capacity(2);
            if let Some(pipe) = stdout.as_ref() {
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                    revents: 0,
                });
            }
            if let Some(pipe) = stderr.as_ref() {
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
                    revents: 0,
                });
            }
            if !fds.is_empty() {
                let wait_ms = remaining.as_millis().clamp(1, 20) as i32;
                let rc =
                    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms) };
                if rc < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    return Err(format!(
                        "cannot poll sh -c output: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            } else {
                std::thread::sleep(remaining.min(pause));
                pause = (pause * 2).min(Duration::from_millis(20));
            }
        }
        #[cfg(not(unix))]
        {
            std::thread::sleep(remaining.min(pause));
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }
    Ok((timed_out, status, err))
}

#[cfg(unix)]
fn set_nonblocking(fd: std::os::fd::RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Read whatever is currently available from a pipe without blocking.
/// `keep` receives at most [`MAX_DIAGNOSTIC`] bytes; `None` discards output.
fn drain_pipe<R: Read>(pipe: &mut Option<R>, mut keep: Option<&mut Vec<u8>>, budget: usize) {
    let Some(reader) = pipe.as_mut() else {
        return;
    };
    let mut buf = [0u8; 8192];
    let mut read_total = 0usize;
    while read_total < budget {
        match reader.read(&mut buf) {
            Ok(0) => {
                *pipe = None;
                break;
            }
            Ok(n) => {
                read_total += n;
                if let Some(out) = keep.as_deref_mut() {
                    let room = MAX_DIAGNOSTIC.saturating_sub(out.len());
                    let take = room.min(n);
                    if take > 0 {
                        out.extend_from_slice(&buf[..take]);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                *pipe = None;
                break;
            }
        }
    }
}

/// Kill a timed-out child's whole process group, then reap it.
fn kill_group(pid: i32, child: &mut Child) {
    #[cfg(unix)]
    if pid > 1 {
        // The group id is the child's pid (see `process_group(0)` above).
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// Active hook registry: daemon shutdown kills any hook still running.
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn active_hooks() -> &'static std::sync::Mutex<std::collections::HashSet<i32>> {
    static ACTIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<i32>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

struct ActiveHook {
    #[cfg(unix)]
    pid: i32,
}

impl ActiveHook {
    fn register(pid: i32) -> Self {
        #[cfg(unix)]
        {
            if pid > 1 {
                if let Ok(mut set) = active_hooks().lock() {
                    set.insert(pid);
                }
            }
            Self { pid }
        }
        #[cfg(not(unix))]
        {
            let _ = pid;
            Self {}
        }
    }
}

impl Drop for ActiveHook {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.pid > 1 {
            if let Ok(mut set) = active_hooks().lock() {
                set.remove(&self.pid);
            }
        }
    }
}

/// Kill every hook process group still running (used by daemon shutdown so a
/// slow configured hook cannot outlive the daemon or delay exit for 10 s).
#[cfg(unix)]
pub fn kill_active() {
    let pids: Vec<i32> = active_hooks()
        .lock()
        .map(|set| set.iter().copied().collect())
        .unwrap_or_default();
    for pid in pids {
        if pid > 1 {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
    }
}

/// Non-Unix builds have no process groups; nothing to kill here.
#[cfg(not(unix))]
pub fn kill_active() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quick_hook_returns_promptly() {
        let started = Instant::now();
        assert!(run_timeout("true", None, Duration::from_secs(5)).is_ok());
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "a trivial hook took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_failing_hook_reports_its_status_and_stderr() {
        let err = run_timeout("echo boom >&2; exit 3", None, Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("exit"), "{err}");
        assert!(err.contains("boom"), "{err}");
    }

    /// A hook may write more than a pipe buffer without looking like a timeout,
    /// and a timed-out hook takes its whole process group with it.
    #[test]
    fn output_is_drained_and_the_group_is_killed_on_timeout() {
        assert!(run_timeout(
            "head -c 200000 /dev/zero | tr '\\0' x",
            None,
            Duration::from_secs(10)
        )
        .is_ok());

        let started = Instant::now();
        let err = run_timeout(
            "sleep 30 & echo started; wait",
            None,
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout was not enforced"
        );
    }

    /// A background descendant that inherits the hook's pipes must neither
    /// hang the caller nor keep the hook alive after `sh` exits.
    #[test]
    fn background_descendant_holding_pipes_does_not_hang() {
        let started = Instant::now();
        run_timeout("sleep 1 & echo done", None, Duration::from_secs(2)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "hook waited for a background descendant: {:?}",
            started.elapsed()
        );
    }

    /// A descendant that escapes the process group can still hold the pipes;
    /// the timeout must return without joining a blocked reader thread.
    #[test]
    fn escaped_descendant_does_not_hang_past_timeout() {
        let started = Instant::now();
        let err = run_timeout(
            "setsid sleep 1 & sleep 10",
            None,
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "timeout was blocked by an escaped descendant: {:?}",
            started.elapsed()
        );
    }

    /// Diagnostic stderr is capped while stdout is still drained.
    #[test]
    fn output_capture_is_bounded() {
        let err = run_timeout(
            "head -c 500000 /dev/zero | tr '\\0' x >&2; exit 1",
            None,
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(
            err.len() <= MAX_DIAGNOSTIC + 100,
            "stderr was not capped: {} bytes",
            err.len()
        );
    }

    #[test]
    fn hooks_run_in_the_given_directory() {
        let dir = std::env::temp_dir().join(format!("wf-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run("touch marker", Some(&dir)).unwrap();
        assert!(dir.join("marker").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

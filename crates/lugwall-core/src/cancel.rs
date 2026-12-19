//! Process-wide cooperative cancellation for daemon shutdown.
//!
//! The daemon sets this flag before stopping its worker; long-running external
//! commands (hooks, ffmpeg) poll it between short waits and kill their own
//! process group promptly instead of outliving the daemon.

use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

/// Request cooperative shutdown for long-running helper processes.
pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

/// True once shutdown has been requested in this process.
pub fn is_stopped() -> bool {
    STOP.load(Ordering::SeqCst)
}

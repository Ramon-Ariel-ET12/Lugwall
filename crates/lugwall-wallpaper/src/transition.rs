//! Shared transition vocabulary and scheduler timing.
//!
//! Effect identity, easing and direction are defined once in `lugwall-core` and
//! re-exported here for the wallpaper API. CPU pixel execution lives in the
//! `lugwall-cpu` backend; the GPU backend lives in `lugwall-gpu`.

pub use lugwall_core::render::{direction_for, ease, Direction, Easing, Effect, TransitionSpec};
pub use lugwall_cpu::Transition;

/// Default switch animation length, long enough for every effect and easing
/// curve to be perceptible during normal workspace navigation. Override with
/// `[wallpaper] duration_ms` (50..=2000 ms).
pub const DEFAULT_DURATION_MS: u64 = 600;
/// Nominal sampling cadence. The scheduler schedules samples at `k / FPS`
/// deadlines and derives progress from elapsed time; if rendering takes
/// longer, overdue samples are skipped rather than stretching the timeline.
/// The live backend can still wait up to 3 ms for a free SHM slot, which
/// delays that backend call without changing the animation deadline.
pub const FPS: u64 = 60;

/// Nominal 60 Hz sample floor for `duration_ms` (at least two). This is a
/// diagnostic nominal count, not the exact number of frames rendered: the
/// scheduler always adds the final frame at `duration_ms`, so a duration that is
/// not a whole number of periods can have one more sample.
pub fn frame_count(duration_ms: u64) -> usize {
    ((duration_ms.clamp(50, 2000) * FPS) / 1000).max(2) as usize
}

/// Nominal frame spacing at [`FPS`] (truncated to nanoseconds). The scheduler
/// computes each deadline as `ceil(k / FPS)` instead of multiplying this value,
/// so deadlines do not drift.
pub fn frame_period() -> std::time::Duration {
    std::time::Duration::from_nanos(1_000_000_000 / FPS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_helpers_match_nominal_cadence() {
        assert_eq!(frame_period(), std::time::Duration::from_nanos(16_666_666));
        assert_eq!(frame_count(200), 12);
        assert_eq!(frame_count(50), 3);
        assert_eq!(frame_count(1), 3);
    }
}

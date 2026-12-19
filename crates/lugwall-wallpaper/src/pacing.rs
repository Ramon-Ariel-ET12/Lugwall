//! Frame scheduling for transitions.
//!
//! The scheduler is pure: it turns an elapsed duration since the animation
//! started into either a sleep until the next nominal 60 Hz frame deadline or a
//! frame to render now. [`crate::Engine`] supplies the wall clock, performs the
//! sleep, checks cancellation, renders and submits frames. The scheduler has no
//! knowledge of whether a selected frame was actually rendered or submitted.
//!
//! Nominal sample `k` (starting at 1) is due at `k / FPS` seconds, rounded up to
//! whole nanoseconds so `deadline(k)` never falls just before the true instant.
//! The animation always ends at exactly the configured duration, independent of
//! how many intermediate samples were skipped.

use std::time::Duration;

use crate::transition::FPS;

const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Wall-clock deadline of nominal sample `slot` (1-based).
fn deadline_nanos(slot: u64) -> u128 {
    (u128::from(slot) * NANOS_PER_SEC + u128::from(FPS) - 1) / u128::from(FPS)
}

fn deadline(slot: u64) -> Duration {
    let nanos = deadline_nanos(slot).min(u128::from(u64::MAX)) as u64;
    Duration::from_nanos(nanos)
}

/// Nominal sample slot that contains `elapsed`: the largest `k` whose deadline
/// has passed, or 0 before the first deadline.
fn slot_at(elapsed: Duration) -> u64 {
    ((elapsed.as_nanos() * u128::from(FPS)) / NANOS_PER_SEC) as u64
}

/// What the engine should do next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum SchedulerStep {
    /// Sleep this long, then ask again with a fresh elapsed time.
    Wait(Duration),
    /// A frame is selected for rendering now.
    Render(Frame),
    /// The animation already returned its final frame.
    Done,
}

/// A frame selected by the scheduler.
///
/// This is scheduling information only. Engine-side metrics count the frame
/// only after the renderer and backend calls actually happen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Frame {
    /// Linear progress in `0.0..=1.0`; easing is applied by the renderer.
    pub progress: f64,
    /// True for the exact incoming frame at the end of the configured duration.
    pub final_frame: bool,
    /// Nominal intermediate sample slots skipped before this frame.
    pub skipped: u32,
    /// Nominal deadline this frame belongs to, as an offset from the animation
    /// start. Intermediate frames use their 60 Hz sample deadline; the final
    /// frame uses `duration`.
    pub deadline: Duration,
}

/// Time-based sampler for one animation.
///
/// `next(elapsed)` is deterministic: the same sequence of elapsed readings
/// always produces the same waits, progress values, skipped-slot counts and
/// deadlines.
pub(crate) struct FrameScheduler {
    duration: Duration,
    /// Nominal intermediate samples strictly before `duration`.
    intermediate_slots: u64,
    /// Next nominal sample slot (1-based) that has not been accounted for.
    next_slot: u64,
    last_progress: f64,
    finished: bool,
}

impl FrameScheduler {
    pub fn new(duration_ms: u64) -> Self {
        let duration = Duration::from_millis(duration_ms.clamp(50, 2000));
        let mut intermediate_slots = 0;
        loop {
            let slot = intermediate_slots + 1;
            if deadline(slot) >= duration {
                break;
            }
            intermediate_slots = slot;
        }
        Self {
            duration,
            intermediate_slots,
            next_slot: 1,
            last_progress: 0.0,
            finished: false,
        }
    }

    /// Decide the next action given elapsed time since the animation started.
    pub fn next(&mut self, elapsed: Duration) -> SchedulerStep {
        if self.finished {
            return SchedulerStep::Done;
        }
        if elapsed >= self.duration {
            let processed = self
                .next_slot
                .saturating_sub(1)
                .min(self.intermediate_slots);
            let skipped = (self.intermediate_slots - processed) as u32;
            self.finished = true;
            self.last_progress = 1.0;
            return SchedulerStep::Render(Frame {
                progress: 1.0,
                final_frame: true,
                skipped,
                deadline: self.duration,
            });
        }

        let due = deadline(self.next_slot);
        if elapsed < due {
            // Never sleep past the end of the animation: the final frame is due
            // at `duration`, not at the next 60 Hz sample.
            return SchedulerStep::Wait(due.min(self.duration) - elapsed);
        }

        let current = slot_at(elapsed).max(self.next_slot);
        let skipped = (current - self.next_slot) as u32;
        let progress =
            (elapsed.as_secs_f64() / self.duration.as_secs_f64()).clamp(self.last_progress, 1.0);
        self.last_progress = progress;
        self.next_slot = current + 1;
        SchedulerStep::Render(Frame {
            progress,
            final_frame: false,
            skipped,
            deadline: deadline(current),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transition::{frame_count, Easing};

    #[derive(Debug)]
    enum Event {
        Selected {
            progress: f64,
            final_frame: bool,
            skipped: u32,
            deadline: Duration,
            at: Duration,
        },
        Done,
    }

    /// Drive the scheduler with deterministic simulated rendering costs.
    /// `render_cost(elapsed, frame_index)` is added after each selected frame.
    fn run(
        duration_ms: u64,
        mut render_cost: impl FnMut(Duration, usize) -> Duration,
    ) -> Vec<Event> {
        let mut scheduler = FrameScheduler::new(duration_ms);
        let mut elapsed = Duration::ZERO;
        let mut events = Vec::new();
        let mut guard = 0;
        loop {
            guard += 1;
            assert!(guard < 1000, "scheduler did not terminate");
            match scheduler.next(elapsed) {
                SchedulerStep::Wait(wait) => {
                    assert!(wait > Duration::ZERO, "busy loop with zero wait");
                    elapsed += wait;
                }
                SchedulerStep::Render(frame) => {
                    events.push(Event::Selected {
                        progress: frame.progress,
                        final_frame: frame.final_frame,
                        skipped: frame.skipped,
                        deadline: frame.deadline,
                        at: elapsed,
                    });
                    if frame.final_frame {
                        break;
                    }
                    let index = events.len();
                    elapsed += render_cost(elapsed, index);
                }
                SchedulerStep::Done => {
                    events.push(Event::Done);
                    break;
                }
            }
        }
        events
    }

    #[derive(Debug)]
    struct Rendered {
        progress: f64,
        final_frame: bool,
        skipped: u32,
        deadline: Duration,
        at: Duration,
    }

    fn rendered(events: &[Event]) -> Vec<Rendered> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Selected {
                    progress,
                    final_frame,
                    skipped,
                    deadline,
                    at,
                } => Some(Rendered {
                    progress: *progress,
                    final_frame: *final_frame,
                    skipped: *skipped,
                    deadline: *deadline,
                    at: *at,
                }),
                Event::Done => None,
            })
            .collect()
    }

    #[test]
    fn fast_rendering_waits_for_each_deadline() {
        let events = run(200, |_, _| Duration::from_millis(1));
        let frames = rendered(&events);
        assert_eq!(frames.len(), frame_count(200));
        assert!(!frames[0].final_frame);
        assert!(frames.last().unwrap().final_frame);
        assert_eq!(frames.last().unwrap().progress, 1.0);
        // First sample is due at one 60 Hz period, not at t=0.
        assert_eq!(frames[0].deadline, deadline(1));
        assert_eq!(frames[0].at, deadline(1));
        for (index, frame) in frames.iter().enumerate() {
            assert_eq!(
                frame.skipped, 0,
                "nothing should be skipped when rendering is fast"
            );
            if index + 1 < frames.len() {
                assert!(!frame.final_frame);
                let nominal = (index + 1) as f64 / frames.len() as f64;
                assert!(
                    (frame.progress - nominal).abs() < 1e-8,
                    "progress {} at sample {}",
                    frame.progress,
                    index + 1
                );
                assert_eq!(frame.deadline, deadline((index + 1) as u64));
            } else {
                assert_eq!(frame.at, Duration::from_millis(200));
                assert_eq!(frame.deadline, Duration::from_millis(200));
            }
        }
        assert_eq!(
            frames.iter().map(|f| f.skipped).sum::<u32>(),
            0,
            "fast rendering skips no slots"
        );
    }

    #[test]
    fn a_slow_frame_skips_the_overdue_slot_and_uses_current_progress() {
        // Frame 1 is selected on time, then rendering takes 40 ms: by the time
        // it ends the clock is at 56.67 ms (slot 3), so slot 2 is skipped and
        // the next frame uses progress at the real elapsed time, not 2/12.
        let mut scheduler = FrameScheduler::new(200);
        assert_eq!(
            scheduler.next(Duration::ZERO),
            SchedulerStep::Wait(deadline(1))
        );

        let first = match scheduler.next(deadline(1)) {
            SchedulerStep::Render(frame) => frame,
            other => panic!("expected render, got {other:?}"),
        };
        assert!(!first.final_frame);
        assert_eq!(first.skipped, 0);
        assert_eq!(first.deadline, deadline(1));
        assert!((first.progress - 1.0 / 12.0).abs() < 1e-8);

        let elapsed = deadline(1) + Duration::from_millis(40);
        let second = match scheduler.next(elapsed) {
            SchedulerStep::Render(frame) => frame,
            other => panic!("expected render, got {other:?}"),
        };
        let expected_slot = slot_at(elapsed);
        assert_eq!(expected_slot, 3);
        assert_eq!(second.skipped, 1, "slot 2 must be skipped");
        assert_eq!(second.deadline, deadline(3));
        assert!(
            (second.progress - elapsed.as_secs_f64() / 0.2).abs() < 1e-9,
            "progress must come from elapsed time"
        );
        assert!(
            second.progress > 2.0 / 12.0,
            "must not render slot 2's stale progress"
        );
    }

    #[test]
    fn a_long_render_skips_several_overdue_slots() {
        let events = run(200, |elapsed, index| {
            if index == 1 {
                // Finish at 80 ms: slots 2 and 3 are behind current time.
                Duration::from_millis(80) - elapsed
            } else {
                Duration::from_millis(1)
            }
        });
        let frames = rendered(&events);
        assert!(
            frames[1].skipped >= 2,
            "skipped {:?}, expected at least two",
            frames[1].skipped
        );
        assert!(frames[1].progress > 4.0 / 12.0 - 1e-9);
        let total_skipped: u32 = frames.iter().map(|f| f.skipped).sum();
        assert_eq!(frames.len() as u32 + total_skipped, frame_count(200) as u32);
        assert_eq!(frames.last().unwrap().progress, 1.0);
        assert!(frames.last().unwrap().final_frame);
    }

    #[test]
    fn over_budget_rendering_sacrifices_frames_without_stretching_the_timeline() {
        // 25 ms per frame cannot keep 60 fps. The scheduler selects each frame
        // in the slot where the previous render finishes; slots that fall
        // completely behind are skipped and the final frame stays at ~200 ms.
        let events = run(200, |_, _| Duration::from_millis(25));
        let frames = rendered(&events);
        let total_skipped: u32 = frames.iter().map(|f| f.skipped).sum();
        assert!((frames.len() as u32) < frame_count(200) as u32);
        assert!(total_skipped > 0);
        assert_eq!(frames.len() as u32 + total_skipped, frame_count(200) as u32);
        let final_at = frames.last().unwrap().at;
        assert!(
            final_at >= Duration::from_millis(200),
            "final frame must not precede the duration"
        );
        assert!(
            final_at < Duration::from_millis(260),
            "timeline stretched unexpectedly to {final_at:?}"
        );
        assert_eq!(frames.last().unwrap().progress, 1.0);
        assert!(frames.last().unwrap().final_frame);
        // Progress is strictly increasing and never exceeds 1.
        for pair in frames.windows(2) {
            assert!(
                pair[1].progress >= pair[0].progress,
                "progress went backwards"
            );
            assert!(pair[0].progress <= 1.0);
        }
    }

    #[test]
    fn exact_final_frame_is_selected_even_after_a_very_long_stall() {
        let mut scheduler = FrameScheduler::new(200);
        assert!(matches!(
            scheduler.next(Duration::ZERO),
            SchedulerStep::Wait(_)
        ));
        let late = Duration::from_millis(900);
        let frame = match scheduler.next(late) {
            SchedulerStep::Render(frame) => frame,
            other => panic!("expected final render, got {other:?}"),
        };
        assert!(frame.final_frame);
        assert_eq!(frame.progress, 1.0);
        assert_eq!(frame.deadline, Duration::from_millis(200));
        assert_eq!(frame.skipped, 11, "all intermediate slots were skipped");
        assert_eq!(scheduler.next(late), SchedulerStep::Done);
    }

    #[test]
    fn progress_is_monotonic_and_bounded_for_irregular_render_costs() {
        let costs = [
            Duration::from_millis(1),
            Duration::from_millis(25),
            Duration::from_millis(60),
            Duration::from_millis(3),
            Duration::from_millis(40),
        ];
        let events = run(400, |_, index| costs[index % costs.len()]);
        let frames = rendered(&events);
        let mut last = 0.0;
        for frame in &frames {
            assert!(frame.progress >= last, "progress must be monotonic");
            assert!((0.0..=1.0).contains(&frame.progress));
            if frame.final_frame {
                assert_eq!(frame.progress, 1.0);
            } else {
                assert!(frame.progress < 1.0);
            }
            last = frame.progress;
        }
        assert!(frames.last().unwrap().final_frame);
        let total_skipped: u32 = frames.iter().map(|f| f.skipped).sum();
        assert_eq!(frames.len() as u32 + total_skipped, frame_count(400) as u32);
    }

    #[test]
    fn final_frame_is_clamped_to_the_duration_and_never_waits_past_it() {
        // 75 ms is not a multiple of 16.67 ms; the last intermediate slot is
        // 66.67 ms, then the scheduler waits to exactly 75 ms for the final.
        let events = run(75, |_, _| Duration::from_millis(1));
        let frames = rendered(&events);
        assert_eq!(frames.last().unwrap().at, Duration::from_millis(75));
        assert_eq!(frames.last().unwrap().deadline, Duration::from_millis(75));
        assert_eq!(frames.last().unwrap().progress, 1.0);
        assert!(frames.last().unwrap().final_frame);
        assert_eq!(frames.iter().map(|f| f.skipped).sum::<u32>(), 0);
        assert_eq!(frames.len(), 5);
    }

    #[test]
    fn easing_is_applied_to_raw_scheduled_progress() {
        let events = run(200, |_, _| Duration::from_millis(1));
        let raw: Vec<f64> = rendered(&events).into_iter().map(|f| f.progress).collect();
        assert!((raw[0] - 1.0 / 12.0).abs() < 1e-8);
        assert_eq!(*raw.last().unwrap(), 1.0);
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            let eased: Vec<f64> = raw.iter().map(|p| easing.apply(*p)).collect();
            assert_eq!(easing.apply(0.0), 0.0);
            assert_eq!(*eased.last().unwrap(), 1.0);
            for pair in eased.windows(2) {
                assert!(pair[1] >= pair[0], "eased progress must be monotonic");
                assert!((0.0..=1.0).contains(&pair[0]));
            }
            // The curve is applied by the renderer, not pre-baked into the
            // scheduler's progress: a mid-stream sample differs as expected.
            let mid = raw[4];
            assert!((eased[4] - easing.apply(mid)).abs() < 1e-12);
            if easing != Easing::Linear {
                assert!((eased[4] - mid).abs() > 1e-6);
            }
        }
    }
}

use super::*;

use lugwall_core::render::ease;

const ALL: [Effect; 8] = [
    Effect::Slide,
    Effect::Fade,
    Effect::Cut,
    Effect::Zoom,
    Effect::Blur,
    Effect::Wipe,
    Effect::Circle,
    Effect::Split,
];

fn frame(w: u32, h: u32, f: impl Fn(usize) -> u8) -> Vec<u8> {
    (0..(w * h * 4) as usize)
        .map(|i| if i % 4 == 3 { 255 } else { f(i) })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn render(
    effect: Effect,
    old: &[u8],
    new: &[u8],
    w: u32,
    h: u32,
    dir: Direction,
    easing: Easing,
    progress: f64,
) -> Vec<u8> {
    let mut out = vec![0u8; old.len()];
    Transition::new(old, new, w, h, effect, dir, easing).render(&mut out, progress);
    out
}

/// Every effect must render a valid, distinct mid frame at progress 0.5,
/// and the endpoints must be exact.
#[test]
fn every_effect_renders_at_zero_half_and_one() {
    let (w, h) = (7u32, 5u32);
    let old = frame(w, h, |i| (i * 3 % 251) as u8);
    let new = frame(w, h, |i| (255 - i * 5 % 241) as u8);
    for effect in ALL {
        for progress in [0.0, 0.5, 1.0] {
            let out = render(
                effect,
                &old,
                &new,
                w,
                h,
                Direction::Forward,
                Easing::Linear,
                progress,
            );
            assert_eq!(out.len(), old.len(), "{effect:?} at {progress}");
            if progress == 1.0 || effect.is_instant() {
                assert!(out == new, "{effect:?} at {progress} must be new");
            } else if progress == 0.0 {
                assert!(out == old, "{effect:?} at 0 must be old");
            } else {
                assert!(out != old && out != new, "{effect:?} mid frame");
            }
        }
    }
}

/// Every effect must be the old frame at 0 and the exact new frame at 1,
/// including odd dimensions and every direction.
#[test]
fn every_effect_hits_the_exact_endpoints() {
    let (w, h) = (7, 5);
    let old = frame(w, h, |i| (i * 3 % 251) as u8);
    let new = frame(w, h, |i| (255 - i * 5 % 241) as u8);
    for effect in ALL {
        for dir in [Direction::Forward, Direction::Backward, Direction::Flat] {
            let at_zero = render(effect, &old, &new, w, h, dir, Easing::Linear, 0.0);
            if effect.is_instant() {
                assert!(at_zero == new, "{effect:?} {dir:?} cut at 0");
            } else {
                assert!(at_zero == old, "{effect:?} {dir:?} at 0");
            }
            let at_one = render(effect, &old, &new, w, h, dir, Easing::Linear, 1.0);
            assert!(at_one == new, "{effect:?} {dir:?} at 1");
        }
    }
}

/// The integer fade must agree with the linear definition while using the
/// default ease-in-out curve.
#[test]
fn fade_matches_linear_blend() {
    let (w, h) = (8u32, 4u32);
    let old: Vec<u8> = (0..(w * h * 4)).map(|i| (i * 7 % 251) as u8).collect();
    let new: Vec<u8> = (0..(w * h * 4))
        .map(|i| (255 - (i * 3 % 241)) as u8)
        .collect();
    let progress = 0.5;
    let t = ease(progress);
    let out = render(
        Effect::Fade,
        &old,
        &new,
        w,
        h,
        Direction::Flat,
        Easing::default(),
        progress,
    );
    for (i, (a, b)) in old.iter().zip(&new).enumerate() {
        let expected = (*a as f64 + (*b as f64 - *a as f64) * t).round() as i32;
        let got = out[i] as i32;
        assert!(
            (expected - got).abs() <= 1,
            "byte {i}: expected ~{expected}, got {got}"
        );
    }
}

/// Slide is two slice copies per row: old content shifted out, new content
/// shifted in. Verify the exact arrangement for both directions.
#[test]
fn slide_rows_are_two_copies() {
    let (w, h) = (5u32, 2u32);
    let old = frame(w, h, |i| if i % 4 == 0 { 10 } else { 0 });
    let new = frame(w, h, |i| if i % 4 == 0 { 200 } else { 0 });
    let shift = 2usize;
    let mut p = 0.0f64;
    while (ease(p) * w as f64).round() as usize != shift && p < 1.0 {
        p += 0.001;
    }
    let out = render(
        Effect::Slide,
        &old,
        &new,
        w,
        h,
        Direction::Forward,
        Easing::default(),
        p,
    );
    for y in 0..h as usize {
        for x in 0..w as usize {
            let px = (y * w as usize + x) * 4;
            if x < w as usize - shift {
                assert_eq!(out[px], 10, "forward x={x} y={y} should be old");
            } else {
                assert_eq!(out[px], 200, "forward x={x} y={y} should be new");
            }
        }
    }
    let out = render(
        Effect::Slide,
        &old,
        &new,
        w,
        h,
        Direction::Backward,
        Easing::default(),
        p,
    );
    for y in 0..h as usize {
        for x in 0..w as usize {
            let px = (y * w as usize + x) * 4;
            if x < shift {
                assert_eq!(out[px], 200, "backward x={x} y={y} should be new");
            } else {
                assert_eq!(out[px], 10, "backward x={x} y={y} should be old");
            }
        }
    }
}

#[test]
fn wipe_reveals_from_the_direction() {
    let (w, h) = (6u32, 3u32);
    let old = frame(w, h, |_| 10);
    let new = frame(w, h, |_| 200);
    for (dir, from_right) in [(Direction::Forward, true), (Direction::Backward, false)] {
        let out = render(Effect::Wipe, &old, &new, w, h, dir, Easing::Linear, 0.5);
        for y in 0..h as usize {
            for x in 0..w as usize {
                let px = (y * w as usize + x) * 4;
                let expected = if (x >= 3) == from_right { 200 } else { 10 };
                assert_eq!(out[px], expected, "{dir:?} x={x} y={y}");
            }
        }
    }
}

#[test]
fn split_reveals_two_sections() {
    let (w, h) = (6u32, 4u32);
    let old = frame(w, h, |_| 10);
    let new = frame(w, h, |_| 200);
    let out = render(
        Effect::Split,
        &old,
        &new,
        w,
        h,
        Direction::Forward,
        Easing::Linear,
        0.5,
    );
    for y in 0..h as usize {
        for x in 0..w as usize {
            let px = (y * w as usize + x) * 4;
            // Top section opens from the right, bottom from the left.
            let expected = if y < 2 {
                if x >= 3 {
                    200
                } else {
                    10
                }
            } else if x < 3 {
                200
            } else {
                10
            };
            assert_eq!(out[px], expected, "x={x} y={y}");
        }
    }
}

#[test]
fn circle_reveals_from_the_center() {
    let (w, h) = (9u32, 9u32);
    let old = frame(w, h, |_| 10);
    let new = frame(w, h, |_| 200);
    let out = render(
        Effect::Circle,
        &old,
        &new,
        w,
        h,
        Direction::Flat,
        Easing::Linear,
        0.5,
    );
    let center = ((h / 2 * w + w / 2) * 4) as usize;
    assert_eq!(out[center], 200, "center must be revealed");
    assert_eq!(out[0], 10, "corner must still be old");
    let at_one = render(
        Effect::Circle,
        &old,
        &new,
        w,
        h,
        Direction::Flat,
        Easing::Linear,
        1.0,
    );
    assert!(at_one == new);
}

/// The row-sliced circle must match the exact integer mask (the same
/// threshold the GPU shader uses) for every pixel.
#[test]
fn circle_mask_matches_exact_integer_condition() {
    for (w, h) in [(1u32, 1u32), (2, 3), (17, 9), (63, 41), (64, 33)] {
        let old = frame(w, h, |_| 10);
        let new = frame(w, h, |_| 200);
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            for progress in [0.0, 0.13, 0.2718, 0.5, 0.6123, 0.87, 1.0] {
                let out = render(
                    Effect::Circle,
                    &old,
                    &new,
                    w,
                    h,
                    Direction::Flat,
                    easing,
                    progress,
                );
                let t = easing.apply(progress);
                let span = ((w as f64 - 1.0).powi(2) + (h as f64 - 1.0).powi(2)) * t * t;
                let threshold = span.floor().clamp(0.0, u32::MAX as f64) as u64;
                for y in 0..h as i64 {
                    for x in 0..w as i64 {
                        let dx = 2 * x + 1 - w as i64;
                        let dy = 2 * y + 1 - h as i64;
                        let inside = t > 0.0 && ((dx * dx + dy * dy) as u64) <= threshold;
                        let px = ((y as u32 * w + x as u32) * 4) as usize;
                        let expected = if inside { 200 } else { 10 };
                        assert_eq!(
                            out[px], expected,
                            "{w}x{h} {easing:?} p={progress} ({x},{y})"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn blur_softens_the_old_frame() {
    let (w, h) = (7u32, 3u32);
    let old = frame(w, h, |i| {
        if i % 4 == 0 && i / 4 == w as usize + 3 {
            255
        } else {
            0
        }
    });
    let new = frame(w, h, |_| 0);
    let out = render(
        Effect::Blur,
        &old,
        &new,
        w,
        h,
        Direction::Flat,
        Easing::Linear,
        0.25,
    );
    let center = ((h / 2 * w + w / 2) * 4) as usize;
    assert!(out[center] < 255, "the bright pixel must lose contrast");
    assert!(
        out[center + 4] > 0,
        "blur must spread into the neighbouring pixel"
    );
}

#[test]
fn zoom_scales_around_the_center() {
    let (w, h) = (5u32, 1u32);
    let old = frame(w, h, |i| if i % 4 == 0 { (i / 4 * 60) as u8 } else { 0 });
    let new = frame(w, h, |_| 0);
    let out = render(
        Effect::Zoom,
        &old,
        &new,
        w,
        h,
        Direction::Flat,
        Easing::Linear,
        0.5,
    );
    // Scaling brings a brighter pixel from the inside to the left edge; a
    // plain crossfade would leave that edge at zero.
    assert!(out[0] > 0, "left edge was not sampled from inside: {out:?}");
}

#[test]
fn a_blank_previous_frame_is_valid_for_every_effect() {
    let (w, h) = (5u32, 3u32);
    let old = vec![0u8; (w * h * 4) as usize];
    let new = frame(w, h, |_| 220);
    for effect in ALL {
        let out = render(
            effect,
            &old,
            &new,
            w,
            h,
            Direction::Forward,
            Easing::Linear,
            1.0,
        );
        assert!(out == new, "{effect:?} did not finish on the new frame");
        let out = render(
            effect,
            &old,
            &new,
            w,
            h,
            Direction::Forward,
            Easing::Linear,
            0.0,
        );
        if effect == Effect::Cut {
            assert!(out == new);
        } else {
            assert!(out == old, "{effect:?} did not start on the blank frame");
        }
    }
}

/// Explicit preparation is idempotent and produces the same pixels as the
/// lazy path used by direct renderer callers.
#[test]
fn explicit_preparation_matches_lazy_render() {
    let (w, h) = (9u32, 5u32);
    let old = frame(w, h, |i| (i * 7 % 251) as u8);
    let new = frame(w, h, |i| (240 - i * 5 % 220) as u8);
    for effect in [Effect::Blur, Effect::Zoom, Effect::Circle] {
        let mut lazy =
            Transition::new(&old, &new, w, h, effect, Direction::Forward, Easing::Linear);
        let mut lazy_out = vec![0u8; old.len()];
        lazy.render(&mut lazy_out, 0.5);

        let mut prepared =
            Transition::new(&old, &new, w, h, effect, Direction::Forward, Easing::Linear);
        prepared.prepare();
        prepared.prepare();
        let mut prepared_out = vec![0u8; old.len()];
        prepared.render(&mut prepared_out, 0.5);
        assert_eq!(lazy_out, prepared_out, "{effect:?}");
    }
}

/// Every non-instant effect must be visually distinguishable from every other
/// effect at intermediate progress, and must differ from both endpoints.
#[test]
fn every_effect_is_distinct_at_intermediate_progress() {
    let (w, h) = (101u32, 57u32);
    let old = frame(w, h, |i| ((i * 13 + 7) % 251) as u8);
    let new = frame(w, h, |i| ((i * 29 + 211) % 247) as u8);
    let mid = |effect| {
        render(
            effect,
            &old,
            &new,
            w,
            h,
            Direction::Forward,
            Easing::Linear,
            0.5,
        )
    };
    let animated: Vec<Effect> = ALL.into_iter().filter(|e| !e.is_instant()).collect();
    let mut frames: Vec<(Effect, Vec<u8>)> = Vec::new();
    for effect in &animated {
        let output = mid(*effect);
        assert!(output != old, "{effect:?} at 0.5 equals the old frame");
        assert!(output != new, "{effect:?} at 0.5 equals the new frame");
        for (other, other_output) in &frames {
            assert!(
                &output != other_output,
                "{effect:?} and {other:?} produced the same intermediate frame"
            );
        }
        frames.push((*effect, output));
    }
}

/// The selected easing curve must change the rendered pixels for every
/// non-instant effect, not just the fade weight.
#[test]
fn every_easing_changes_every_animated_effect() {
    let (w, h) = (101u32, 57u32);
    let old = frame(w, h, |i| ((i * 13 + 7) % 251) as u8);
    let new = frame(w, h, |i| ((i * 29 + 211) % 247) as u8);
    let easings = [
        Easing::Linear,
        Easing::EaseIn,
        Easing::EaseOut,
        Easing::EaseInOut,
    ];
    for effect in ALL.into_iter().filter(|e| !e.is_instant()) {
        // Linear and ease-in-out meet at 0.5 by symmetry; every pair must
        // still produce different pixels at some sampled point in the curve.
        let per_easing: Vec<(Easing, Vec<Vec<u8>>)> = easings
            .iter()
            .map(|&easing| {
                let outputs = [0.25, 0.5, 0.75]
                    .iter()
                    .map(|&progress| {
                        render(
                            effect,
                            &old,
                            &new,
                            w,
                            h,
                            Direction::Forward,
                            easing,
                            progress,
                        )
                    })
                    .collect();
                (easing, outputs)
            })
            .collect();
        for i in 0..per_easing.len() {
            for j in (i + 1)..per_easing.len() {
                let (a_name, a) = &per_easing[i];
                let (b_name, b) = &per_easing[j];
                assert!(
                    a != b,
                    "{effect:?}: {a_name:?} and {b_name:?} produced identical frames at 0.25/0.5/0.75"
                );
            }
        }
        // Each easing must also be distinct from the linear curve at some
        // intermediate point (this catches a curve ignored by the renderer).
        let linear = &per_easing[0].1;
        for (easing, outputs) in &per_easing[1..] {
            assert!(
                outputs != linear,
                "{effect:?}: easing {easing:?} matches linear at every sampled point"
            );
        }
    }
}

/// All effects render initial, intermediate and terminal frames correctly at
/// the quarter points used for live diagnostics, for every direction.
#[test]
fn every_effect_samples_quarter_points_and_exact_terminal() {
    let (w, h) = (101u32, 57u32);
    let old = frame(w, h, |i| ((i * 13 + 7) % 251) as u8);
    let new = frame(w, h, |i| ((i * 29 + 211) % 247) as u8);
    for effect in ALL {
        for direction in [Direction::Forward, Direction::Backward, Direction::Flat] {
            let at_zero = render(effect, &old, &new, w, h, direction, Easing::Linear, 0.0);
            if effect.is_instant() {
                assert_eq!(at_zero, new, "{effect:?} cut must be instant");
            } else {
                assert_eq!(at_zero, old, "{effect:?} {direction:?} at 0");
            }
            for progress in [0.25, 0.5, 0.75] {
                let out = render(
                    effect,
                    &old,
                    &new,
                    w,
                    h,
                    direction,
                    Easing::Linear,
                    progress,
                );
                if effect.is_instant() {
                    assert_eq!(out, new, "{effect:?} cut at {progress}");
                } else {
                    assert_eq!(out.len(), old.len());
                    assert_ne!(out, old, "{effect:?} {direction:?} at {progress}");
                    assert_ne!(out, new, "{effect:?} {direction:?} at {progress}");
                }
            }
            let at_one = render(effect, &old, &new, w, h, direction, Easing::Linear, 1.0);
            assert_eq!(
                at_one, new,
                "{effect:?} {direction:?} at 1 must equal destination"
            );
        }
    }
}

#[test]
fn effects_handle_one_pixel_and_tiny_frames() {
    for (w, h) in [(1u32, 1u32), (2, 1), (1, 3), (3, 2)] {
        let old = frame(w, h, |i| (i * 17 % 200) as u8);
        let new = frame(w, h, |i| (220 - i * 11 % 190) as u8);
        for effect in ALL {
            let mid = render(
                effect,
                &old,
                &new,
                w,
                h,
                Direction::Forward,
                Easing::Linear,
                0.5,
            );
            assert_eq!(mid.len(), old.len());
            let done = render(
                effect,
                &old,
                &new,
                w,
                h,
                Direction::Backward,
                Easing::Linear,
                1.0,
            );
            assert!(done == new, "{effect:?} {w}x{h}");
        }
    }
}

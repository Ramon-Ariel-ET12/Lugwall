//! Shared rendering contract types used by every rendering backend.
//!
//! Effect identity, progress curves, direction and the transition parameter
//! record live here so `lugwall-cpu`, `lugwall-gpu` and the wallpaper engine
//! speak one vocabulary. Backends implement the pixel execution; they never
//! redefine these semantics.

use serde::{Deserialize, Serialize};

/// Available transition effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    #[default]
    Slide,
    Fade,
    #[serde(rename = "none", alias = "cut")]
    Cut,
    Zoom,
    Blur,
    Wipe,
    #[serde(alias = "circular")]
    Circle,
    Split,
}

impl Effect {
    pub const NAMES: &'static str = "slide|fade|zoom|blur|wipe|circle|split|none";

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "slide" => Some(Self::Slide),
            "fade" => Some(Self::Fade),
            "none" | "cut" => Some(Self::Cut),
            "zoom" => Some(Self::Zoom),
            "blur" => Some(Self::Blur),
            "wipe" => Some(Self::Wipe),
            "circle" | "circular" => Some(Self::Circle),
            "split" => Some(Self::Split),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Slide => "slide",
            Self::Fade => "fade",
            Self::Cut => "none",
            Self::Zoom => "zoom",
            Self::Blur => "blur",
            Self::Wipe => "wipe",
            Self::Circle => "circle",
            Self::Split => "split",
        }
    }

    /// A cut is a single frame; the engine must not start an animation.
    pub fn is_instant(&self) -> bool {
        matches!(self, Self::Cut)
    }
}

/// Progress curve applied before an effect renders a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Easing {
    Linear,
    EaseIn,
    EaseOut,
    #[default]
    EaseInOut,
}

impl Easing {
    pub const NAMES: &'static str = "linear|ease-in|ease-out|ease-in-out";

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "linear" => Some(Self::Linear),
            "ease-in" | "ease_in" | "easein" => Some(Self::EaseIn),
            "ease-out" | "ease_out" | "easeout" => Some(Self::EaseOut),
            "ease-in-out" | "ease_in_out" | "easeinout" => Some(Self::EaseInOut),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::EaseIn => "ease-in",
            Self::EaseOut => "ease-out",
            Self::EaseInOut => "ease-in-out",
        }
    }

    pub fn apply(&self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Self::Linear => t,
            Self::EaseIn => t * t * t,
            Self::EaseOut => 1.0 - (1.0 - t).powi(3),
            Self::EaseInOut if t < 0.5 => 4.0 * t * t * t,
            Self::EaseInOut => 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0,
        }
    }
}

/// The default ease-in-out cubic curve, kept for callers that only need a curve.
pub fn ease(t: f64) -> f64 {
    Easing::default().apply(t)
}

/// Slide/wipe direction derived from workspace order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Forward,
    Backward,
    Flat,
}

pub fn direction_for(from: Option<i32>, to: i32) -> Direction {
    match from {
        None => Direction::Flat,
        Some(f) if f < to => Direction::Forward,
        Some(f) if f > to => Direction::Backward,
        _ => Direction::Flat,
    }
}

/// Parameters shared by CPU and GPU transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransitionSpec {
    pub effect: Effect,
    pub direction: Direction,
    pub easing: Easing,
}

/// Maximum decoded frame pixels (also the pixel limit for timers/transitions).
pub const MAX_FRAME_PIXELS: u64 = 64_000_000;

/// Checked byte count for a packed 4-byte pixel frame.
pub fn checked_frame_bytes(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 {
        return Err(format!("invalid frame size {width}x{height}"));
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "frame dimensions overflow".to_string())?;
    if pixels > MAX_FRAME_PIXELS {
        return Err(format!(
            "frame {width}x{height} exceeds the {MAX_FRAME_PIXELS}-pixel limit"
        ));
    }
    usize::try_from(
        pixels
            .checked_mul(4)
            .ok_or_else(|| "frame bytes overflow".to_string())?,
    )
    .map_err(|_| "frame bytes do not fit in memory".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_and_easing_names_round_trip() {
        for effect in [
            Effect::Slide,
            Effect::Fade,
            Effect::Cut,
            Effect::Zoom,
            Effect::Blur,
            Effect::Wipe,
            Effect::Circle,
            Effect::Split,
        ] {
            assert_eq!(Effect::from_name(effect.name()), Some(effect));
            let json = serde_json::to_string(&effect).unwrap();
            assert_eq!(json.trim_matches('"'), effect.name());
            assert_eq!(serde_json::from_str::<Effect>(&json).unwrap(), effect);
        }
        assert_eq!(Effect::from_name("FADE"), Some(Effect::Fade));
        assert_eq!(Effect::from_name("cut"), Some(Effect::Cut));
        assert_eq!(Effect::from_name("circular"), Some(Effect::Circle));
        assert_eq!(Effect::from_name("unknown"), None);
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            assert_eq!(Easing::from_name(easing.name()), Some(easing));
            assert!((easing.apply(0.0) - 0.0).abs() < 1e-9);
            assert!((easing.apply(1.0) - 1.0).abs() < 1e-9);
            let json = serde_json::to_string(&easing).unwrap();
            assert_eq!(serde_json::from_str::<Easing>(&json).unwrap(), easing);
        }
        assert!((Easing::EaseIn.apply(0.5) - 0.125).abs() < 1e-9);
        assert!((Easing::EaseOut.apply(0.5) - 0.875).abs() < 1e-9);
        assert!((Easing::EaseInOut.apply(0.25) - 0.0625).abs() < 1e-9);
        assert!((Easing::EaseInOut.apply(0.5) - 0.5).abs() < 1e-9);
        assert!((Easing::EaseInOut.apply(0.75) - 0.9375).abs() < 1e-9);
        assert!((ease(0.5) - 0.5).abs() < 1e-9);
        assert_eq!(Easing::default(), Easing::EaseInOut);
    }

    #[test]
    fn every_easing_curve_is_exact_monotonic_and_distinct() {
        let curves = [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ];
        let samples = [0.0, 0.25, 0.5, 0.75, 1.0];
        let expected = [
            [0.0, 0.25, 0.5, 0.75, 1.0],
            [0.0, 0.015625, 0.125, 0.421875, 1.0],
            [0.0, 0.578125, 0.875, 0.984375, 1.0],
            [0.0, 0.0625, 0.5, 0.9375, 1.0],
        ];
        for (curve, want) in curves.iter().zip(expected) {
            for (t, want) in samples.iter().copied().zip(want) {
                let got = curve.apply(t);
                assert!(
                    (got - want).abs() < 1e-12,
                    "{curve:?} at {t}: {got} != {want}"
                );
                assert!((0.0..=1.0).contains(&got), "{curve:?} out of range at {t}");
            }
            let mut prev = -1.0;
            for step in 0..=100 {
                let t = step as f64 / 100.0;
                let got = curve.apply(t);
                assert!(
                    got >= prev || (got - prev).abs() < 1e-15,
                    "{curve:?} decreased at {t}"
                );
                prev = got;
            }
            // Out-of-range progress is clamped to the exact endpoints.
            assert_eq!(curve.apply(-1.0), 0.0);
            assert_eq!(curve.apply(2.0), 1.0);
        }
        for i in 0..curves.len() {
            for j in (i + 1)..curves.len() {
                let differs = samples
                    .iter()
                    .any(|&t| (curves[i].apply(t) - curves[j].apply(t)).abs() > 1e-6);
                assert!(
                    differs,
                    "{:?} and {:?} are indistinguishable",
                    curves[i], curves[j]
                );
            }
        }
        // Curve shapes: ease-in starts slow and ends fast, ease-out the reverse;
        // ease-in-out accelerates then decelerates around the midpoint.
        assert!(Easing::EaseIn.apply(0.25) < Easing::Linear.apply(0.25));
        assert!(Easing::EaseIn.apply(0.75) < Easing::Linear.apply(0.75));
        assert!(Easing::EaseOut.apply(0.25) > Easing::Linear.apply(0.25));
        assert!(Easing::EaseOut.apply(0.75) > Easing::Linear.apply(0.75));
        assert!(Easing::EaseInOut.apply(0.25) < 0.25);
        assert!(Easing::EaseInOut.apply(0.75) > 0.75);
        let near_start = Easing::EaseInOut.apply(0.30) - Easing::EaseInOut.apply(0.25);
        let near_middle = Easing::EaseInOut.apply(0.55) - Easing::EaseInOut.apply(0.50);
        let near_end = Easing::EaseInOut.apply(0.75) - Easing::EaseInOut.apply(0.70);
        assert!(near_start < near_middle && near_end < near_middle);
    }

    #[test]
    fn direction_and_frame_limits() {
        assert_eq!(direction_for(None, 2), Direction::Flat);
        assert_eq!(direction_for(Some(1), 2), Direction::Forward);
        assert_eq!(direction_for(Some(3), 2), Direction::Backward);
        assert_eq!(direction_for(Some(2), 2), Direction::Flat);
        assert_eq!(checked_frame_bytes(16, 16).unwrap(), 16 * 16 * 4);
        assert!(checked_frame_bytes(0, 1).is_err());
    }
}

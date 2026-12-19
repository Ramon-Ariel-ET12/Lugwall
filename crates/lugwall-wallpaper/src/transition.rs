//! Transition effects and their rendering.
//!
//! This module owns effect identification, easing and per-frame pixel work.
//! [`crate::Engine`] owns the animation loop: timing, frame pacing, cancellation,
//! previous-frame selection and presentation. A [`Transition`] is created once
//! per animation and reused for every frame. Expensive effect setup runs in
//! [`Transition::prepare`], which the engine calls before starting its clock;
//! effects that need extra buffers (blur, zoom, circle) keep them for every
//! frame instead of allocating or computing them during rendering.
//!
//! Effects are a closed set with a `match` in [`Transition::render`], not a
//! plugin system: adding one means adding a variant, a name, a render arm and
//! tests.

use std::ops::Deref;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Available effects.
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
///
/// `EaseOut` is the default and keeps the existing cubic ease-out behaviour, so
/// configurations written before easing existed animate exactly as they did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Easing {
    Linear,
    EaseIn,
    #[default]
    EaseOut,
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

/// The default cubic ease-out, kept for callers that only need a curve.
pub fn ease(t: f64) -> f64 {
    Easing::default().apply(t)
}

/// Slide/wipe direction derived from workspace order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Default switch animation length. Short on purpose: a wallpaper switch
/// should feel immediate, and the compositor already animates workspace
/// changes. Override with `[wallpaper] duration_ms`.
pub const DEFAULT_DURATION_MS: u64 = 200;
/// Nominal sampling cadence. The scheduler schedules samples at `k / FPS`
/// deadlines and derives progress from elapsed time; if rendering takes
/// longer, overdue samples are skipped rather than stretching the timeline.
/// The live backend can still wait up to 3 ms for a free SHM slot, which
/// delays that backend call without changing the animation deadline.
pub const FPS: u64 = 60;
/// How much the outgoing image grows during `zoom` at full progress.
const ZOOM_AMOUNT: f64 = 0.12;
/// Downscale factor for the one-time blur preparation. The blur is computed on
/// this smaller buffer and upsampled once, then every frame only blends three
/// full frames; blurring 1080p from scratch on every frame would not fit the
/// frame budget.
const BLUR_DOWNSCALE: usize = 4;
const BLUR_RADIUS: usize = 2;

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

/// One axis sample for bilinear scaling: source pixels `i0`/`i1` and an 8-bit
/// weight between them.
#[derive(Debug, Clone, Copy, Default)]
struct Axis {
    i0: usize,
    i1: usize,
    frac: u16,
}

/// Pixel storage for one transition input: borrowed slices for the
/// benchmark/standalone API, shared `Arc<Vec<u8>>` for engine frame caches.
enum Pixels<'a> {
    Borrowed(&'a [u8]),
    Shared(Arc<Vec<u8>>),
}

impl Deref for Pixels<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Shared(bytes) => bytes,
        }
    }
}

/// A transition prepared for one animation.
///
/// Construct it once with the old and new frames, call [`Self::prepare`] before
/// starting the animation clock, then call [`Self::render`] for each frame.
/// [`Self::render`] still prepares on demand for callers that render directly,
/// but the engine prepares explicitly so the first frame is not delayed by
/// effect setup.
pub struct Transition<'a> {
    old: Pixels<'a>,
    new: Pixels<'a>,
    width: usize,
    height: usize,
    effect: Effect,
    direction: Direction,
    easing: Easing,
    prepared: bool,
    blurred_old: Option<Vec<u8>>,
    blur_x: Vec<Axis>,
    blur_y: Vec<Axis>,
    zoom_x: Vec<Axis>,
    zoom_y: Vec<Axis>,
    circle_dx2: Vec<f64>,
    /// One vertically resampled row, reused by zoom and blur upsampling.
    row_scratch: Vec<u32>,
}

impl<'a> Transition<'a> {
    pub fn new(
        old: &'a [u8],
        new: &'a [u8],
        width: u32,
        height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Self {
        Self {
            old: Pixels::Borrowed(old),
            new: Pixels::Borrowed(new),
            width: width as usize,
            height: height as usize,
            effect,
            direction,
            easing,
            prepared: false,
            blurred_old: None,
            blur_x: Vec::new(),
            blur_y: Vec::new(),
            zoom_x: Vec::new(),
            zoom_y: Vec::new(),
            circle_dx2: Vec::new(),
            row_scratch: Vec::new(),
        }
    }

    /// Like [`Self::new`], but the inputs are shared engine frame buffers.
    /// Keeps the zero-copy path for the CPU renderer without extending any
    /// borrow lifetime.
    pub fn new_shared(
        old: Arc<Vec<u8>>,
        new: Arc<Vec<u8>>,
        width: u32,
        height: u32,
        effect: Effect,
        direction: Direction,
        easing: Easing,
    ) -> Transition<'static> {
        Transition {
            old: Pixels::Shared(old),
            new: Pixels::Shared(new),
            width: width as usize,
            height: height as usize,
            effect,
            direction,
            easing,
            prepared: false,
            blurred_old: None,
            blur_x: Vec::new(),
            blur_y: Vec::new(),
            zoom_x: Vec::new(),
            zoom_y: Vec::new(),
            circle_dx2: Vec::new(),
            row_scratch: Vec::new(),
        }
    }

    /// Build effect-specific buffers and lookup data before the animation clock
    /// starts. Idempotent; [`Self::render`] calls it on demand as a fallback.
    ///
    /// The old frame is immutable, so for `blur` this downsamples and box-blurs
    /// it once and upsamples the result into a full-size buffer. `zoom` can only
    /// preallocate its per-axis tables because the scaling factor changes with
    /// progress each frame; filling those small tables is cheap compared with
    /// rendering. `circle` precomputes its horizontal distance table.
    pub fn prepare(&mut self) {
        if self.prepared {
            return;
        }
        let (w, h) = (self.width, self.height);
        match self.effect {
            Effect::Blur => {
                let (small, bw, bh) = blur_small(&self.old, w, h);
                fill_axis(&mut self.blur_x, w, bw, |x| {
                    (x as f64 + 0.5) * bw as f64 / w as f64 - 0.5
                });
                fill_axis(&mut self.blur_y, h, bh, |y| {
                    (y as f64 + 0.5) * bh as f64 / h as f64 - 0.5
                });
                let mut blurred = vec![0u8; w * h * 4];
                let small_pixels = small.as_chunks::<4>().0;
                let blurred_pixels = blurred.as_chunks_mut::<4>().0;
                if self.row_scratch.len() != w {
                    self.row_scratch.resize(w, 0);
                }
                let row_scratch = &mut self.row_scratch[..bw];
                for (y, ay) in self.blur_y.iter().copied().enumerate() {
                    let row = y * w;
                    vertical_row(small_pixels, bw, ay, row_scratch);
                    let row_out = &mut blurred_pixels[row..row + w];
                    for (dst, ax) in row_out.iter_mut().zip(self.blur_x.iter().copied()) {
                        *dst = mix_px(row_scratch[ax.i0], row_scratch[ax.i1], ax.frac as u32)
                            .to_le_bytes();
                    }
                }
                self.blurred_old = Some(blurred);
            }
            Effect::Zoom => {
                self.zoom_x.reserve(w);
                self.zoom_y.reserve(h);
                if self.row_scratch.len() != w {
                    self.row_scratch.resize(w, 0);
                }
            }
            Effect::Circle => {
                let cx = w as f64 / 2.0;
                self.circle_dx2.clear();
                self.circle_dx2.reserve(w);
                for x in 0..w {
                    let dx = x as f64 + 0.5 - cx;
                    self.circle_dx2.push(dx * dx);
                }
            }
            _ => {}
        }
        self.prepared = true;
    }

    /// Render one frame at `progress` (0.0 = old, 1.0 = new).
    pub fn render(&mut self, out: &mut [u8], progress: f64) {
        let pixels = self.width * self.height * 4;
        debug_assert_eq!(self.old.len(), pixels);
        debug_assert_eq!(self.new.len(), pixels);
        debug_assert_eq!(out.len(), pixels);
        let t = self.easing.apply(progress);
        if self.effect.is_instant() || t >= 1.0 {
            out.copy_from_slice(&self.new);
            return;
        }
        if t <= 0.0 {
            out.copy_from_slice(&self.old);
            return;
        }
        self.prepare();
        match self.effect {
            Effect::Slide => self.render_slide(out, t),
            Effect::Fade => blend_into(out, &self.old, &self.new, weight(t)),
            Effect::Zoom => self.render_zoom(out, t),
            Effect::Blur => self.render_blur(out, t),
            Effect::Wipe => self.render_wipe(out, t),
            Effect::Circle => self.render_circle(out, t),
            Effect::Split => self.render_split(out, t),
            // Handled above.
            Effect::Cut => out.copy_from_slice(&self.new),
        }
    }

    fn render_slide(&self, out: &mut [u8], t: f64) {
        let (w, h) = (self.width, self.height);
        let shift = ((t * w as f64).round() as usize).min(w);
        if shift == 0 {
            out.copy_from_slice(&self.old);
            return;
        }
        if shift >= w {
            out.copy_from_slice(&self.new);
            return;
        }
        let row_bytes = w * 4;
        for y in 0..h {
            let row = y * row_bytes;
            let o = &mut out[row..row + row_bytes];
            let old = &self.old[row..row + row_bytes];
            let new = &self.new[row..row + row_bytes];
            match self.direction {
                Direction::Backward => {
                    let (head, tail) = o.split_at_mut(shift * 4);
                    head.copy_from_slice(&new[(w - shift) * 4..]);
                    tail.copy_from_slice(&old[..(w - shift) * 4]);
                }
                _ => {
                    let (head, tail) = o.split_at_mut((w - shift) * 4);
                    head.copy_from_slice(&old[shift * 4..]);
                    tail.copy_from_slice(&new[..shift * 4]);
                }
            }
        }
    }

    fn render_wipe(&self, out: &mut [u8], t: f64) {
        let boundary = boundary(self.width, t);
        for y in 0..self.height {
            let row = y * self.width * 4;
            copy_reveal_row(
                &mut out[row..row + self.width * 4],
                &self.old[row..row + self.width * 4],
                &self.new[row..row + self.width * 4],
                boundary,
                !matches!(self.direction, Direction::Backward),
            );
        }
    }

    fn render_split(&self, out: &mut [u8], t: f64) {
        let boundary = boundary(self.width, t);
        let top_rows = self.height / 2;
        let forward = !matches!(self.direction, Direction::Backward);
        for y in 0..self.height {
            let row = y * self.width * 4;
            let from_right = if y < top_rows { forward } else { !forward };
            copy_reveal_row(
                &mut out[row..row + self.width * 4],
                &self.old[row..row + self.width * 4],
                &self.new[row..row + self.width * 4],
                boundary,
                from_right,
            );
        }
    }

    fn render_circle(&mut self, out: &mut [u8], t: f64) {
        let (w, h) = (self.width, self.height);
        debug_assert_eq!(self.circle_dx2.len(), w);
        let cx = w as f64 / 2.0;
        let cy = h as f64 / 2.0;
        let max_dx = (0.5 - cx).abs().max((w as f64 - 0.5 - cx).abs());
        let max_dy = (0.5 - cy).abs().max((h as f64 - 0.5 - cy).abs());
        let radius = (max_dx * max_dx + max_dy * max_dy).sqrt() * t;
        let radius2 = radius * radius;
        for y in 0..h {
            let dy = y as f64 + 0.5 - cy;
            let dy2 = dy * dy;
            let row = y * w * 4;
            for x in 0..w {
                let px = row + x * 4;
                if self.circle_dx2[x] + dy2 <= radius2 {
                    out[px..px + 4].copy_from_slice(&self.new[px..px + 4]);
                } else {
                    out[px..px + 4].copy_from_slice(&self.old[px..px + 4]);
                }
            }
        }
    }

    fn render_zoom(&mut self, out: &mut [u8], t: f64) {
        let (w, h) = (self.width, self.height);
        let scale = 1.0 + ZOOM_AMOUNT * t;
        let (zoom_x, zoom_y) = (&mut self.zoom_x, &mut self.zoom_y);
        fill_axis(zoom_x, w, w, |x| {
            let cx = w as f64 / 2.0;
            (x as f64 + 0.5 - cx) / scale + cx - 0.5
        });
        fill_axis(zoom_y, h, h, |y| {
            let cy = h as f64 / 2.0;
            (y as f64 + 0.5 - cy) / scale + cy - 0.5
        });
        let weight = weight(t);
        let old_pixels = self.old.as_chunks::<4>().0;
        let new_pixels = self.new.as_chunks::<4>().0;
        let out_pixels = out.as_chunks_mut::<4>().0;
        if self.row_scratch.len() != w {
            self.row_scratch.resize(w, 0);
        }
        for (y, ay) in self.zoom_y.iter().copied().enumerate() {
            let row = y * w;
            vertical_row(old_pixels, w, ay, &mut self.row_scratch[..w]);
            for (x, ax) in self.zoom_x.iter().copied().enumerate() {
                let old = mix_px(
                    self.row_scratch[ax.i0],
                    self.row_scratch[ax.i1],
                    ax.frac as u32,
                );
                let new = u32::from_le_bytes(new_pixels[row + x]);
                out_pixels[row + x] = mix_px(old, new, weight).to_le_bytes();
            }
        }
    }

    fn render_blur(&mut self, out: &mut [u8], t: f64) {
        // Blur the outgoing frame, then fade it into the incoming one on the
        // same progress curve so both effects stay visible together.
        let blend = weight(t);
        blend_into(
            out,
            &self.old,
            self.blurred_old.as_deref().expect("prepared before render"),
            blend,
        );
        blend_in_place(out, &self.new, blend);
    }
}

/// New-image width in pixels for a moving boundary.
fn boundary(width: usize, t: f64) -> usize {
    ((t * width as f64).round() as usize).min(width)
}

/// Put `new` on one side of `boundary` and `old` on the other.
/// `from_right` means the new image grows in from the right edge.
fn copy_reveal_row(out: &mut [u8], old: &[u8], new: &[u8], boundary: usize, from_right: bool) {
    let split = boundary * 4;
    if split == 0 {
        out.copy_from_slice(old);
        return;
    }
    if split >= out.len() {
        out.copy_from_slice(new);
        return;
    }
    if from_right {
        let (head, tail) = out.split_at_mut(out.len() - split);
        head.copy_from_slice(&old[..old.len() - split]);
        tail.copy_from_slice(&new[new.len() - split..]);
    } else {
        let (head, tail) = out.split_at_mut(split);
        head.copy_from_slice(&new[..split]);
        tail.copy_from_slice(&old[split..]);
    }
}

/// 8-bit blend weight for `t` in 0.0..=1.0.
fn weight(t: f64) -> u32 {
    (t.clamp(0.0, 1.0) * 256.0).round() as u32
}

/// Blend `a` into `b` by `weight` (0 = all `a`, 256 = all `b`).
fn blend_into(out: &mut [u8], a: &[u8], b: &[u8], weight: u32) {
    let inv = 256 - weight;
    let (pairs_out, rest_out) = out.as_chunks_mut::<8>();
    let (pairs_a, rest_a) = a.as_chunks::<8>();
    let (pairs_b, rest_b) = b.as_chunks::<8>();
    for ((o, a), b) in pairs_out.iter_mut().zip(pairs_a).zip(pairs_b) {
        *o = blend_pair(*a, *b, inv, weight);
    }
    for ((o, a), b) in rest_out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(rest_a.as_chunks::<4>().0)
        .zip(rest_b.as_chunks::<4>().0)
    {
        for c in 0..4 {
            o[c] = ((a[c] as u32 * inv + b[c] as u32 * weight) >> 8) as u8;
        }
    }
}

/// Blend `b` into `out` by `weight` (0 = unchanged, 256 = all `b`).
fn blend_in_place(out: &mut [u8], b: &[u8], weight: u32) {
    let inv = 256 - weight;
    let (pairs_out, rest_out) = out.as_chunks_mut::<8>();
    let (pairs_b, rest_b) = b.as_chunks::<8>();
    for (o, b) in pairs_out.iter_mut().zip(pairs_b) {
        *o = blend_pair(*o, *b, inv, weight);
    }
    for (o, b) in rest_out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(rest_b.as_chunks::<4>().0)
    {
        for c in 0..4 {
            o[c] = ((o[c] as u32 * inv + b[c] as u32 * weight) >> 8) as u8;
        }
    }
}

/// Blend two 8-byte chunks (two RGBA pixels) of `old` towards `new`.
/// Bytes are blended independently: each weighted sum is at most
/// `255 * 256`, which fits in 16 bits, so no carry crosses a byte boundary.
fn blend_pair(old: [u8; 8], new: [u8; 8], inv: u32, weight: u32) -> [u8; 8] {
    const LO: u32 = 0x00ff_00ff; // bytes 0 and 2 of each pixel
    let mix = |a: u32, b: u32| -> u32 {
        let lo = (((a & LO) * inv + (b & LO) * weight) >> 8) & LO;
        let hi = ((((a >> 8) & LO) * inv + ((b >> 8) & LO) * weight) >> 8) & LO;
        lo | (hi << 8)
    };
    let a = u32::from_le_bytes([old[0], old[1], old[2], old[3]]);
    let b = u32::from_le_bytes([new[0], new[1], new[2], new[3]]);
    let first = mix(a, b).to_le_bytes();
    let a = u32::from_le_bytes([old[4], old[5], old[6], old[7]]);
    let b = u32::from_le_bytes([new[4], new[5], new[6], new[7]]);
    let second = mix(a, b).to_le_bytes();
    [
        first[0], first[1], first[2], first[3], second[0], second[1], second[2], second[3],
    ]
}

/// Downsample, blur and return the small image plus its dimensions.
fn blur_small(src: &[u8], w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let bw = (w / BLUR_DOWNSCALE).max(1);
    let bh = (h / BLUR_DOWNSCALE).max(1);
    let mut small = vec![0u8; bw * bh * 4];
    for by in 0..bh {
        let y0 = by * h / bh;
        let y1 = (((by + 1) * h / bh).max(y0 + 1)).min(h);
        for bx in 0..bw {
            let x0 = bx * w / bw;
            let x1 = (((bx + 1) * w / bw).max(x0 + 1)).min(w);
            let mut sum = [0u32; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let px = (y * w + x) * 4;
                    for c in 0..4 {
                        sum[c] += src[px + c] as u32;
                    }
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            let px = (by * bw + bx) * 4;
            for c in 0..4 {
                small[px + c] = (sum[c] / count) as u8;
            }
        }
    }
    let mut tmp = vec![0u8; small.len()];
    box_pass(&small, &mut tmp, bw, bh, true);
    box_pass(&tmp, &mut small, bw, bh, false);
    (small, bw, bh)
}

/// One separable box-blur pass with edge clamping.
fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, horizontal: bool) {
    let radius = BLUR_RADIUS as isize;
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0u32; 4];
            for d in -radius..=radius {
                let (sx, sy) = if horizontal {
                    ((x as isize + d).clamp(0, w as isize - 1) as usize, y)
                } else {
                    (x, (y as isize + d).clamp(0, h as isize - 1) as usize)
                };
                let px = (sy * w + sx) * 4;
                for c in 0..4 {
                    sum[c] += src[px + c] as u32;
                }
            }
            let taps = (radius * 2 + 1) as u32;
            let px = (y * w + x) * 4;
            for c in 0..4 {
                dst[px + c] = (sum[c] / taps) as u8;
            }
        }
    }
}

/// Rebuild a lookup table in place (no allocation after the first call).
fn fill_axis(axes: &mut Vec<Axis>, len_dst: usize, len_src: usize, coord: impl Fn(usize) -> f64) {
    axes.clear();
    axes.reserve(len_dst);
    let max = len_src.saturating_sub(1) as f64;
    for i in 0..len_dst {
        let s = coord(i).clamp(0.0, max);
        let i0 = s.floor() as usize;
        let i1 = (i0 + 1).min(len_src.saturating_sub(1));
        let frac = ((s - i0 as f64) * 256.0).round() as u16;
        axes.push(Axis { i0, i1, frac });
    }
}

/// Mix two packed 4-byte pixels by `weight` (0 = all `a`, 256 = all `b`).
/// Each byte is independent: `255 * 256` fits in 16 bits, so no carry crosses
/// a pixel-channel boundary. Packed processing cuts the zoom/blur inner loops
/// from four byte samples to one word sample per corner.
#[inline(always)]
fn mix_px(a: u32, b: u32, weight: u32) -> u32 {
    const LO: u32 = 0x00ff_00ff;
    let inv = 256 - weight;
    let lo = (((a & LO) * inv + (b & LO) * weight) >> 8) & LO;
    let hi = ((((a >> 8) & LO) * inv + ((b >> 8) & LO) * weight) >> 8) & LO;
    lo | (hi << 8)
}

/// Interpolate two source rows into `row` once, so a bilinear pass only does
/// the horizontal mix per output pixel.
#[inline]
fn vertical_row(src: &[[u8; 4]], stride: usize, y: Axis, row: &mut [u32]) {
    let fy = y.frac as u32;
    let base0 = y.i0 * stride;
    let base1 = y.i1 * stride;
    for (x, slot) in row.iter_mut().enumerate().take(stride) {
        *slot = mix_px(
            u32::from_le_bytes(src[base0 + x]),
            u32::from_le_bytes(src[base1 + x]),
            fy,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn effect_names() {
        for effect in ALL {
            assert_eq!(Effect::from_name(effect.name()), Some(effect));
            let json = serde_json::to_string(&effect).unwrap();
            assert_eq!(json.trim_matches('"'), effect.name());
            let parsed: Effect = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, effect);
        }
        assert_eq!(Effect::from_name("FADE"), Some(Effect::Fade));
        assert_eq!(Effect::from_name("cut"), Some(Effect::Cut));
        assert_eq!(Effect::from_name("circular"), Some(Effect::Circle));
        assert_eq!(Effect::from_name("wipe"), Some(Effect::Wipe));
        assert_eq!(Effect::from_name("unknown"), None);
    }

    #[test]
    fn easing_names_and_curves() {
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            assert_eq!(Easing::from_name(easing.name()), Some(easing));
            assert!((easing.apply(0.0) - 0.0).abs() < 1e-9);
            assert!((easing.apply(1.0) - 1.0).abs() < 1e-9);
            assert!(easing.apply(0.25) < easing.apply(0.75));
        }
        assert!((Easing::Linear.apply(0.5) - 0.5).abs() < 1e-9);
        assert!((Easing::EaseIn.apply(0.5) - 0.125).abs() < 1e-9);
        assert!((Easing::EaseOut.apply(0.5) - 0.875).abs() < 1e-9);
        assert!((Easing::EaseInOut.apply(0.5) - 0.5).abs() < 1e-9);
        assert!((ease(0.5) - 0.875).abs() < 1e-9, "existing default curve");
        for easing in [
            Easing::Linear,
            Easing::EaseIn,
            Easing::EaseOut,
            Easing::EaseInOut,
        ] {
            let json = serde_json::to_string(&easing).unwrap();
            assert_eq!(json.trim_matches('"'), easing.name());
            let parsed: Easing = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, easing);
        }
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

    #[test]
    fn directions() {
        assert_eq!(direction_for(None, 2), Direction::Flat);
        assert_eq!(direction_for(Some(1), 2), Direction::Forward);
        assert_eq!(direction_for(Some(3), 2), Direction::Backward);
        assert_eq!(direction_for(Some(2), 2), Direction::Flat);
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
    /// existing ease-out default.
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
}

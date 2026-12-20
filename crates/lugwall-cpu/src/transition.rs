//! CPU transition pixel execution.
//!
//! Effect identity, easing and direction come from `lugwall-core`; this module
//! executes the per-frame pixel work for the CPU backend. A [`Transition`] is
//! created once per animation and reused for every frame. Expensive effect
//! setup runs in [`Transition::prepare`], which the engine adapter calls before
//! starting its clock; effects that need extra buffers keep them instead of
//! allocating every frame.

use std::ops::Deref;
use std::sync::Arc;

use lugwall_core::render::{Direction, Easing, Effect};

/// How much the outgoing image grows during `zoom` at full progress.
const ZOOM_AMOUNT: f64 = 0.12;
/// Downscale factor for the one-time blur preparation. The blur is computed on
/// this smaller buffer and upsampled once, then every frame only blends three
/// full frames; blurring 1080p from scratch on every frame would not fit the
/// frame budget.
const BLUR_DOWNSCALE: usize = 4;
const BLUR_RADIUS: usize = 2;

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
            row_scratch: Vec::new(),
        }
    }

    /// Replace the source/destination frames for animated media. Rebuilds
    /// effect preparation only when the immutable old frame actually changed.
    pub fn update_shared(&mut self, old: Arc<Vec<u8>>, new: Arc<Vec<u8>>) {
        let old_changed = match &self.old {
            Pixels::Shared(current) => !Arc::ptr_eq(current, &old),
            Pixels::Borrowed(_) => true,
        };
        let new_changed = match &self.new {
            Pixels::Shared(current) => !Arc::ptr_eq(current, &new),
            Pixels::Borrowed(_) => true,
        };
        if !old_changed && !new_changed {
            return;
        }
        self.old = Pixels::Shared(old);
        self.new = Pixels::Shared(new);
        if old_changed {
            self.prepared = false;
            self.blurred_old = None;
        }
    }

    /// Build effect-specific buffers and lookup data before the animation clock
    /// starts. Idempotent; [`Self::render`] calls it on demand as a fallback.
    ///
    /// The old frame is immutable, so for `blur` this downsamples and box-blurs
    /// it once and upsamples the result into a full-size buffer. `zoom` can only
    /// preallocate its per-axis tables because the scaling factor changes with
    /// progress each frame; filling those small tables is cheap compared with
    /// rendering. `circle` needs no extra buffer: each row is a contiguous
    /// revealed interval.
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
        // Use the same integer threshold as the GPU shader:
        //   (2x + 1 - w)^2 + (2y + 1 - h)^2
        //       <= floor(((w - 1)^2 + (h - 1)^2) * t^2)
        // Every row's revealed interval is contiguous, so each row is three
        // slice copies instead of a per-pixel branch and f64 comparison.
        let (w, h) = (self.width, self.height);
        let span = ((w as f64 - 1.0).powi(2) + (h as f64 - 1.0).powi(2)) * t * t;
        let threshold = span.floor().clamp(0.0, u32::MAX as f64) as u64;
        let w_i = w as i64;
        let h_i = h as i64;
        let row_bytes = w * 4;
        for y in 0..h {
            let row = y * row_bytes;
            let out_row = &mut out[row..row + row_bytes];
            let old_row = &self.old[row..row + row_bytes];
            let new_row = &self.new[row..row + row_bytes];
            let dy = (2 * y as i64 + 1) - h_i;
            let dy2 = (dy * dy) as u64;
            if dy2 > threshold {
                out_row.copy_from_slice(old_row);
                continue;
            }
            let half = ((threshold - dy2) as f64).sqrt() as i64;
            let lo_num = w_i - 1 - half;
            let lo = lo_num.div_euclid(2) + i64::from(lo_num.rem_euclid(2) != 0);
            let hi = (w_i - 1 + half).div_euclid(2);
            let lo = lo.clamp(0, w_i) as usize;
            let hi = hi.clamp(-1, w_i - 1);
            if hi < lo as i64 {
                out_row.copy_from_slice(old_row);
                continue;
            }
            let hi = hi as usize;
            let lo_px = lo * 4;
            let hi_px = (hi + 1) * 4;
            out_row[..lo_px].copy_from_slice(&old_row[..lo_px]);
            out_row[lo_px..hi_px].copy_from_slice(&new_row[lo_px..hi_px]);
            out_row[hi_px..].copy_from_slice(&old_row[hi_px..]);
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
#[path = "transition_tests.rs"]
mod tests;

// Wallflux GPU shaders (WGSL -> SPIR-V at build time).
//
// All pixel math is expressed in the CPU renderer's 8-bit, sRGB-encoded space:
// textures are B8G8R8A8_UNORM and no gamma conversion is applied. Integer-style
// blend weights match transition.rs (`weight(t) = round(t * 256)` and
// `(a * (256 - w) + b * w) >> 8`) so CPU and GPU frames agree within rounding.

struct Params {
    // p0: target dimensions (width, height) and per-effect parameters.
    p0: vec4<f32>,
    // p1: source dimensions or per-effect parameters.
    p1: vec4<f32>,
    // p2: filter ratio/sratio/support/kernel.
    p2: vec4<f32>,
    // p3: reserved.
    p3: vec4<f32>,
    p4: vec4<f32>,
    p5: vec4<f32>,
    p6: vec4<f32>,
    p7: vec4<f32>,
};

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var tex_a: texture_2d<f32>;
@group(0) @binding(2) var tex_b: texture_2d<f32>;
@group(0) @binding(3) var tex_c: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // One oversized triangle covering the viewport; no vertex buffer.
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let p = positions[index];
    return vec4<f32>(p, 0.0, 1.0);
}

fn pixel(pos: vec4<f32>) -> vec2<i32> {
    return vec2<i32>(i32(pos.x), i32(pos.y));
}

// Load a texel scaled to 0..255 integers (rounded), matching CPU 8-bit math.
fn load255(tex: texture_2d<f32>, p: vec2<i32>) -> vec4<f32> {
    let t = textureLoad(tex, p, 0);
    return round(clamp(t, vec4<f32>(0.0), vec4<f32>(1.0)) * 255.0);
}

fn load_unit(tex: texture_2d<f32>, p: vec2<i32>) -> vec4<f32> {
    return textureLoad(tex, p, 0);
}

// Fixed-point 8-bit mix: weight is an integer 0..256.
fn mix8(a: vec4<f32>, b: vec4<f32>, weight: f32) -> vec4<f32> {
    let inv = 256.0 - weight;
    return floor((a * inv + b * weight) / 256.0);
}

fn out8(value: vec4<f32>) -> vec4<f32> {
    return clamp(value, vec4<f32>(0.0), vec4<f32>(255.0)) / 255.0;
}

// ---------------------------------------------------------------------------
// Copy / presentation blit
// ---------------------------------------------------------------------------

@fragment
fn fs_copy(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return load_unit(tex_a, pixel(pos));
}

// ---------------------------------------------------------------------------
// Cover-fit scaling: separable vertical pass then horizontal pass.
// Replicates image::imageops::resize (Triangle for downscale, Lanczos3 for
// upscale) so quality and pixel values track the CPU backend.
// ---------------------------------------------------------------------------

fn kernel(x: f32, kind: f32) -> f32 {
    if (kind < 0.5) {
        // Triangle.
        let a = abs(x);
        if (a < 1.0) {
            return 1.0 - a;
        }
        return 0.0;
    }
    // Lanczos3.
    let a = abs(x);
    if (a >= 3.0) {
        return 0.0;
    }
    var sx = 1.0;
    if (a > 0.0) {
        let ax = x * 3.14159265358979323846;
        sx = sin(ax) / ax;
    }
    var sy = 1.0;
    if (a > 0.0) {
        let bx = (x / 3.0) * 3.14159265358979323846;
        sy = sin(bx) / bx;
    }
    return sx * sy;
}

@fragment
fn fs_scale_v(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let out_px = pixel(pos);
    let src_h = i32(params.p1.y);
    let ratio = params.p2.x;
    let sratio = params.p2.y;
    let src_support = params.p2.z;
    let kind = params.p2.w;
    let offset = vec2<i32>(i32(params.p3.x), i32(params.p3.y));

    let input_y = (f32(out_px.y) + 0.5) * ratio;
    let left = clamp(i32(floor(input_y - src_support)), 0, src_h - 1);
    let right = clamp(i32(ceil(input_y + src_support)), left + 1, src_h);
    let center = input_y - 0.5;

    var total = vec4<f32>(0.0);
    var weight_sum = 0.0;
    let x = clamp(out_px.x, 0, i32(params.p1.x) - 1);
    for (var i = left; i < right; i = i + 1) {
        let w = kernel((f32(i) - center) / sratio, kind);
        weight_sum = weight_sum + w;
        total = total + load_unit(tex_a, offset + vec2<i32>(x, i)) * w;
    }
    return total / weight_sum;
}

@fragment
fn fs_scale_h(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let out_px = pixel(pos);
    let src_w = i32(params.p1.x);
    let ratio = params.p2.x;
    let sratio = params.p2.y;
    let src_support = params.p2.z;
    let kind = params.p2.w;
    let offset = vec2<i32>(i32(params.p3.x), i32(params.p3.y));

    let input_x = (f32(out_px.x) + 0.5) * ratio;
    let left = clamp(i32(floor(input_x - src_support)), 0, src_w - 1);
    let right = clamp(i32(ceil(input_x + src_support)), left + 1, src_w);
    let center = input_x - 0.5;

    var total = vec4<f32>(0.0);
    var weight_sum = 0.0;
    let y = clamp(out_px.y, 0, i32(params.p1.y) - 1);
    for (var i = left; i < right; i = i + 1) {
        let w = kernel((f32(i) - center) / sratio, kind);
        weight_sum = weight_sum + w;
        total = total + load_unit(tex_a, offset + vec2<i32>(i, y)) * w;
    }
    return total / weight_sum;
}

// ---------------------------------------------------------------------------
// Transition effects
// p0.x/y: width/height, p0.z: integer weight/shift/boundary, p0.w: flags
// ---------------------------------------------------------------------------

@fragment
fn fs_fade(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let a = load255(tex_a, p);
    let b = load255(tex_b, p);
    let weight = params.p0.z;
    return out8(mix8(a, b, weight));
}

@fragment
fn fs_slide(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let shift = i32(params.p0.z);
    let backward = params.p0.w > 0.5;
    if (w <= 0 || shift <= 0) {
        return load_unit(tex_a, p);
    }
    if (shift >= w) {
        return load_unit(tex_b, p);
    }
    if (backward) {
        if (p.x < shift) {
            return load_unit(tex_b, vec2<i32>(p.x + w - shift, p.y));
        }
        return load_unit(tex_a, vec2<i32>(p.x - shift, p.y));
    }
    if (p.x < w - shift) {
        return load_unit(tex_a, vec2<i32>(p.x + shift, p.y));
    }
    return load_unit(tex_b, vec2<i32>(p.x - (w - shift), p.y));
}

fn reveal(p: vec2<i32>, w: i32, boundary: i32, from_right: f32) -> vec4<f32> {
    if (boundary <= 0) {
        return load_unit(tex_a, p);
    }
    if (boundary >= w) {
        return load_unit(tex_b, p);
    }
    if (from_right > 0.5) {
        if (p.x >= w - boundary) {
            return load_unit(tex_b, p);
        }
        return load_unit(tex_a, p);
    }
    if (p.x < boundary) {
        return load_unit(tex_b, p);
    }
    return load_unit(tex_a, p);
}

@fragment
fn fs_wipe(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let boundary = i32(params.p0.z);
    // p0.w = 1 means new grows in from the right edge (CPU from_right).
    return reveal(p, w, boundary, params.p0.w);
}

@fragment
fn fs_split(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let boundary = i32(params.p0.z);
    let forward = params.p0.w;
    let top_rows = i32(params.p1.x);
    var from_right = forward;
    if (p.y >= top_rows) {
        from_right = 1.0 - forward;
    }
    return reveal(p, w, boundary, from_right);
}

fn bilinear_axis(s: f32, len_src: i32) -> vec3<f32> {
    let max_s = f32(len_src - 1);
    let c = clamp(s, 0.0, max_s);
    let i0 = i32(floor(c));
    let i1 = min(i0 + 1, len_src - 1);
    let frac = round((c - f32(i0)) * 256.0);
    return vec3<f32>(f32(i0), f32(i1), frac);
}

@fragment
fn fs_zoom(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let h = i32(params.p0.y);
    let weight = params.p0.z;
    let scale = params.p0.w;
    let cx = params.p1.x;
    let cy = params.p1.y;

    let sx = (f32(p.x) + 0.5 - cx) / scale + cx - 0.5;
    let sy = (f32(p.y) + 0.5 - cy) / scale + cy - 0.5;
    let ax = bilinear_axis(sx, w);
    let ay = bilinear_axis(sy, h);
    let x0 = i32(ax.x);
    let x1 = i32(ax.y);
    let y0 = i32(ay.x);
    let y1 = i32(ay.y);
    let fx = ax.z;
    let fy = ay.z;

    let p00 = load255(tex_a, vec2<i32>(x0, y0));
    let p01 = load255(tex_a, vec2<i32>(x0, y1));
    let p10 = load255(tex_a, vec2<i32>(x1, y0));
    let p11 = load255(tex_a, vec2<i32>(x1, y1));
    let top = mix8(p00, p10, fx);
    let bottom = mix8(p01, p11, fx);
    let old_color = mix8(top, bottom, fy);
    let new_color = load255(tex_b, p);
    return out8(mix8(old_color, new_color, weight));
}

@fragment
fn fs_blur(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let weight = params.p0.z;
    let old_color = load255(tex_a, p);
    let blurred = load255(tex_c, p);
    let new_color = load255(tex_b, p);
    let first = mix8(old_color, blurred, weight);
    return out8(mix8(first, new_color, weight));
}

@fragment
fn fs_circle(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let h = i32(params.p0.y);
    let threshold = bitcast<u32>(params.p1.x);
    // Doubled pixel-centre coordinates are integers; compare squared distance
    // against the floored scaled radius for an exact CPU-equivalent mask.
    let dx2 = 2 * p.x + 1 - w;
    let dy2 = 2 * p.y + 1 - h;
    let distance = u32(dx2 * dx2) + u32(dy2 * dy2);
    if (distance <= threshold) {
        return load_unit(tex_b, p);
    }
    return load_unit(tex_a, p);
}

// ---------------------------------------------------------------------------
// Blur preparation (exactly transition.rs blur_small + box_pass + upsample)
// ---------------------------------------------------------------------------

@fragment
fn fs_blur_down(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p1.x);
    let h = i32(params.p1.y);
    let bw = i32(params.p0.x);
    let bh = i32(params.p0.y);
    let x0 = (p.x * w) / bw;
    let x1 = min(max(((p.x + 1) * w) / bw, x0 + 1), w);
    let y0 = (p.y * h) / bh;
    let y1 = min(max(((p.y + 1) * h) / bh, y0 + 1), h);
    var sum = vec4<f32>(0.0);
    for (var y = y0; y < y1; y = y + 1) {
        for (var x = x0; x < x1; x = x + 1) {
            sum = sum + load255(tex_a, vec2<i32>(x, y));
        }
    }
    let count = f32((x1 - x0) * (y1 - y0));
    return out8(floor(sum / count));
}

@fragment
fn fs_blur_box(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let h = i32(params.p0.y);
    let horizontal = params.p1.x > 0.5;
    var sum = vec4<f32>(0.0);
    for (var d = -2; d <= 2; d = d + 1) {
        var q = p;
        if (horizontal) {
            q.x = clamp(p.x + d, 0, w - 1);
        } else {
            q.y = clamp(p.y + d, 0, h - 1);
        }
        sum = sum + load255(tex_a, q);
    }
    return out8(floor(sum / 5.0));
}

@fragment
fn fs_blur_up(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let p = pixel(pos);
    let w = i32(params.p0.x);
    let h = i32(params.p0.y);
    let bw = i32(params.p1.x);
    let bh = i32(params.p1.y);
    let sx = (f32(p.x) + 0.5) * f32(bw) / f32(w) - 0.5;
    let sy = (f32(p.y) + 0.5) * f32(bh) / f32(h) - 0.5;
    let ax = bilinear_axis(sx, bw);
    let ay = bilinear_axis(sy, bh);
    let x0 = i32(ax.x);
    let x1 = i32(ax.y);
    let y0 = i32(ay.x);
    let y1 = i32(ay.y);
    let fx = ax.z;
    let fy = ay.z;
    let p00 = load255(tex_a, vec2<i32>(x0, y0));
    let p01 = load255(tex_a, vec2<i32>(x0, y1));
    let p10 = load255(tex_a, vec2<i32>(x1, y0));
    let p11 = load255(tex_a, vec2<i32>(x1, y1));
    let top = mix8(p00, p10, fx);
    let bottom = mix8(p01, p11, fx);
    return out8(mix8(top, bottom, fy));
}

// Ordered RenderPass canvas. Normalized texture storage retains exact u8
// values; integer blend equations preserve the engine's observable rounding.
struct RasterJob {
    output_rect: vec4u,
    args: array<u32, 1020>,
}
@group(0) @binding(0) var<storage, read> seed_pixels: array<u32>;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var<storage, read> jobs: array<RasterJob>;
@group(0) @binding(3) var previous: texture_2d<f32>;
@group(0) @binding(4) var wipe_mask: texture_2d<f32>;
@group(0) @binding(5) var linear_sampler: sampler;
@group(0) @binding(6) var<storage, read_write> output_pixels: array<u32>;
@group(0) @binding(7) var<storage, read> pose_pixels: array<u32>;
struct PoseParameters {
    size: vec2u,
    origin: vec2i,
    blend: u32,
    enabled: u32,
    padding: vec2u,
}
@group(0) @binding(8) var<uniform> poses: array<PoseParameters, 2>;
@group(0) @binding(10) var<storage, read> next_pose_pixels: array<u32>;
struct SceneParameters {
    size: vec2u,
    blend: u32,
    flip_v: u32,
    textured: u32,
    half_centers: u32,
    padding: vec2u,
}
@group(0) @binding(9) var<uniform> scene: SceneParameters;
var<private> job: u32;

fn unpack(value: u32) -> vec4u {
    return (vec4u(value) >> vec4u(0u, 8u, 16u, 24u)) & vec4u(255u);
}

fn pack(value: vec4u) -> u32 {
    return value.r | (value.g << 8u) | (value.b << 16u) | (value.a << 24u);
}

fn normalized(value: vec4f) -> vec4u {
    return vec4u(round(clamp(value, vec4f(0.0), vec4f(1.0)) * 255.0));
}
fn sample_source(point: vec2u) -> vec4u {
    return normalized(textureLoad(source, vec2i(point), 0));
}

fn retained_block_sample(point: u32, extent: u32, destination: u32, block: u32, vertical: bool) -> u32 {
    let half = min(block / 2u, destination);
    if point < half { return 0u; }
    let sample = (point - half) / block + 1u;
    if sample < extent - 1u {
        if !vertical { return sample; }
        let nominal = sample * block;
        if nominal < destination {
            let count = min(block, destination - nominal);
            let start = half + (sample - 1u) * block;
            if point - start < count { return sample; }
        }
    }
    return extent - 1u;
}

// Recovered format32 equations: fixed-point weights and both historical box
// receivers keep their integer truncation, wrap and boundary behavior.
fn frame_resample(dst: vec4u, point: vec2u) -> vec4u {
    let source_size = vec2u(jobs[job].args[5], jobs[job].args[6]);
    let dimensions = vec2u(jobs[job].args[3], jobs[job].args[4]);
    let mode = jobs[job].args[7];
    if mode == 0u { return sample_source(point); }
    if mode == 4u {
        let block = jobs[job].args[10];
        let at = vec2u(retained_block_sample(point.x, source_size.x, dimensions.x, block, false),
            retained_block_sample(point.y, source_size.y, dimensions.y, block, true));
        return vec4u(sample_source(at).rgb, 255u);
    }
    if mode == 1u {
        let fixed = point * vec2u(jobs[job].args[8], jobs[job].args[9]);
        let at = fixed >> vec2u(15u);
        let fraction = fixed & vec2u(32767u);
        let inverse = vec2u(32768u) - fraction;
        let a = sample_source(at);
        var b = a; var c = a; var d = a;
        if at.x + 1u < source_size.x { b = sample_source(at + vec2u(1u, 0u)); }
        if at.y + 1u < source_size.y { c = sample_source(at + vec2u(0u, 1u)); }
        if all(at + vec2u(1u) < source_size) { d = sample_source(at + vec2u(1u)); }
        let alpha = a.a + b.a + c.a + d.a;
        if alpha == 0u { return dst; }
        let weights = vec4u(inverse.x * inverse.y, fraction.x * inverse.y,
            inverse.x * fraction.y, fraction.x * fraction.y) >> vec4u(15u);
        var result = (a * weights.x + b * weights.y + c * weights.z + d * weights.w) >> vec4u(15u);
        if alpha == 1020u { result.a = 255u; }
        return result;
    }
    var start: vec2u;
    var kernel: vec2u;
    if mode == 2u {
        start = point * source_size / dimensions;
        kernel = max((point + vec2u(1u)) * source_size / dimensions - start, vec2u(1u));
    } else {
        let ratio = vec2f(bitcast<f32>(jobs[job].args[8]), bitcast<f32>(jobs[job].args[9]));
        start = vec2u(vec2f(point) * ratio);
        kernel = max(vec2u(ratio), vec2u(1u));
    }
    var sums = vec4u(0u);
    for (var y = 0u; y < kernel.y; y += 1u) {
        for (var x = 0u; x < kernel.x; x += 1u) { sums += sample_source(start + vec2u(x, y)); }
    }
    let count = kernel.x * kernel.y;
    if mode == 2u { return vec4u(bitcast<vec4i>(sums) / i32(count)) & vec4u(255u); }
    return (sums / count) & vec4u(255u);
}

fn blend_list(dst: vec4u, src: vec4u, opacity: u32) -> vec4u {
    let a = (((opacity & 65535u) * (src.a + 1u)) >> 8u) & 255u;
    if a == 255u || dst.a == 0u {
        return vec4u(src.rgb, a);
    }
    if a == 0u {
        return dst;
    }
    if dst.a == 255u {
        let rgb = vec3i(dst.rgb) + (((vec3i(src.rgb) - vec3i(dst.rgb)) * i32(a)) >> vec3u(8u));
        return vec4u(vec3u(rgb), 255u);
    }
    let overlap = (a * dst.a) >> 8u;
    let dw = ((256u - a) * dst.a) >> 8u;
    let sw = (((256u - dst.a) * a) >> 8u) + overlap;
    let out_alpha = (sw + dw) | 1u;
    let rgb = ((src.rgb * sw + dst.rgb * dw) * (65536u / out_alpha)) >> vec3u(16u);
    return vec4u(rgb, out_alpha);
}

fn blend_canvas(dst: vec4u, src: vec4u, mode: u32) -> vec4u {
    if mode >= 6u {
        return vec4u(dst.rgb, ((dst.a + 1u) * (src[mode - 6u] + 1u) - 1u) >> 8u);
    }
    if src.a == 0u {
        return dst;
    }
    if mode == 0u {
        return blend_list(dst, src, 255u);
    }
    var product: vec4u;
    switch mode {
        case 1u: { product = src * src.a + dst * 255u; }
        case 2u: { product = src * 255u + dst * (255u - src.a); }
        case 3u: { product = src * dst; }
        case 4u: { product = src * (vec4u(255u) - dst); }
        default: { product = dst * (src + vec4u(255u)); }
    }
    return min((product + vec4u(127u)) / vec4u(255u), vec4u(255u));
}

fn plane_span(dst: vec4u, point: vec2u) -> vec4u {
    let origin = vec2u(jobs[job].args[7], jobs[job].args[8]);
    let dimensions = vec2u(jobs[job].args[5], jobs[job].args[6]);
    if any(origin >= dimensions) || any(point >= dimensions - origin) {
        return dst;
    }
    var src = sample_source(point + origin);
    src.a = (src.a * jobs[job].args[9]) / 255u;
    return blend_canvas(dst, src, jobs[job].args[10]);
}

struct Vertex {
    point: vec2f,
    reciprocal_w: f32,
    uv_over_w: vec2f,
}

fn triangle_vertex(index: u32) -> Vertex {
    return Vertex(
        vec2f(bitcast<f32>(jobs[job].args[index]), bitcast<f32>(jobs[job].args[index + 1u])),
        bitcast<f32>(jobs[job].args[index + 3u]),
        vec2f(bitcast<f32>(jobs[job].args[index + 4u]), bitcast<f32>(jobs[job].args[index + 5u])),
    );
}

fn edge(a: vec2f, b: vec2f, point: vec2f) -> f32 {
    let d = b - a;
    let p = point - a;
    return d.x * p.y - d.y * p.x;
}

fn covered(a: vec2f, b: vec2f, weight: f32) -> bool {
    return weight > 0.0 || (weight == 0.0 && (b.y < a.y || (b.y == a.y && b.x > a.x)));
}

fn plane_triangles(dst: vec4u, point: vec2f) -> vec4u {
    let argb = unpack(jobs[job].args[7]);
    let tint = argb.bgra;
    var result = dst;
    for (var triangle = 0u; triangle < jobs[job].args[9]; triangle += 1u) {
        let offset = 12u + triangle * 18u;
        let a = triangle_vertex(offset);
        let b = triangle_vertex(offset + 6u);
        let c = triangle_vertex(offset + 12u);
        let w = vec3f(edge(b.point, c.point, point), edge(c.point, a.point, point),
                      edge(a.point, b.point, point));
        if !covered(b.point, c.point, w.x) || !covered(c.point, a.point, w.y)
            || !covered(a.point, b.point, w.z) {
            continue;
        }
        var src = tint;
        if jobs[job].args[5] != 0u {
            let reciprocal_w = dot(w, vec3f(a.reciprocal_w, b.reciprocal_w, c.reciprocal_w));
            let uv = floor((a.uv_over_w * w.x + b.uv_over_w * w.y + c.uv_over_w * w.z) / reciprocal_w);
            let origin = vec2u(jobs[job].args[10], jobs[job].args[11]);
            let dimensions = vec2u(jobs[job].args[5], jobs[job].args[6]);
            if any(uv < vec2f(0.0)) || any(uv >= vec2f(dimensions - origin)) {
                continue;
            }
            src = (sample_source(vec2u(uv) + origin) * tint) / vec4u(255u);
        }
        result = blend_canvas(result, src, jobs[job].args[8]);
    }
    return result;
}

fn list_span(dst: vec4u, point: vec2u) -> vec4u {
    // Neighbour RGB at zero alpha is observable during later filtering.
    // A previous pixel's write cannot affect blending into a zero-alpha
    // destination, so each invocation can reproduce both edge writes locally.
    let column = i32(point.x) - i32(jobs[job].args[10]);
    let width = i32(jobs[job].args[9]);
    let start = vec2u(jobs[job].args[7], jobs[job].args[8] + point.y);
    if column < 0 || column >= width {
        if pack(dst) == 0u {
            let neighbor = start + vec2u(u32(clamp(column, 0, width - 1)), 0u);
            return vec4u(sample_source(neighbor).rgb, 0u);
        }
        return dst;
    }
    let sample_at = start + vec2u(u32(column), 0u);
    let result = blend_list(dst, sample_source(sample_at), jobs[job].args[11]);
    if pack(result) == 0u && column + 1 < width {
        return vec4u(sample_source(sample_at + vec2u(1u, 0u)).rgb, 0u);
    }
    return result;
}

fn multiply15(left: i32, right: i32) -> i32 {
    // Low 32 bits of a signed 64-bit product shifted right by 15.
    let low_l = left & 32767;
    let low_r = right & 32767;
    let high_l = left >> 15;
    let high_r = right >> 15;
    return ((high_l * high_r) << 15u) + high_l * low_r + low_l * high_r + ((low_l * low_r) >> 15);
}

fn arg_i(index: u32) -> i32 {
    return bitcast<i32>(jobs[job].args[index]);
}

fn list_affine(dst: vec4u, point: vec2u) -> vec4u {
    let relative = (vec2i(point) << vec2u(15u)) + vec2i(arg_i(11u), arg_i(12u));
    let transformed = vec2i(
        multiply15(arg_i(7u), relative.x) + multiply15(arg_i(8u), relative.y),
        multiply15(arg_i(9u), relative.x) + multiply15(arg_i(10u), relative.y),
    );
    let p = (transformed >> vec2u(15u)) + vec2i(arg_i(13u), arg_i(14u));
    let limit = vec2i(i32(jobs[job].args[5]), i32(jobs[job].args[6]));
    if any(p < vec2i(0)) || any(p >= limit) {
        return dst;
    }
    let first = sample_source(vec2u(p));
    var right = first;
    var bottom = first;
    var diagonal = first;
    if p.x + 1 < limit.x { right = sample_source(vec2u(p + vec2i(1, 0))); }
    if p.y + 1 < limit.y { bottom = sample_source(vec2u(p + vec2i(0, 1))); }
    if all(p + vec2i(1) < limit) { diagonal = sample_source(vec2u(p + vec2i(1))); }
    if (first.a | right.a | bottom.a | diagonal.a) == 0u {
        return dst;
    }
    let frac = transformed & vec2i(32767);
    let inv = vec2i(32768) - frac;
    var blended = (first * u32(multiply15(inv.x, inv.y))
                  + right * u32(multiply15(frac.x, inv.y))
                  + bottom * u32(multiply15(inv.x, frac.y))
                  + diagonal * u32(multiply15(frac.x, frac.y))) >> vec4u(15u);
    if jobs[job].args[1018] != 0u {
        // Interactive scaling uses the native bilinear texture unit. The
        // exact-raster switch retains the engine's truncated fixed-point sum.
        let uv = (vec2f(p) + vec2f(frac) / 32768.0 + vec2f(0.5)) / vec2f(limit);
        blended = normalized(textureSampleLevel(source, linear_sampler, uv, 0.0));
    }
    if jobs[job].args[16] >= 6u {
        return blend_canvas(dst, blended, jobs[job].args[16]);
    }
    return blend_list(dst, blended, jobs[job].args[15]);
}

// Render-task quads use normalized, wrapping power-of-two coordinates,
// depth clipping and the fixed-function alpha equation on all four channels.
fn effect_quad(dst: vec4u, point: vec2f) -> vec4u {
    let order = array<vec3u, 2>(vec3u(0u, 1u, 2u), vec3u(2u, 1u, 3u));
    var result = dst;
    for (var triangle = 0u; triangle < 2u; triangle += 1u) {
        var indices = order[triangle];
        var a = triangle_vertex(11u + indices.x * 6u);
        var b = triangle_vertex(11u + indices.y * 6u);
        var c = triangle_vertex(11u + indices.z * 6u);
        var area = edge(a.point, b.point, c.point);
        if area == 0.0 { continue; }
        if area < 0.0 {
            let old = indices.y; indices.y = indices.z; indices.z = old;
            let old_vertex = b; b = c; c = old_vertex;
            area = -area;
        }
        let weights = vec3f(edge(b.point, c.point, point), edge(c.point, a.point, point),
            edge(a.point, b.point, point));
        if !covered(b.point, c.point, weights.x) || !covered(c.point, a.point, weights.y)
            || !covered(a.point, b.point, weights.z) { continue; }
        let bary = weights / area;
        let z = (bary.x * bitcast<f32>(jobs[job].args[13u + indices.x * 6u])
            + bary.y * bitcast<f32>(jobs[job].args[13u + indices.y * 6u]))
            + bary.z * bitcast<f32>(jobs[job].args[13u + indices.z * 6u]);
        if z < 0.0 || z > 1.0 { continue; }
        let w = bary * vec3f(a.reciprocal_w, b.reciprocal_w, c.reciprocal_w);
        let denominator = (w.x + w.y) + w.z;
        if denominator == 0.0 { continue; }
        let uv = ((a.uv_over_w * w.x + b.uv_over_w * w.y) + c.uv_over_w * w.z) / denominator;
        let extent = vec2u(jobs[job].args[7], jobs[job].args[8]);
        let wrapped = uv - floor(uv);
        let at = vec2u(floor(wrapped * vec2f(extent))) % extent;
        let dimensions = vec2u(jobs[job].args[5], jobs[job].args[6]);
        var sample = vec4u(0u);
        if all(at < dimensions) { sample = sample_source(at); }
        let tint = unpack(jobs[job].args[9]).bgra;
        sample = (sample * tint + vec4u(127u)) / vec4u(255u);
        if jobs[job].args[10] != 0u { sample.a = tint.a; }
        result = (sample * sample.a + result * (255u - sample.a) + 127u) / 255u;
    }
    return result;
}

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4f(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
}

@fragment
fn seed(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let point = vec2u(position.xy);
    return vec4f(unpack(seed_pixels[point.y * jobs[0].output_rect.z + point.x])) / 255.0;
}

// Copy and proven-opaque spans need no destination fetch or ping-pong pass.
@fragment
fn span_fragment_stage(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let point = vec2u(position.xy) - vec2u(jobs[0].args[1], jobs[0].args[2]);
    let origin = vec2u(jobs[0].args[7], jobs[0].args[8]);
    let size = vec2u(jobs[0].args[5], jobs[0].args[6]);
    if jobs[0].args[0] != 4u && (any(origin >= size) || any(point >= size - origin)) { discard; }
    return vec4f(sample_source(point + origin)) / 255.0;
}

struct TriangleVertexOutput {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@vertex
fn triangle_vertex_stage(@location(0) point: vec2f, @location(1) reciprocal_w: f32,
    @location(2) uv_over_w: vec2f) -> TriangleVertexOutput {
    let size = vec2f(f32(jobs[0].output_rect.z), f32(jobs[0].output_rect.y));
    let clip_w = 1.0 / reciprocal_w;
    let ndc = vec2f(point.x * 2.0 / size.x - 1.0, 1.0 - point.y * 2.0 / size.y);
    var result: TriangleVertexOutput;
    result.position = vec4f(ndc * clip_w, 0.0, clip_w);
    // Perspective interpolation performs sum(lambda*u/W)/sum(lambda/W).
    result.uv = uv_over_w / reciprocal_w;
    return result;
}

@fragment
fn triangle_fragment_stage(input: TriangleVertexOutput) -> @location(0) vec4f {
    let point = vec2u(input.position.xy);
    let dst = normalized(textureLoad(previous, vec2i(point), 0));
    let tint = unpack(jobs[0].args[7]).bgra;
    var sample = tint;
    if jobs[0].args[5] != 0u {
        let origin = vec2u(jobs[0].args[10], jobs[0].args[11]);
        let size = vec2u(jobs[0].args[5], jobs[0].args[6]);
        let uv = floor(input.uv);
        if any(uv < vec2f(0.0)) || any(uv >= vec2f(size - origin)) { discard; }
        sample = (sample_source(vec2u(uv) + origin) * tint) / vec4u(255u);
    }
    return vec4f(blend_canvas(dst, sample, jobs[0].args[8])) / 255.0;
}

struct SceneVertexOutput {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) @interpolate(flat) color: vec4f,
    @location(2) @interpolate(flat) pixel_offset: vec2f,
}

@vertex
fn scene_vertex_stage(@location(0) point: vec2f, @location(1) reciprocal_w: f32,
    @location(2) uv_over_w: vec2f, @location(3) color: vec4f,
    @location(4) pixel_offset: vec2f) -> SceneVertexOutput {
    let clip_w = 1.0 / reciprocal_w;
    let ndc = vec2f(point.x * 2.0 / f32(scene.size.x) - 1.0, 1.0 - point.y * 2.0 / f32(scene.size.y));
    var result: SceneVertexOutput;
    result.position = vec4f(ndc * clip_w, 0.0, clip_w);
    result.uv = uv_over_w / reciprocal_w;
    result.color = color;
    result.pixel_offset = pixel_offset;
    return result;
}

fn scene_bilinear(pixel: vec2f) -> vec4f {
    let size = textureDimensions(source);
    let point = clamp(pixel - vec2f(0.5), vec2f(0.0), vec2f(size - vec2u(1u)));
    let lo = vec2i(floor(point));
    let hi = min(lo + vec2i(1), vec2i(size) - vec2i(1));
    let fraction = point - vec2f(lo);
    let a = vec4f(normalized(textureLoad(source, lo, 0)));
    let b = vec4f(normalized(textureLoad(source, vec2i(hi.x, lo.y), 0)));
    let c = vec4f(normalized(textureLoad(source, vec2i(lo.x, hi.y), 0)));
    let d = vec4f(normalized(textureLoad(source, hi, 0)));
    return ((a * (1.0 - fraction.x) + b * fraction.x) * (1.0 - fraction.y)
        + (c * (1.0 - fraction.x) + d * fraction.x) * fraction.y) / 255.0;
}

@fragment
fn scene_fragment_stage(input: SceneVertexOutput) -> @location(0) vec4f {
    var color = input.color;
    if scene.textured != 0u {
        var pixel = vec2f(vec2u(input.position.xy)) + vec2f(f32(scene.half_centers) * 0.5) + input.pixel_offset;
        if scene.flip_v != 0u { pixel.y = f32(textureDimensions(source).y) - pixel.y; }
        color *= scene_bilinear(pixel);
    }
    let sample = vec4u(clamp(floor(color + vec4f(0.5)), vec4f(0.0), vec4f(255.0)));
    let destination = normalized(textureLoad(previous, vec2i(input.position.xy), 0));
    return vec4f(blend_canvas(destination, sample, scene.blend)) / 255.0;
}

@fragment
fn pose_fragment_stage(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let point = vec2u(position.xy);
    let first = poses[0];
    let first_point = point - bitcast<vec2u>(first.origin);
    var result = normalized(textureLoad(previous, vec2i(point), 0));
    if all(first_point < first.size) {
        result = blend_canvas(result, unpack(pose_pixels[first_point.y * first.size.x + first_point.x]), first.blend);
    } else if first.blend >= 6u {
        result = blend_canvas(result, vec4u(0u), first.blend);
    }
    let second = poses[1];
    if second.enabled != 0u {
        let second_point = point - bitcast<vec2u>(second.origin);
        if all(second_point < second.size) {
            result = blend_canvas(result, unpack(next_pose_pixels[second_point.y * second.size.x + second_point.x]), second.blend);
        } else if second.blend >= 6u {
            result = blend_canvas(result, vec4u(0u), second.blend);
        }
    }
    return vec4f(result) / 255.0;
}

fn image_sampled(dst: vec4u, point: vec2u) -> vec4u {
    let at = vec2u(jobs[job].args[12u + point.x],
        jobs[job].args[12u + jobs[job].args[7] + point.y]);
    let tint = unpack(jobs[job].args[9]).bgra;
    var src = (sample_source(at) * tint + vec4u(127u)) / vec4u(255u);
    if jobs[job].args[11] < 6u {
        src.a = (src.a * jobs[job].args[10] + 127u) / 255u;
    }
    return blend_canvas(dst, src, jobs[job].args[11]);
}

@fragment
fn fragment(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let canvas_point = vec2u(position.xy);
    let id = vec3u(canvas_point - vec2u(jobs[0].args[1], jobs[0].args[2]), 0u);
    let dst = normalized(textureLoad(previous, vec2i(canvas_point), 0));
    var result: vec4u;
    switch jobs[job].args[0] {
        case 0u: { result = plane_span(dst, id.xy); }
        case 1u: { result = plane_triangles(dst, vec2f(canvas_point) + vec2f(0.5)); }
        case 2u: { result = list_span(dst, id.xy); }
        case 3u: { result = list_affine(dst, canvas_point); }
        case 4u: { result = sample_source(id.xy + vec2u(jobs[job].args[7], jobs[job].args[8])); }
        case 5u: {
            var src = sample_source(id.xy + vec2u(jobs[job].args[7], jobs[job].args[8]));
            src.a = (src.a * jobs[job].args[9] + 127u) / 255u;
            result = blend_canvas(dst, src, 0u);
        }
        case 6u: {
            let alpha = jobs[job].args[7];
            let sample = vec4u(sample_source(id.xy).rgb, alpha);
            result = (sample * alpha + dst * (255u - alpha) + 127u) / 255u;
        }
        case 7u: {
            let step = jobs[job].args[8];
            let blue = normalized(textureLoad(wipe_mask, vec2i(id.xy), 0)).b;
            var sample = sample_source(id.xy);
            if jobs[job].args[7] == 0u {
                if blue >= step { sample.a = 0u; }
            } else {
                sample.a = 255u - u32(clamp(i32(step) + i32(blue) - 256, 0, 255));
            }
            result = (sample * sample.a + dst * (255u - sample.a) + 127u) / 255u;
        }
        case 8u: {
            result = dst;
            let extent = vec2i(i32(jobs[job].args[5]), i32(jobs[job].args[6]));
            for (var tap = 0u; tap < jobs[job].args[7]; tap += 1u) {
                let arg = 8u + tap * 3u;
                let position = vec2i(id.xy) - vec2i(arg_i(arg), arg_i(arg + 1u));
                if any(position < vec2i(0)) || any(position >= extent) { continue; }
                var sample = sample_source(vec2u(position));
                sample.a = (sample.a * jobs[job].args[arg + 2u] + 127u) / 255u;
                result = (sample * sample.a + result * (255u - sample.a) + 127u) / 255u;
            }
        }
        case 9u: { result = effect_quad(dst, vec2f(canvas_point)); }
        case 10u: { result = frame_resample(dst, id.xy); }
        case 11u: { result = image_sampled(dst, id.xy); }
        default: { result = dst; }
    }
    return vec4f(result) / 255.0;
}

@compute @workgroup_size(8, 8)
fn pack_frame(@builtin(global_invocation_id) id: vec3u) {
    let size = textureDimensions(previous);
    if any(id.xy >= size) { return; }
    output_pixels[id.y * size.x + id.x] = pack(normalized(textureLoad(previous, vec2i(id.xy), 0)));
}

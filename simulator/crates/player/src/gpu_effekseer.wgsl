// Ordered Type61 sprite raster. One invocation owns one destination pixel;
// its tile list preserves both quad order and the original strip triangles.
struct Vertex { position: vec4<f32>, uv: vec4<f32>, color: vec4<f32> }
struct Triangle { vertices: array<Vertex, 3>, bounds: vec4<u32>, state: vec4<i32> }
struct Parameters { region: vec4<u32>, canvas_info: vec4<u32>, source: vec4<u32> }
@group(0) @binding(0) var<storage, read_write> pixels: array<u32>;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var<storage, read> triangles: array<Triangle>;
@group(0) @binding(3) var<uniform> parameters: Parameters;
@group(0) @binding(4) var<storage, read> tile_data: array<u32>;
@group(0) @binding(6) var<storage, read_write> depths: array<atomic<u32>>;
var<workgroup> tile_written: atomic<u32>;

fn edge(a: vec2<f32>, b: vec2<f32>, p: vec2<f32>) -> f32 {
    return (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
}
fn top_left(a: vec2<f32>, b: vec2<f32>) -> bool {
    let dy = b.y - a.y;
    return dy < 0.0 || (dy == 0.0 && b.x > a.x);
}
fn address(value: i32, size: i32, wrap: i32) -> i32 {
    if wrap == 0 { return ((value % size) + size) % size; }
    return clamp(value, 0, size - 1);
}
fn texel(point: vec2<i32>, wrap: i32) -> vec4<f32> {
    let size = vec2<i32>(parameters.source.xy);
    return floor(textureLoad(source, vec2<i32>(address(point.x, size.x, wrap),
        address(point.y, size.y, wrap)), 0) * 255.0 + vec4<f32>(0.5));
}
fn sample_sprite(uv: vec2<f32>, sampling_mode: i32, wrap: i32) -> vec4<f32> {
    if parameters.source.x == 0u { return vec4<f32>(255.0); }
    let coordinate = uv * vec2<f32>(parameters.source.xy);
    if sampling_mode == 0 { return texel(vec2<i32>(floor(coordinate)), wrap); }
    let point = coordinate - vec2<f32>(0.5);
    let base = floor(point);
    let fraction = point - base;
    let at = vec2<i32>(base);
    let a = texel(at, wrap);
    let b = texel(at + vec2<i32>(1, 0), wrap);
    let c = texel(at + vec2<i32>(0, 1), wrap);
    let d = texel(at + vec2<i32>(1, 1), wrap);
    return (a * (1.0 - fraction.x) + b * fraction.x) * (1.0 - fraction.y)
        + (c * (1.0 - fraction.x) + d * fraction.x) * fraction.y;
}
fn blend(destination: vec4<f32>, source_color: vec4<f32>, mode: i32) -> vec4<f32> {
    let alpha = source_color.a / 255.0;
    var result = source_color;
    switch mode {
        case 1: { result = source_color * alpha + destination * (1.0 - alpha); }
        case 2: { result = source_color * alpha + destination; }
        case 3: { result = destination - source_color * alpha; }
        case 4: { result = destination * source_color / 255.0; }
        default: {}
    }
    let bounded = clamp(result, vec4<f32>(0.0), vec4<f32>(255.0));
    let integer = floor(bounded);
    return integer + select(vec4<f32>(0.0), vec4<f32>(1.0), bounded - integer >= vec4<f32>(0.5));
}
fn raster_pixel(id: vec3<u32>) -> u32 {
    if any(id.xy >= parameters.region.zw) { return 0u; }
    let point = parameters.region.xy + id.xy;
    let pixel_index = point.y * parameters.canvas_info.x + point.x;
    let packed = pixels[pixel_index];
    var destination = vec4<f32>(f32(packed & 255u), f32((packed >> 8u) & 255u),
        f32((packed >> 16u) & 255u), f32(packed >> 24u));
    let old_depth = atomicLoad(&depths[pixel_index]);
    // Zero is the clear sentinel. All admitted Z values are 0..=1, so their
    // exact IEEE bit pattern plus one never collides with that sentinel.
    var depth = 1.0;
    if old_depth != 0u { depth = bitcast<f32>(old_depth - 1u); }
    var depth_changed = false;
    var count = 0u;
    let tile_at = ((id.y / 8u) * parameters.canvas_info.y + id.x / 8u) * 2u;
    let tile = vec2<u32>(tile_data[tile_at], tile_data[tile_at + 1u]);
    for (var item = 0u; item < tile.y; item += 1u) {
        let triangle = triangles[tile_data[parameters.canvas_info.z + tile.x + item]];
        if any(point < triangle.bounds.xy) || any(point >= triangle.bounds.xy + triangle.bounds.zw) { continue; }
        let a = triangle.vertices[0];
        let b = triangle.vertices[1];
        let c = triangle.vertices[2];
        let p = vec2<f32>(point);
        let edges = vec3<f32>(edge(b.position.xy, c.position.xy, p),
            edge(c.position.xy, a.position.xy, p), edge(a.position.xy, b.position.xy, p));
        let inclusion = vec3<bool>(top_left(b.position.xy, c.position.xy),
            top_left(c.position.xy, a.position.xy), top_left(a.position.xy, b.position.xy));
        if any(edges < vec3<f32>(0.0)) || any((edges == vec3<f32>(0.0)) & !inclusion) { continue; }
        let area = edge(a.position.xy, b.position.xy, c.position.xy);
        let weights = edges / area;
        let z = (a.position.z * weights.x + b.position.z * weights.y) + c.position.z * weights.z;
        if !(z >= 0.0 && z <= 1.0) || ((triangle.state.w & 1) != 0 && z > depth) { continue; }
        let uv = (a.uv.xy * weights.x + b.uv.xy * weights.y) + c.uv.xy * weights.z;
        let color = (a.color * weights.x + b.color * weights.y) + c.color * weights.z;
        let source_color = sample_sprite(uv, triangle.state.y, triangle.state.z) * color / 255.0;
        destination = blend(destination, source_color, triangle.state.x);
        if (triangle.state.w & 2) != 0 { depth = z; depth_changed = true; }
        count += 1u;
    }
    if count != 0u {
        let channels = vec4<u32>(destination);
        pixels[pixel_index] = channels.x | (channels.y << 8u) | (channels.z << 16u) | (channels.w << 24u);
    }
    if depth_changed { atomicStore(&depths[pixel_index], bitcast<u32>(depth) + 1u); }
    return count;
}

@compute @workgroup_size(8, 8)
fn effekseer(@builtin(global_invocation_id) id: vec3<u32>,
    @builtin(local_invocation_index) lane: u32) {
    if lane == 0u { atomicStore(&tile_written, 0u); }
    workgroupBarrier();
    // Out-of-bounds lanes return zero from the helper and still reach both
    // barriers. The tile's <=131072 triangles times64 lanes fit in one u32.
    let count = raster_pixel(id);
    if count != 0u { atomicAdd(&tile_written, count); }
    workgroupBarrier();
    if lane == 0u {
        let total = atomicLoad(&tile_written);
        if total != 0u {
            let before = atomicAdd(&depths[parameters.canvas_info.w], total);
            if before > 0xffffffffu - total {
                atomicAdd(&depths[parameters.canvas_info.w + 1u], 1u);
            }
        }
    }
}

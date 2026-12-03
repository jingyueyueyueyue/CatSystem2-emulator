@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var<storage, read> pixels: array<u32>;
@group(0) @binding(3) var unpacked: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn unpack(@builtin(global_invocation_id) point: vec3u) {
    let size = textureDimensions(unpacked);
    if any(point.xy >= size) { return; }
    let word = pixels[point.y * size.x + point.x];
    textureStore(unpacked, point.xy, vec4f((vec4u(word) >> vec4u(0u, 8u, 16u, 24u)) & vec4u(255u)) / 255.0);
}

struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}
@vertex
fn vertex(@builtin(vertex_index) index: u32) -> VertexOutput {
    let point = array(vec2f(-1.0, -1.0), vec2f(3.0, -1.0), vec2f(-1.0, 3.0))[index];
    var result: VertexOutput;
    result.position = vec4f(point, 0.0, 1.0);
    result.uv = vec2f(point.x * 0.5 + 0.5, 0.5 - point.y * 0.5);
    return result;
}
@fragment
fn fragment(input: VertexOutput) -> @location(0) vec4f {
    return textureSample(frame, linear_sampler, input.uv);
}

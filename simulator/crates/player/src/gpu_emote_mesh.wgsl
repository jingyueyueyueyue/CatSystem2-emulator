// Hardware coverage/linear UV interpolation. Positions have a half pixel shift
// so the runtime's integer sample locations coincide with hardware centers.
struct MeshVertex {
    @builtin(position) position: vec4f,
    @location(0) @interpolate(linear) uv: vec2f,
    @location(1) @interpolate(flat) generation: u32,
}
@vertex
fn mesh_vertex(@location(0) position: vec2f, @location(1) uv: vec2f,
    @builtin(instance_index) generation: u32) -> MeshVertex {
    return MeshVertex(vec4f(position, 0.0, 1.0), uv, generation);
}
@fragment
fn mesh_fragment(vertex: MeshVertex) -> @location(0) vec4f {
    return vec4f(vertex.uv, f32(vertex.generation), 0.0);
}

@group(0) @binding(4) var mesh_coverage: texture_2d<f32>;
@group(0) @binding(5) var<storage, read_write> mesh_rgba: array<u32>;
@group(0) @binding(6) var<storage, read_write> mesh_stencil: array<u32>;
@group(1) @binding(0) var mesh_atlas: texture_2d<u32>;

// Keep the existing integer straight-RGBA and serial stencil representation.
// Each ordered mesh is rasterized then composited before the next mesh starts.
@compute @workgroup_size(8, 8)
fn mesh_sprite(@builtin(global_invocation_id) id: vec3u) {
    command_offset = 0u;
    if any(id.xy >= vec2u(command(0u), command(1u))) { return; }
    let pos = id.xy + vec2u(command(2u), command(3u));
    let local = pos - vec2u(command(5u), command(6u));
    let coverage = textureLoad(mesh_coverage, vec2i(local + vec2u(command(15u), 0u)), 0);
    if coverage.z != f32(command(14u)) { return; }
    let index = local.y * command(4u) + local.x;
    let serial = command(7u);
    let reference = command(9u);
    let operation = command(10u) & 255u;
    if serial != 0u {
        let previous = mesh_stencil[index];
        let stencil = select(command(8u), previous & 255u, (previous >> 8u) == serial);
        if stencil != reference { return; }
    }
    let base = vec2i(bitcast<i32>(command(12u)), bitcast<i32>(command(13u)));
    var sample = sample_atlas(mesh_atlas, base, coverage.xy, vec2f(0.0));
    if (command(10u) & 256u) != 0u { sample = Sample(sample.color.bgra, sample.error.bgra); }
    let alpha = clamp(sample.color.a / 255.0 * bitcast<f32>(command(11u)), 0.0, 1.0);
    if operation == 0u {
        if alpha != 0.0 {
            mesh_rgba[index] = source_over(mesh_rgba[index], sample, alpha, 0.0).x;
        }
    } else {
        let stencil = select(reference, (reference + operation) & 255u, alpha * 255.0 >= 64.5);
        mesh_stencil[index] = (serial << 8u) | stencil;
    }
}

@vertex
fn mesh_packed_vertex(@location(0) position: vec2f, @location(1) uv: vec2f,
    @location(2) scale: vec2f, @location(3) translation: vec2f) -> MeshVertex {
    return MeshVertex(vec4f(position * scale + translation, 0.0, 1.0), uv, 0u);
}

@fragment
fn mesh_packed_fragment(vertex: MeshVertex) -> @location(0) vec2u {
    // UVs are finite. Incrementing U's bit pattern leaves a reversible
    // encoding whose zero value identifies the page's cleared texels.
    return bitcast<vec2u>(vertex.uv) + vec2u(1u, 0u);
}

@group(0) @binding(8) var mesh_packed_coverage: texture_2d<u32>;

@group(1) @binding(1) var mesh_atlas_1: texture_2d<u32>;
@group(1) @binding(2) var mesh_atlas_2: texture_2d<u32>;
@group(1) @binding(3) var mesh_atlas_3: texture_2d<u32>;
@group(1) @binding(4) var mesh_atlas_4: texture_2d<u32>;
@group(1) @binding(5) var mesh_atlas_5: texture_2d<u32>;
@group(1) @binding(6) var mesh_atlas_6: texture_2d<u32>;
@group(1) @binding(7) var mesh_atlas_7: texture_2d<u32>;

fn mesh_sample_packed_atlas(slot: u32, base: vec2i, uv: vec2f) -> Sample {
    let uncertainty = vec2f(0.0);
    switch slot {
        case 0u: { return sample_atlas(mesh_atlas, base, uv, uncertainty); }
        case 1u: { return sample_atlas(mesh_atlas_1, base, uv, uncertainty); }
        case 2u: { return sample_atlas(mesh_atlas_2, base, uv, uncertainty); }
        case 3u: { return sample_atlas(mesh_atlas_3, base, uv, uncertainty); }
        case 4u: { return sample_atlas(mesh_atlas_4, base, uv, uncertainty); }
        case 5u: { return sample_atlas(mesh_atlas_5, base, uv, uncertainty); }
        case 6u: { return sample_atlas(mesh_atlas_6, base, uv, uncertainty); }
        default: { return sample_atlas(mesh_atlas_7, base, uv, uncertainty); }
    }
}

@compute @workgroup_size(8, 8)
fn mesh_sprite_packed(@builtin(global_invocation_id) id: vec3u) {
    let tile = id.xy / 16u;
    let tile_offset = draw[0u] + tile.y * draw[1u] + tile.x;
    let first = draw[tile_offset];
    let last = draw[tile_offset + 1u];
    if first == last { return; }
    let local = id.xy + vec2u(draw[2u], draw[3u]);
    let index = local.y * draw[4u] + local.x;
    if local.x >= draw[4u] || local.y >= draw[5u] { return; }
    let first_page = (draw[6u] & 1u) != 0u;
    let use_stencil = (draw[6u] & 2u) != 0u;
    var rgba = 0u;
    var stencil = 0u;
    var color_written = false;
    var stencil_written = false;
    if !first_page {
        rgba = mesh_rgba[index];
        if use_stencil { stencil = mesh_stencil[index]; }
    }
    for (var entry = first; entry < last; entry += 1u) {
        command_offset = 8u + draw[draw[0u] + entry] * 16u;
        let run_origin = vec2u(command(2u), command(3u));
        if any(local < run_origin) { continue; }
        let inside = local - run_origin;
        if any(inside >= vec2u(command(0u), command(1u))) { continue; }
        let coverage = textureLoad(mesh_packed_coverage, vec2i(inside + vec2u(command(4u), command(5u))), 0).xy;
        if coverage.x == 0u { continue; }
        let uv = bitcast<vec2f>(coverage - vec2u(1u, 0u));
        let serial = command(7u);
        let reference = command(9u);
        let operation = command(10u) & 255u;
        if serial != 0u {
            let value = select(command(8u), stencil & 255u, (stencil >> 8u) == serial);
            if value != reference { continue; }
        }
        let base = vec2i(bitcast<i32>(command(12u)), bitcast<i32>(command(13u)));
        var sample = mesh_sample_packed_atlas(command(14u), base, uv);
        if (command(10u) & 256u) != 0u { sample = Sample(sample.color.bgra, sample.error.bgra); }
        let alpha = clamp(sample.color.a / 255.0 * bitcast<f32>(command(11u)), 0.0, 1.0);
        if operation == 0u {
            if alpha != 0.0 {
                rgba = source_over(rgba, sample, alpha, 0.0).x;
                color_written = true;
            }
        } else {
            let value = select(reference, (reference + operation) & 255u, alpha * 255.0 >= 64.5);
            stencil = (serial << 8u) | value;
            stencil_written = true;
        }
    }
    if color_written { mesh_rgba[index] = rgba; }
    if stencil_written { mesh_stencil[index] = stencil; }
}

// Per-pixel Z-depth shader for TMP terrain tiles.
//
// TMP_TileBlitter @ 0x00547CF0 adds its Z-data byte to the base.
// The ground row is canvas_top - (z_adjust + byte), where z_adjust
// carries draw_offset.y - tileH - 15*level. One native Z unit is one
// world row; low16 storage shares the sprite paths' attachment axis.

struct Camera {
    screen_size: vec2f,
    camera_pos: vec2f,
    zoom: f32,
    world_origin_y: f32,
    world_height: f32,
    pad1: f32,
    native_z_origin_y: f32,
    native_z_pan: f32,
};
@group(0) @binding(0) var<uniform> camera: Camera;

// The tile atlas (encoded colour), its sampler and its R8 depth plane.
// VERA-only, experimental (docs/en/zoom-one-pass.md): while the battlefield
// draws zoomed in with HD art on, the atlas's HD binding
// (`TileAtlas::bind_hd_twin`) binds its 2x twin at 0 (premultiplied, two
// levels) with a linear sampler; the depth plane stays the 1x one, so a
// colour page larger than the depth plane is the twin.
@group(1) @binding(0) var t_sprite: texture_2d<f32>;
@group(1) @binding(1) var s_sprite: sampler;
@group(1) @binding(2) var t_zdepth: texture_2d<f32>;

struct Instance {
    @location(0) position: vec2f,
    @location(1) size: vec2f,
    @location(2) uv_origin: vec2f,
    @location(3) uv_size: vec2f,
    @location(4) depth: f32,
    @location(5) tint: vec3f,
    @location(6) alpha_rotation: vec4f,
    @location(8) fx_flags: u32,
    @location(9) shore_corners: vec4f,
    @location(11) z_adjust: f32,
    @location(13) diamond_offset: vec2f,
    @location(14) palette_light: vec4u,
};

struct VertexOutput {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) tint: vec3f,
    @location(2) @interpolate(flat) canvas_top: f32,
    @location(3) @interpolate(flat) z_adjust: f32,
    @location(4) @interpolate(flat) fx_flags: u32,
    @location(5) diamond: vec2f,
    @location(6) @interpolate(flat) shore_corners: vec4f,
    @location(11) @interpolate(flat) palette_light: vec4u,
};

@vertex
fn vs_main(
    @builtin(vertex_index) idx: u32,
    instance: Instance,
) -> VertexOutput {
    var quad_pos = array<vec2f, 6>(
        vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
        vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
    );
    var quad_uv = array<vec2f, 6>(
        vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
        vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
    );

    let local: vec2f = quad_pos[idx];
    // Transform only the quad. Depth masks and UVs stay in source space.
    var corner = instance.position + local * instance.size;
    let angle = instance.alpha_rotation.y;
    if angle != 0.0 {
        let pivot = instance.alpha_rotation.zw;
        let d = corner - pivot;
        let c = cos(angle);
        let s = sin(angle);
        corner = pivot + vec2f(c*d.x - s*d.y, s*d.x + c*d.y);
    }
    // Snap the corners to whole world pixels, then scale by the zoom: each
    // world pixel is one zoom-sized block (docs/en/zoom-one-pass.md), the same
    // rounding as the other tactical blitters; at zoom 1 the plain rounding.
    let pixel_pos: vec2f = select(
        world_block_corner(corner - camera.camera_pos),
        (corner - camera.camera_pos) * camera.zoom, angle != 0.0);

    let clip_x: f32 = (pixel_pos.x / camera.screen_size.x) * 2.0 - 1.0;
    let clip_y: f32 = 1.0 - (pixel_pos.y / camera.screen_size.y) * 2.0;

    var output: VertexOutput;
    // Set position.z to 0.5 (midpoint) — frag_depth overrides the actual depth.
    output.position = vec4f(clip_x, clip_y, 0.5, 1.0);
    output.uv = instance.uv_origin + quad_uv[idx] * instance.uv_size;
    output.tint = instance.tint;
    output.canvas_top = instance.position.y;
    output.z_adjust = instance.z_adjust;
    output.fx_flags = instance.fx_flags;
    output.diamond = local * instance.size + instance.diamond_offset;
    output.shore_corners = instance.shore_corners;
    output.palette_light = instance.palette_light;
    return output;
}


// RA2_DEBUG_DEPTH_VIEW (camera.pad1 > 0.5): depth as grey, wrapping every
// 128 world rows, so depth ordering can be read off a screenshot.
fn debug_depth_color(depth: f32) -> vec4f {
    let rows: f32 = world_row_from_native_depth(depth,
        native_z_origin_row(camera.camera_pos.y + camera.native_z_origin_y, camera.native_z_pan));
    let g: f32 = fract(rows / 128.0);
    return vec4f(g, g, g, 1.0);
}

struct FragOutput {
    @location(0) color: vec4f,
    @builtin(frag_depth) depth: f32,
};


// Palette and stored-depth mechanisms are supplied by tactical_shader::source.

fn covered_color(input: VertexOutput) -> vec4f {
    // Derivatives first, in uniform control flow.
    let uv_dx = dpdx(input.uv);
    let uv_dy = dpdy(input.uv);
    let depth_size = textureDimensions(t_zdepth);
    let page_size = textureDimensions(t_sprite);
    var color: vec4f;
    if (page_size.x > depth_size.x) {
        // The HD twin, at the level whose texels match the target's pixels
        // (log2 of the twin texels a target pixel spans, clamped by the
        // sampler to its last level, one texel per tile pixel); less than
        // half covered is outside the tile.
        let dims = vec2f(page_size);
        let span = max(length(uv_dx * dims), length(uv_dy * dims));
        let lod = max(log2(max(span, 1e-6)), 0.0);
        let twin = textureSampleLevel(t_sprite, s_sprite, input.uv, lod);
        if (twin.a < 0.5) {
            discard;
        }
        color = vec4f(min(twin.rgb / twin.a, vec3f(1.0)), 1.0);
    } else {
        // Tile pages are Rgba8Unorm: this is already the encoded colour.
        color = textureSampleLevel(t_sprite, s_sprite, input.uv, 0.0);
    }
    if (color.a < 0.01) {
        discard;
    }

    return color;
}

fn tile_depth(input: VertexOutput) -> f32 {
    // The R8 depth texel read by a nearest sample of `uv`.
    let depth_size = textureDimensions(t_zdepth);
    let depth_texel = vec2i(clamp(input.uv * vec2f(depth_size), vec2f(0.0), vec2f(depth_size) - 1.0));
    let z_byte: f32 = round(textureLoad(t_zdepth, depth_texel, 0).r * 255.0);
    let ground_row: f32 = input.canvas_top - (input.z_adjust + z_byte);
    return stored_native_depth(32768
        + native_z_origin_row(camera.camera_pos.y + camera.native_z_origin_y, camera.native_z_pan)
        - i32(round(ground_row)));
}

@fragment
fn fs_main(input: VertexOutput) -> FragOutput {
    let color = covered_color(input);
    let frag_depth = tile_depth(input);
    var output: FragOutput;
    output.color = vec4f(resolve_palette(color.rgb, input.tint, opaque_palette(input.palette_light, color.a, 0u), 1u, tactical_a_at(input.position.xy)), color.a);
    output.depth = frag_depth;
    if (camera.pad1 > 0.5) {
        output.color = debug_depth_color(frag_depth);
    }
    return output;
}

@group(2) @binding(0) var water_material: texture_2d<f32>;
@group(3) @binding(0) var<uniform> water_recognition_threshold: f32;

struct WaterMaskOutput {
    @location(0) terrain: vec4f,
    @builtin(frag_depth) depth: f32,
};

@fragment
fn fs_water_mask(input: VertexOutput) -> WaterMaskOutput {
    // Replay TMP coverage and Z in tile walk order. A dry cliff can
    // replace the water below it after passing the same depth test.
    let color = covered_color(input);
    let elevation = f32((input.fx_flags >> 16u) & 255u) / 255.0; // FX_TERRAIN_ELEVATION_SHIFT
    // Keep the stock shroud/fog edge in the terrain composition. A
    // refracted tap must be fully visible as well as belong to WaterSet.
    let edges = (input.fx_flags >> 9u) & 15u; // FX_TERRAIN_WATER_EDGES
    let pure_water = (input.fx_flags & 256u) != 0u; // FX_TERRAIN_WATER
    var wet = pure_water;
    if !pure_water && edges != 0u {
        let texel = vec2i(input.uv * vec2f(textureDimensions(water_material)));
        let material = textureLoad(water_material, texel, 0).rg;
        let material_edges = u32(round(material.r * 255.0));
        wet = (material_edges & edges) != 0u && material.g >= water_recognition_threshold;
    }
    let visible = color.a >= 0.999 && tactical_a_at(input.position.xy) >= 127u;
    if !wet || !visible {
        // Keep the hidden-water class for weather, even when ripples may
        // only sample fully visible water.
        let hidden_class = select(0.0, 0.75, wet && color.a >= 0.999);
        // For dry land the unused shore-depth lane carries the fractional height of a straight ramp.
        let ramp = (input.fx_flags >> 24u) & 31u;
        let dx = (input.diamond.x - 30.0) / 30.0;
        let dy = input.diamond.y / 15.0;
        let st = vec2f(dy + dx, dy - dx) * 0.5;
        var rise = 0.0;
        switch ramp {
            case 1u: { rise = 2.0 * st.x; }
            case 2u: { rise = 2.0 * st.y; }
            case 3u: { rise = (1.0 - st.x) / 1.5; }
            case 4u: { rise = (1.0 - st.y) / 1.5; }
            default: {}
        }
        return WaterMaskOutput(vec4f(select(hidden_class, 0.25, visible), saturate(rise), elevation, 1.0), tile_depth(input));
    }
    // Project the source pixel from the TMP canvas onto the isometric cell.
    // Shared corner values interpolate continuously across neighboring tiles.
    let dx = (input.diamond.x - 30.0) / 30.0;
    let dy = input.diamond.y / 15.0;
    let st = saturate(vec2f(dy + dx, dy - dx) * 0.5);
    let near = mix(input.shore_corners.x, input.shore_corners.y, st.x);
    let far = mix(input.shore_corners.z, input.shore_corners.w, st.x);
    // Visible shore water uses its own class so ripples can keep their opt-in.
    return WaterMaskOutput(vec4f(select(0.875, 1.0, pure_water), mix(near, far, st.y), elevation, 1.0), tile_depth(input));
}

// VERA-only, experimental model art (`Model=`, docs/en/picture-model-art.md):
// one mesh primitive of a declared model, drawn into the frame's model page
// (render::model_draw). The page is an RGBA source page of the sprite atlas
// with a palette-index plane, which the SHP blitters read as picture pages:
// index 1 for a lit pixel, 240 for one light leaves alone, 0 for a hole.

struct Draw {
    // Model space to the page's clip space: the part's voxel draw matrix,
    // the model's scale and axes, and the image's place on the page.
    clip: mat4x4<f32>,
    // Model space to the voxel camera's space, anchor-relative: the space the
    // normals are in, for a normal map's tangent frame.
    to_camera: mat4x4<f32>,
    // Model space to the voxel camera's space for normals (inverse transpose).
    normal0: vec4<f32>,
    normal1: vec4<f32>,
    normal2: vec4<f32>,
    base_color: vec4<f32>,
    // rgb: the emissive factor.
    emissive: vec4<f32>,
    // xyz: the voxel world light in the camera's space; w: the Mask cutoff.
    light: vec4<f32>,
    // x: 1 when `normal_texture` is a normal map; y: 1 for the diffuse
    // light of a projectile or debris piece (0x00753C80), 0 for a unit's;
    // z: alpha mode (0 opaque, 1 mask, 2 blend); w: 1 when `ramp` is the
    // owner's house colour.
    flags: vec4<u32>,
    // The owner's ramp, palette indices 16..31, linear colour.
    ramp: array<vec4<f32>, 16>,
    // xyz: the voxel draw's own +Z in the camera's space, the viewer of the
    // voxel light's Schlick term (render::vxl_normals::blinn_phong_pages
    // lights in the draw's model space, viewer +Z there).
    // w selects voxel (0), building (1) or SHP unit (2) lighting.
    view: vec4<f32>,
    // The VPL's brightness per light page 0..31, four to a vector: how much
    // each page scales a palette colour's bytes (page 8 is about 1).
    pages: array<vec4<f32>, 8>,
}

@group(0) @binding(0) var<uniform> draw: Draw;
@group(1) @binding(0) var base_texture: texture_2d<f32>;
@group(1) @binding(1) var emissive_texture: texture_2d<f32>;
@group(1) @binding(2) var mask_texture: texture_2d<f32>;
@group(1) @binding(3) var model_sampler: sampler;
// A tangent-space normal map (glTF convention, +Y up), linear.
@group(1) @binding(4) var normal_texture: texture_2d<f32>;

struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) color: vec4<f32>,
}

struct VertexOut {
    @builtin(position) clip: vec4<f32>,
    @location(0) normal: vec3<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) camera: vec3<f32>,
}

@vertex
fn vs_main(vertex: VertexIn) -> VertexOut {
    var out: VertexOut;
    out.clip = draw.clip * vec4<f32>(vertex.position, 1.0);
    let normal = mat3x3<f32>(draw.normal0.xyz, draw.normal1.xyz, draw.normal2.xyz);
    out.normal = normal * vertex.normal;
    out.uv = vertex.uv;
    out.color = vertex.color;
    out.camera = (draw.to_camera * vec4<f32>(vertex.position, 1.0)).xyz;
    return out;
}

struct FragmentOut {
    @location(0) color: vec4<f32>,
    @location(1) index: u32,
    @location(2) surface: u32,
}

// `n` bent by the tangent-space normal `t` in the cotangent frame the screen
// derivatives of position (`dp1`, `dp2`) and UV (`duv1`, `duv2`) give, so no
// tangent attribute is needed. The frame's second axis runs along +V, and a
// glTF normal map's +Y runs along -V: its y is turned.
fn bent_normal(n: vec3<f32>, t: vec3<f32>, dp1: vec3<f32>, dp2: vec3<f32>, duv1: vec2<f32>, duv2: vec2<f32>) -> vec3<f32> {
    let dp2_perp = cross(dp2, n);
    let dp1_perp = cross(n, dp1);
    let tangent = dp2_perp * duv1.x + dp1_perp * duv2.x;
    let bitangent = dp2_perp * duv1.y + dp1_perp * duv2.y;
    let size = max(dot(tangent, tangent), dot(bitangent, bitangent));
    if size <= 0.0 {
        return n;
    }
    let scale = inverseSqrt(size);
    let bent = mat3x3<f32>(tangent * scale, bitangent * scale, n) * vec3<f32>(t.x, -t.y, t.z);
    let length_bent = length(bent);
    return select(n, bent / length_bent, length_bent > 1e-6);
}

// A linear channel as an sRGB byte value, 0..255.
fn srgb_byte(linear: f32) -> f32 {
    let c = clamp(linear, 0.0, 1.0);
    let encoded = select(1.055 * pow(c, 1.0 / 2.4) - 0.055, c * 12.92, c <= 0.0031308);
    return encoded * 255.0;
}

fn srgb_encode(linear: vec3<f32>) -> vec3<f32> {
    let c = clamp(linear, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - 0.055, c * 12.92, c <= vec3<f32>(0.0031308));
}

fn srgb_decode(encoded: vec3<f32>) -> vec3<f32> {
    let c = clamp(encoded, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(pow((c + 0.055) / 1.055, vec3<f32>(2.4)), c / 12.92, c <= vec3<f32>(0.04045));
}

// The VPL brightness of light page `page` (0..31).
fn vpl_page(page: u32) -> f32 {
    return draw.pages[page / 4u][page % 4u];
}

// Same camera-space octahedral grid as vxl_raster::pack_surface_normal.
fn pack_surface(n: vec3f) -> u32 {
    let length1 = dot(abs(n), vec3f(1.));
    if length1 < 1e-8 { return 0u; }
    var p = n.xy / length1;
    if n.z < 0. {
        p = (1. - abs(p.yx)) * select(vec2f(-1.), vec2f(1.), p >= vec2f(0.));
    }
    let code = vec2u(floor((p + 1.) * 7. + .5));
    return 1u + code.x + 15u * code.y;
}

@fragment
fn fs_main(in: VertexOut) -> FragmentOut {
    // Derivatives before any branch, in uniform control flow.
    let dp1 = dpdx(in.camera);
    let dp2 = dpdy(in.camera);
    let duv1 = dpdx(in.uv);
    let duv2 = dpdy(in.uv);
    // Textures carry mipmaps (model_draw.rs `rgba_texture`), sampled at the
    // level the screen derivatives pick, so a texture shrunk to a few page
    // pixels averages instead of breaking into noise. The samples stay in
    // uniform control flow, before the branches below.
    let normal_sample = textureSample(normal_texture, model_sampler, in.uv).xyz * 2.0 - vec3<f32>(1.0);
    let base = draw.base_color * in.color * textureSample(base_texture, model_sampler, in.uv);
    let mask = textureSample(mask_texture, model_sampler, in.uv);
    let emissive = textureSample(emissive_texture, model_sampler, in.uv).rgb * draw.emissive.rgb;
    // A pixel at least half covered is drawn, as a picture's is; Mask uses
    // its own cutoff.
    let cutoff = select(0.5, draw.light.w, draw.flags.z == 1u);
    if draw.flags.z != 0u && base.a < cutoff {
        discard;
    }
    var color = base.rgb;
    // Independent mask channels: yellow takes the house ramp and skips lighting.
    let remap = mask.r >= 0.5 && draw.flags.w != 0u;
    var lit = mask.g < 0.5;
    if remap {
        // House colour by brightness, as render::picture_atlas takes it:
        // the largest channel picks the ramp step, 255 the lightest, every
        // 17 levels darker one step down.
        let brightness = srgb_byte(max(max(color.r, color.g), color.b));
        let step = min(u32((255.0 - brightness) / 17.0), 15u);
        color = draw.ramp[step].rgb;
    }
    // Fixed material emission must not overwrite a remapped lamp.
    if (lit || !remap) && max(max(emissive.r, emissive.g), emissive.b) >= 0.5 {
        color = emissive;
        lit = false;
    }
    var out: FragmentOut;
    if lit {
        // The voxel light (render::vxl_normals::blinn_phong_pages): the page
        // is 16 times diffuse plus the Schlick term of the halfway vector to
        // the viewer at strength 3, the viewer being the draw's own +Z. A
        // projectile or debris piece takes the diffuse term alone
        // (render::vxl_normals::diffuse_pages, 0x00758670: page
        // 16 * dot(n, l), 0 where the dot is negative). The page then lights
        // the colour as the VPL lights a palette colour: by that page's
        // brightness, on the colour's encoded bytes, where page 0 still
        // keeps about half of it and page 8 all of it. Neither quantises to
        // whole pages: a model's normals are not the 244 table normals.
        let size = max(length(in.normal), 1e-6);
        var n = in.normal / size;
        if draw.flags.x != 0u {
            n = bent_normal(n, normal_sample, dp1, dp2, duv1, duv2);
        }
        let l = draw.light.xyz;
        let diffuse = max(dot(n, l), 0.0);
        let half_vector = normalize(l + draw.view.xyz);
        let h = dot(half_vector, n);
        let specular = select(max(h / (3.0 - 2.0 * h), 0.0), 0.0, draw.flags.y != 0u);
        let page = clamp((diffuse + specular) * 16.0, 0.0, 31.0);
        let low = u32(floor(page));
        let brightness = mix(vpl_page(low), vpl_page(min(low + 1u, 31u)), page - f32(low));
        if draw.view.w > 1.5 {
            // Work in display space, like the hand-picked ramps in unit palettes.
            // A broad sky and a left key keep roofs legible on small sprites.
            let sky = dot(n, vec3f(0.0, 0.8660254, 0.5));
            let key = dot(n, normalize(vec3f(-0.74, 0.62, 0.48)));
            let lit_side = smoothstep(-0.40, 0.95, key);
            let slope = round((0.60 + 0.26 * sky + 0.37 * lit_side) * 12.0) / 12.0;
            let base_rgb = srgb_encode(color);
            let glint = smoothstep(0.90, 0.998, dot(n, normalize(vec3f(-0.47,0.42,0.81))));
            let chroma = max(base_rgb.r, max(base_rgb.g, base_rgb.b)) - min(base_rgb.r, min(base_rgb.g, base_rgb.b));
            let metal = (1.0 - smoothstep(0.12, 0.32, chroma)) * smoothstep(0.13, 0.49, base_rgb.g);
            let paint = base_rgb * slope + vec3f(0.14 * glint * metal);
            color = srgb_decode(select(paint, base_rgb * (0.61 + 0.42 * lit_side + 0.14 * sky), remap));
        } else if draw.view.w > 0.5 {
            // Building sprites have a fixed upper-left key, broad, stepped
            // planes and a short reflected highlight on exposed metal.
            let light = normalize(vec3f(-0.60, 0.72, 0.55));
            let front = dot(n,light);
            let top = dot(n,normalize(vec3f(0.0,0.866,0.5)));
            let broad = smoothstep(-0.16,0.91,front);
            let light_step = round(broad * 6.0) / 6.0;
            let key = 0.55 + 0.87 * light_step + 0.10 * top;
            let halfway = normalize(light + vec3f(0.0,0.0,1.0));
            let shine = smoothstep(0.93,0.995,dot(n,halfway));
            let base_rgb = srgb_encode(color);
            if remap {
                // Light the remap ramp without turning its lit end white.
                color = srgb_decode(base_rgb * (0.94 + 0.18 * broad));
            } else {
                let val = dot(base_rgb,vec3f(0.27,0.62,0.11));
                let metal = smoothstep(0.25,0.55,val);
                let tone = clamp(val * key + shine * 0.14 * metal, 0.0, 1.0);
                let mid = smoothstep(0.12,0.38,tone) * (1.0 - smoothstep(0.77,0.98,tone));
                let neutral = 1.0 - smoothstep(0.09,0.25,max(base_rgb.r,max(base_rgb.g,base_rgb.b))-min(base_rgb.r,min(base_rgb.g,base_rgb.b)));
                let steel = vec3f(tone) + vec3f(0.0,0.004,0.075) * mid;
                color = srgb_decode(mix(base_rgb * key,steel,neutral));
            }
        } else {
            color = srgb_decode(srgb_encode(color) * brightness);
        }
        out.index = 1u;
        out.surface = pack_surface(n);
    } else {
        out.index = 240u;
        out.surface = 255u;
    }
    out.color = vec4<f32>(color, 1.0);
    return out;
}

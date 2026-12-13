// @oreo {"color":true,"elevation":true,"water":true,"speed":"speed","parameters":[{"id":"ambient","en":"Ambient brightness","zh":"环境光亮度","range":[0,1.5],"default":0.52,"step":0.01},{"id":"strength","en":"Moonlight strength","zh":"月光强度","range":[0,2],"default":0.95,"step":0.01},{"id":"coverage","en":"Patch coverage","zh":"光斑覆盖率","range":[0,1],"default":0.49,"step":0.01},{"id":"scale","en":"Patch size","zh":"光斑大小","range":[0.4,2.5],"default":1,"step":0.05},{"id":"softness","en":"Edge softness","zh":"光斑柔和度","range":[0,1],"default":0.24,"step":0.01},{"id":"speed","en":"Patch drift","zh":"光斑漂移速度","range":[0,3],"default":0.12,"step":0.01}]}

fn moon_hash(cell: vec2i, salt: u32) -> f32 {
    let bits = bitcast<vec2u>(cell);
    var seed = bits.x * 1597334677u ^ bits.y * 3812015801u ^ salt;
    seed = (seed ^ (seed >> 16u)) * 2146121005u;
    seed = (seed ^ (seed >> 15u)) * 2221713035u;
    return f32((seed ^ (seed >> 16u)) >> 8u) / 16777215.0;
}

fn moon_noise(point: vec2f, salt: u32) -> f32 {
    let cell = vec2i(floor(point));
    let weight = smoothstep(vec2f(0.0), vec2f(1.0), fract(point));
    let a = mix(moon_hash(cell, salt), moon_hash(cell + vec2i(1, 0), salt), weight.x);
    let b = mix(moon_hash(cell + vec2i(0, 1), salt), moon_hash(cell + vec2i(1, 1), salt), weight.x);
    return mix(a, b, weight.y);
}

fn moon_patches(world: vec2f, time: f32, scale: f32, coverage: f32, softness: f32) -> f32 {
    let point = (world - vec2f(21.0, -7.0) * time) / (vec2f(124.0, 91.0) * scale);
    // Two uneven scales and a slight warp break up regular grid-shaped pools.
    let fine = moon_noise(point * 2.10 + vec2f(2.7, 8.3), 137u);
    let broad = moon_noise(point + vec2f(0.47, -0.31) * (fine - 0.5), 53u);
    let pattern = mix(broad, fine, 0.27);
    let threshold = mix(0.91, 0.30, coverage);
    let edge = mix(0.018, 0.23, softness);
    return smoothstep(threshold - edge, threshold + edge, pattern) * smoothstep(0.0, 0.12, coverage);
}

@fragment
fn main(input: VeraPixel) -> @location(0) vec4f {
    let pixel = input.position.xy;
    let scene = vera_sample_color(pixel);
    let ambient = input.args.x;
    let strength = input.args.y;
    let coverage = input.args.z;
    if ambient == 1.0 && (strength == 0.0 || coverage == 0.0) { return scene; }
    if !vera_terrain_at(pixel).covered { return scene; }

    let world = vera_world_at(pixel);
    let visibility = vera_visibility(world);
    if visibility == 0.0 { return scene; }

    var lit = scene.rgb * ambient;
    if strength > 0.0 && coverage > 0.0 {
        let patch_amount = moon_patches(world, input.params.z, input.args.w, coverage, input.params.x);
        let surface = select(1.0, 0.38, vera_is_water(world));
        let moonlight = vera_filter_color(vec3f(0.41, 0.68, 1.0));
        // Light modulates the terrain detail and adds a small cool lift.
        lit += (scene.rgb * 0.87 + vec3f(0.045)) * moonlight * (strength * patch_amount * surface);
    }
    let color = clamp(lit, vec3f(0.0), vec3f(1.0));
    return vec4f(mix(scene.rgb, color, visibility), scene.a);
}

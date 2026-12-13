// @oreo {"color":true,"elevation":true,"water":true,"speed":"speed","parameters":[{"id":"intensity","en":"Storm intensity","zh":"沙尘强度","range":[0,2],"default":1,"step":0.01},{"id":"speed","en":"Wind speed","zh":"风速","range":[0,3],"default":0.85,"step":0.01},{"id":"direction","en":"Wind direction","zh":"风向","range":[-180,180],"default":12,"step":1,"unit":"degrees"},{"id":"veil","en":"Haze density","zh":"沙幕浓度","range":[0,1],"default":0.62,"step":0.01},{"id":"grains","en":"Blowing sand","zh":"扬尘颗粒","range":[0,2],"default":0.85,"step":0.01},{"id":"gusts","en":"Gust variation","zh":"阵风起伏","range":[0,1],"default":0.75,"step":0.01},{"id":"scale","en":"Haze scale","zh":"沙幕尺度","range":[0.4,2.5],"default":1,"step":0.05}]}

fn dust_hash(cell: vec2i, salt: u32) -> u32 {
    let bits = bitcast<vec2u>(cell);
    var seed = bits.x * 1597334677u ^ bits.y * 3812015801u ^ salt;
    seed = (seed ^ (seed >> 16u)) * 2146121005u;
    seed = (seed ^ (seed >> 15u)) * 2221713035u;
    return seed ^ (seed >> 16u);
}

fn dust_random(seed: u32) -> f32 {
    return f32(seed >> 8u) / 16777215.0;
}

fn dust_noise(point: vec2f, salt: u32) -> f32 {
    let cell = vec2i(floor(point));
    let weight = smoothstep(vec2f(0.0), vec2f(1.0), fract(point));
    let top = mix(dust_random(dust_hash(cell, salt)), dust_random(dust_hash(cell + vec2i(1, 0), salt)), weight.x);
    let bottom = mix(dust_random(dust_hash(cell + vec2i(0, 1), salt)), dust_random(dust_hash(cell + vec2i(1, 1), salt)), weight.x);
    return mix(top, bottom, weight.y);
}

fn dust_streaks(point: vec2f, cell_size: vec2f, grains: f32, salt: u32) -> f32 {
    let grid = point / cell_size;
    let seed = dust_hash(vec2i(floor(grid)), salt);
    let roll = dust_random(seed);
    let presence = smoothstep(roll, roll + 0.08, grains);
    if presence == 0.0 { return 0.0; }

    // Leave space around each streak so it trails off before the cell edge.
    let random = vec2f(f32(seed & 255u), f32((seed >> 8u) & 255u)) / 255.0;
    let center = mix(vec2f(0.30), vec2f(0.70), random);
    let offset = (fract(grid) - center) * cell_size;
    let trail = cell_size.x * mix(0.13, 0.26, random.x);
    let core = (1.0 - smoothstep(0.12, 1.20, abs(offset.y)))
        * smoothstep(-trail, -0.08 * trail, offset.x)
        * (1.0 - smoothstep(0.04 * trail, 0.37 * trail, offset.x));
    return core * presence * mix(0.45, 1.0, random.y);
}

@fragment
fn main(input: VeraPixel) -> @location(0) vec4f {
    let pixel = input.position.xy;
    let scene = vera_sample_color(pixel);
    let intensity = input.args.x;
    let haze = input.args.w;
    let grains = input.params.x;
    if intensity == 0.0 || (haze == 0.0 && grains == 0.0) { return scene; }
    if !vera_terrain_at(pixel).covered { return scene; }

    let world = vera_world_at(pixel);
    let visibility = vera_visibility(world);
    if visibility == 0.0 { return scene; }

    let angle = radians(input.args.z);
    let wind = vec2f(cos(angle), sin(angle));
    let point = vec2f(dot(world, wind), dot(world, vec2f(-wind.y, wind.x)));
    let time = input.params.z;
    let scale = frame.extra_arg;

    // Two wind-driven haze layers move at different speeds, breaking the
    // broad sand front into rolling patches and narrow ribbons of dust.
    let front = (point - vec2f(83.0, 4.5) * time) / (vec2f(312.0, 122.0) * scale);
    let eddies = dust_noise((point - vec2f(131.0, -12.0) * time) / (vec2f(112.0, 64.0) * scale), 17u);
    let broad = dust_noise(front + vec2f(0.0, 0.54 * eddies), 53u);
    let band = smoothstep(0.23, 0.78, 0.77 * broad + 0.23 * eddies);
    let gust = mix(0.53, band, input.params.y);

    let wet = vera_is_water(world);
    let ground = select(1.0, 0.18, wet);
    let ribbons = dust_noise((point - vec2f(158.0, -5.0) * time) / (vec2f(191.0, 29.0) * scale), 91u);
    let lifted_dust = ground * gust * smoothstep(0.33, 0.82, ribbons);
    let optical_depth = haze * intensity * (0.16 + 1.17 * gust + 0.60 * lifted_dust);
    let amount = 1.0 - exp(-optical_depth);
    let sand = mix(vec3f(0.39, 0.225, 0.105), vec3f(0.64, 0.42, 0.205), 0.27 + 0.48 * eddies);
    let clouded = mix(scene.rgb, vera_filter_color(sand), amount);

    let small = dust_streaks(point - vec2f(242.0, 0.0) * time, vec2f(54.0, 20.0), 0.44 * grains, 113u);
    let near = dust_streaks(point - vec2f(402.0, -7.0) * time, vec2f(91.0, 34.0), 0.30 * grains, 211u);
    let spray = min(0.68, intensity * (0.43 + 0.57 * gust) * (0.30 * ground * small + 0.49 * near));
    let color = mix(clouded, vera_filter_color(vec3f(0.87, 0.62, 0.34)), spray);
    return vec4f(mix(scene.rgb, color, visibility), scene.a);
}

// @oreo {"color":true,"speed":"speed","parameters":[{"id":"density","en":"Petal density","zh":"花瓣密度","range":[0,2],"default":1,"step":0.01},{"id":"speed","en":"Fall speed","zh":"飘落速度","range":[0,3],"default":0.8,"step":0.01},{"id":"direction","en":"Fall direction","zh":"飘落方向","range":[-180,180],"default":16,"step":1,"unit":"degrees"},{"id":"size","en":"Petal size","zh":"花瓣大小","range":[0.45,1.8],"default":1,"step":0.05},{"id":"flutter","en":"Petal flutter","zh":"花瓣翻转","range":[0,2],"default":1,"step":0.01},{"id":"opacity","en":"Petal opacity","zh":"花瓣不透明度","range":[0,1],"default":0.88,"step":0.01}]}

fn blossom_hash(seed: u32) -> u32 {
    let first = (seed ^ (seed >> 16u)) * 2146121005u;
    let second = (first ^ (first >> 15u)) * 2221713035u;
    return second ^ (second >> 16u);
}

fn blossom_pair(seed: u32) -> vec2f {
    return vec2f(f32(seed & 65535u), f32(seed >> 16u)) / 65535.0;
}

fn blossom_layer(
    world: vec2f, direction: vec2f, time: f32, input: VeraPixel,
    cell_size: f32, velocity: f32, petal_radius: f32, coverage: f32, opacity: f32, salt: u32,
) -> vec4f {
    let grid = (world - direction * (time * velocity)) / cell_size;
    let cell = bitcast<vec2u>(vec2i(floor(grid)));
    let seed = blossom_hash(cell.x * 1597334677u ^ cell.y * 3812015801u ^ salt);
    let random = blossom_pair(seed);
    let shape = blossom_pair(blossom_hash(seed ^ 37337u));
    let presence = smoothstep(random.x, random.x + 0.055, input.args.x * coverage);
    if presence == 0.0 { return vec4f(0.0); }

    let flutter = input.params.x;
    let phase = time * mix(2.1, 4.5, shape.y) * flutter + random.y * 6.2831853;
    let across = vec2f(direction.y, -direction.x);
    // Keep each petal and its sway inside its cell even at maximum size.
    let sway = across * (sin(phase * 0.84) * cell_size * 0.054 * flutter)
        + direction * (sin(phase * 1.13) * cell_size * 0.022 * flutter);
    let center = mix(vec2f(0.34), vec2f(0.66), blossom_pair(blossom_hash(seed ^ 8191u)));
    let radius = petal_radius * input.args.w * mix(0.76, 1.16, shape.x);
    let delta = (fract(grid) - center) * cell_size - sway;
    if dot(delta, delta) > (radius + 1.0) * (radius + 1.0) { return vec4f(0.0); }

    let tilt = 6.2831853 * shape.x + sin(phase) * flutter * 0.73;
    let axis = vec2f(cos(tilt), sin(tilt));
    let face = cos(phase * 1.19 + shape.x * 6.2831853);
    let width = mix(0.19, 1.0, abs(face));
    let p = vec2f(dot(delta, axis) / width, dot(delta, vec2f(-axis.y, axis.x))) / radius;

    // The shoulder widens toward the crown. A small cut at the crown
    // gives the face-on silhouette the characteristic split petal tip.
    let shoulder = mix(0.40, 0.89, smoothstep(-0.42, 0.88, -p.y));
    let body = length(vec2f((p.x - 0.08 * (1.0 - p.y * p.y)) / shoulder, p.y)) - 1.0;
    let notch = length((p - vec2f(0.05, -1.035)) * vec2f(1.0, 0.92)) - 0.23;
    let distance = max(body, -notch);
    let edge = clamp(0.48 / (max(width, 0.35) * radius * frame.camera.z), 0.03, 0.66);
    let mask = 1.0 - smoothstep(-edge, edge, distance);
    if mask == 0.0 { return vec4f(0.0); }

    let tip = 1.0 - smoothstep(-0.85, 0.76, p.y);
    let rose = mix(vec3f(0.71, 0.14, 0.29), vec3f(1.0, 0.64, 0.77), tip);
    let underside = mix(vec3f(0.66, 0.11, 0.24), vec3f(0.98, 0.38, 0.56), tip);
    let shade = mix(underside, rose, smoothstep(-0.16, 0.31, face));
    let rim = (1.0 - smoothstep(0.0, 0.18, abs(p.x + p.y * 0.19))) * tip * max(face, 0.0);
    let color = vera_filter_color(mix(shade, vec3f(1.0, 0.86, 0.89), 0.24 * rim));
    let alpha = mask * opacity * presence * mix(0.63, 1.0, abs(face));
    return vec4f(color * alpha, alpha);
}

@fragment
fn main(input: VeraPixel) -> @location(0) vec4f {
    let pixel = input.position.xy;
    let scene = vera_sample_color(pixel);
    if input.args.x == 0.0 || input.params.y == 0.0 { return scene; }
    let world = vera_world_at(pixel);
    let visibility = vera_visibility(world);
    if visibility == 0.0 { return scene; }

    let angle = radians(input.args.z);
    let direction = vec2f(sin(angle), cos(angle));
    let time = input.params.z;
    let opacity = input.params.y * visibility;
    let distant = blossom_layer(world, direction, time, input, 43.0, 32.0, 2.05, 0.32, 0.48 * opacity, 53u);
    let middle = blossom_layer(world, direction, time, input, 67.0, 54.0, 3.55, 0.56, 0.79 * opacity, 137u);
    let near = blossom_layer(world, direction, time, input, 101.0, 82.0, 5.45, 0.79, opacity, 311u);
    let under = scene.rgb * (1.0 - distant.a) + distant.rgb;
    let layer = under * (1.0 - middle.a) + middle.rgb;
    return vec4f(layer * (1.0 - near.a) + near.rgb, scene.a);
}

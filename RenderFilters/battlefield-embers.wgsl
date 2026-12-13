// @oreo {"color":true,"speed":"speed","parameters":[{"id":"density","en":"Ember density","zh":"余烬密度","range":[0,2],"default":1.15,"step":0.01},{"id":"speed","en":"Animation speed","zh":"动画速度","range":[0,3],"default":1,"step":0.01},{"id":"size","en":"Ember size","zh":"余烬大小","range":[0.4,1.8],"default":1.25,"step":0.05},{"id":"brightness","en":"Ember brightness","zh":"余烬亮度","range":[0,2],"default":1,"step":0.01},{"id":"sway","en":"Path curvature","zh":"轨迹弯曲幅度","range":[0,2],"default":1,"step":0.01},{"id":"lifetime","en":"Particle lifetime","zh":"粒子寿命","range":[0.35,2.25],"default":0.95,"step":0.05,"unit":"seconds"},{"id":"sparks","en":"Fine sparks","zh":"细小火星","range":[0,1],"default":0.75,"step":0.01}]}

fn ember_hash(seed: u32) -> u32 {
    let first = (seed ^ (seed >> 16u)) * 2146121005u;
    let second = (first ^ (first >> 15u)) * 2221713035u;
    return second ^ (second >> 16u);
}

fn ember_pair(seed: u32) -> vec2f {
    return vec2f(f32(seed & 65535u), f32(seed >> 16u)) / 65535.0;
}

fn ember_heat(age: f32) -> vec3f {
    let gold = vec3f(1.0, 0.57, 0.112);
    let orange = vec3f(1.0, 0.14, 0.009);
    let red = vec3f(0.38, 0.014, 0.003);
    return mix(mix(gold, orange, smoothstep(0.10, 0.51, age)), red, smoothstep(0.49, 0.97, age));
}

const EMBER_CELL = vec2f(133.0, 115.0);

fn ember_sample(world: vec2f, cell: vec2f, input: VeraPixel, fine: bool) -> vec4f {
    let origin = cell * EMBER_CELL;
    let local = world - origin;
    // Particles cross cell edges. Reject cells whose maximum path and halo
    // cannot reach this pixel before evaluating their random seed or shape.
    if any(local < vec2f(-88.0, -96.0)) || any(local > EMBER_CELL + vec2f(88.0, 32.0)) {
        return vec4f(0.0);
    }
    let bits = bitcast<vec2u>(vec2i(cell));
    let key = ember_hash(bits.x * 1597334677u ^ bits.y * 3812015801u ^ select(7057u, 197357u, fine));
    let timing = ember_pair(key);
    let period = input.params.y * mix(0.80, 1.28, timing.x);
    let cycle = input.params.z / period + timing.y;
    let age = fract(cycle);
    let life = smoothstep(0.02, 0.14, age) * (1.0 - smoothstep(0.53, 0.98, age));
    if life == 0.0 { return vec4f(0.0); }

    // A zero-opacity particle gets a new position and trajectory for its
    // next lifetime, independently of the neighbouring cells.
    let seed = ember_hash(key ^ (u32(floor(cycle)) * 747796405u));
    let form = ember_pair(ember_hash(seed ^ 20983u));
    let amount = input.args.x * select(0.55, 0.51 * frame.extra_arg, fine);
    let presence = smoothstep(form.x, form.x + 0.10, amount);
    if presence == 0.0 { return vec4f(0.0); }

    let start = ember_pair(ember_hash(seed ^ 11317u)) * EMBER_CELL;
    let path = ember_pair(ember_hash(seed ^ 41513u));
    let bend_sign = select(-1.0, 1.0, path.x > 0.5);
    let control_a = bend_sign * mix(10.0, 24.0, path.y);
    let control_b = -bend_sign * mix(12.0, 28.0, form.y);
    let drift = mix(-21.0, 21.0, path.x);
    let rise = select(mix(28.0, 63.0, form.y), mix(24.0, 46.0, form.y), fine);
    let remain = 1.0 - age;
    let curve = 3.0 * remain * remain * age * control_a
        + 3.0 * remain * age * age * control_b + age * age * age * drift;
    let dx = 3.0 * remain * remain * control_a + 6.0 * remain * age * (control_b - control_a)
        + 3.0 * age * age * (drift - control_b);
    let sway = input.params.x;
    let center = start + vec2f(sway * curve, -age * rise);
    let size = input.args.z * select(1.0, 0.58, fine);
    let half_length = size * mix(2.1, 5.9, form.y) * mix(1.09, 0.73, age);
    let half_width = size * mix(0.59, 0.93, timing.x) * mix(1.0, 0.78, age);
    let edge = 0.56 / frame.camera.z;
    let halo_width = 1.05 + 0.55 * edge;
    let relative = local - center;
    let reach = half_length + half_width + max(edge, halo_width);
    if dot(relative, relative) > reach * reach { return vec4f(0.0); }

    let tangent = normalize(vec2f(sway * dx, -rise));
    // Distance to a finite segment keeps the stroke solid from end to end.
    // The thin, screen-pixel-sized edge keeps diagonal streaks smooth.
    let along = dot(relative, tangent);
    let distance = length(relative - tangent * clamp(along, -half_length, half_length));
    let core = 1.0 - smoothstep(half_width - edge, half_width + edge, distance);
    let halo = 1.0 - smoothstep(half_width, half_width + halo_width, distance);
    let heat = ember_heat(age);
    let hot_head = mix(0.76, 1.0, smoothstep(-half_length, half_length, along));
    let light = mix(heat, vec3f(1.0, 0.87, 0.64), hot_head * (1.0 - smoothstep(0.13, 0.49, age)));
    let opacity = presence * life * select(1.0, 0.88 * frame.extra_arg, fine);
    let bloom = 0.14 * halo;
    return vec4f(light * core + heat * bloom, core + bloom) * opacity;
}

@fragment
fn main(input: VeraPixel) -> @location(0) vec4f {
    let pixel = input.position.xy;
    let scene = vera_sample_color(pixel);
    let brightness = input.args.w;
    if input.args.x == 0.0 || brightness == 0.0 { return scene; }

    let world = vera_world_at(pixel);
    let visibility = vera_visibility(world);
    if visibility == 0.0 { return scene; }

    let cell = floor(world / EMBER_CELL);
    var light = vec4f(0.0);
    for (var y = -1; y <= 1; y += 1) {
        for (var x = -1; x <= 1; x += 1) {
            let neighbour = cell + vec2f(f32(x), f32(y));
            light += ember_sample(world, neighbour, input, false);
            if frame.extra_arg > 0.0 {
                light += ember_sample(world, neighbour, input, true);
            }
        }
    }
    if light.a == 0.0 { return scene; }
    let color = vera_filter_color(light.rgb / max(light.a, 0.001));
    let alpha = (1.0 - exp(-2.5 * light.a * brightness)) * visibility;
    return vec4f(mix(scene.rgb, color, alpha), scene.a);
}

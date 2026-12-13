// Resolve the double-density colour and integer light planes together.
// Slots have one empty atlas pixel (two samples) between them. The filter
// visits at most one sample outside the slot. Never blend palette indices.
@group(0) @binding(0) var color_plane: texture_2d<f32>;
@group(0) @binding(1) var light_plane: texture_2d<u32>;
@group(0) @binding(2) var normal_plane: texture_2d<u32>;
@group(0) @binding(3) var depth_plane: texture_depth_2d;

struct Screen {
    @builtin(position) pos: vec4f,
    @location(0) @interpolate(flat) mode: u32,
}

@vertex
fn vs_main(@builtin(vertex_index) i: u32, @builtin(instance_index) mode: u32) -> Screen {
    let xy = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return Screen(vec4f(xy * 2.0 - 1.0, 0.0, 1.0), mode);
}

struct Resolved {
    @location(0) color: vec4f,
    @location(1) light: u32,
    @location(2) surface: u32,
}

@fragment
fn fs_main(in: Screen) -> Resolved {
    let origin = vec2i(in.pos.xy) * 2;
    let dims = vec2i(textureDimensions(light_plane));
    // Keep shadows binary. For lit models the outer taps vary by style.
    let unit = in.mode == 4u;
    let sprite = in.mode == 3u || unit;
    let filtering = select(0.18, 0.64, in.mode == 2u);
    let shoulder = select(select(filtering, 0.47, sprite), 0.0, in.mode == 0u);
    // A narrow kernel keeps one-pixel seams. Inspect its outer ring for
    // discontinuities even when that ring contributes little to colour.
    let radius = select(shoulder, 0.018, unit);
    let kernel = vec4f(radius, 1.0, 1.0, radius);
    var sum = vec3f(0.0);
    var cover = 0.0;
    var unlit = 0.0;
    var core = 0u;
    // The octahedral code is categorical. Take the strongest lit sample
    // (prefer the central 2x2), never blend bytes or borrow an unlit normal.
    var normal = 0u;
    var normal_weight = 0.0;
    var mean_z = 0.0;
    var near_z = 1.0;
    var samples = 0.0;
    var normal_sum = vec2f(0.0);
    var normal_sq = 0.0;
    var lit_samples = 0.0;
    var local_mean = vec3f(0.0);
    for (var y = 0; y < 4; y++) {
        for (var x = 0; x < 4; x++) {
            let p = origin + vec2i(x-1, y-1);
            if any(p < vec2i(0)) || any(p >= dims) { continue; }
            let idx = textureLoad(light_plane, p, 0).r;
            if idx == 0u { continue; }
            let w = kernel[x] * kernel[y];
            if idx == 1u && (unit || w > normal_weight) {
                let code = textureLoad(normal_plane, p, 0).r;
                if unit && code > 0u && code <= 225u {
                    // Variance in the 15x15 octahedral grid marks creases.
                    // Keep the normal used for world lighting categorical.
                    let a = code - 1u;
                    let q = vec2f(f32(a % 15u), f32(a / 15u));
                    normal_sum += q;
                    normal_sq += dot(q, q);
                    lit_samples += 1.0;
                }
                if w > normal_weight && code != 0u {
                    normal = code;
                    normal_weight = w;
                }
            }
            if x > 0 && x < 3 && y > 0 && y < 3 { core++; }
            if sprite {
                let z = textureLoad(depth_plane, p, 0);
                mean_z += z * w;
                near_z = min(near_z,z);
            }
            let c = textureLoad(color_plane, p, 0).rgb;
            // Average near perceptual space to keep small specular glints local.
            let encoded = sqrt(c);
            if unit {
                local_mean += encoded;
                samples += 1.0;
            }
            sum += encoded * w;
            cover += w;
            unlit += select(0.0, w, idx == 240u);
        }
    }
    if core < 2u { return Resolved(vec4f(0.0), 0u, 0u); }
    var rgb = sum / cover;
    if sprite && unlit * 2.0 < cover {
        // Thin contact shadows at overlaps. Only shade occupied texels, so
        // openings and the space between adjacent sprites stay transparent.
        let gap = max(0.0, mean_z / cover - near_z) * 4096.0;
        let lum = dot(rgb,vec3f(0.27,0.62,0.11));
        let chroma = max(rgb.r,max(rgb.g,rgb.b))-min(rgb.r,min(rgb.g,rgb.b));
        let paint = smoothstep(0.09,0.25,chroma);
        if unit {
            // Ink only the covered side of a silhouette or an overlap.
            // Keep colour ratios for house paint; skip light sources.
            let count = max(lit_samples, 1.0);
            let avg_n = normal_sum / count;
            let crease = smoothstep(2.0, 8.0, normal_sq / count - dot(avg_n, avg_n));
            let silhouette = 1.0 - smoothstep(8.0, 16.0, samples);
            let overlap = smoothstep(1.4, 5.0, gap);
            let edge = max(0.68 * silhouette, max(0.50 * overlap, 0.23 * crease));
            let surround = dot(local_mean/samples, vec3f(0.27,0.62,0.11));
            let detail = clamp(1.15 * (lum - surround), -0.18, 0.18);
            let shade = 1.0 - edge * (1.0 - 0.30 * paint);
            let tone = max(0.0, (lum + detail) * shade);
            let ramp = round(tone * 29.0) / 29.0;
            let value = mix(mix(ramp, tone, paint), lum, unlit / cover);
            rgb *= value / max(0.0001, lum);
        } else {
            let recess = smoothstep(1.4, 7.5, gap);
            let coverage = cover / (4.0 * (1.0 + shoulder) * (1.0 + shoulder));
            let rim = 1.0 - smoothstep(0.47,1.0,coverage);
            let shade = (1.0 - 0.22 * recess - 0.39 * rim) * (1.0 - 0.11 * (1.0 - smoothstep(0.18,0.55,lum)));
            let value = lum * mix(shade,1.0,max(paint,unlit/cover));
            let step = round(value * 20.0) / 20.0;
            rgb *= mix(step,value,paint) / max(0.0001,lum);
        }
    }
    let fullbright = unlit * 2.0 >= cover;
    return Resolved(vec4f(rgb * rgb, 1.0), select(1u, 240u, fullbright), select(normal, 255u, fullbright));
}

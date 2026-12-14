//! Sample the current frame's own atlas regions at the normal object draw slot.
//! No screen grab, persistent atlas handle or simulation-side pixels.
use crate::app::presentation::frame::ModelFrame;
use crate::render::batch::SpriteInstance;
use crate::render::native_z::{
    Z_GRADIENT_COMPOSITE_RECT_FLAG, Z_GRADIENT_LINEAR_SHAPE_FLAG, Z_GRADIENT_ZSHAPE_FLAG,
    unit_composite,
};

/// All parts share a pivot and wave. Keep the source UVs, palettes, visibility
/// checks, parent order and render policies of the admitted pieces.
pub(super) fn apply<T: Clone>(
    frame: ModelFrame,
    pivot: [f32; 2],
    pieces: &mut Vec<T>,
    sprite: impl Fn(&mut T) -> &mut SpriteInstance,
) {
    if frame.x == 100 && frame.y == 100 && frame.wave == 0 {
        return;
    }
    let scale = [frame.x as f32 * 0.01, frame.y as f32 * 0.01];
    for piece in pieces.iter_mut() {
        let s = sprite(piece);
        let old = s.position;
        for axis in 0..2 {
            s.position[axis] = pivot[axis] + (s.position[axis] - pivot[axis]) * scale[axis];
            s.size[axis] *= scale[axis];
        }
        if unit_composite(s.z_gradient)
            || s.z_gradient & (Z_GRADIENT_LINEAR_SHAPE_FLAG | Z_GRADIENT_COMPOSITE_RECT_FLAG)
                == Z_GRADIENT_COMPOSITE_RECT_FLAG
        {
            s.zshape_origin[0] = pivot[1] + (s.zshape_origin[0] - pivot[1]) * scale[1];
            s.zshape_origin[1] *= scale[1];
        } else if s.z_gradient & (Z_GRADIENT_ZSHAPE_FLAG | Z_GRADIENT_LINEAR_SHAPE_FLAG) != 0 {
            s.zshape_origin[0] += s.position[0] - old[0];
            s.zshape_origin[1] += s.position[1] - old[1];
        }
    }
    if frame.wave == 0 || pieces.is_empty() {
        return;
    }

    // Subdivide only affected draws. Bound the work even for very tall art.
    // Use the same edges for adjacent strips, including subpixel scales.
    let parts = std::mem::take(pieces);
    let frequency = std::f32::consts::TAU / frame.period as f32;
    for mut part in parts {
        let full = *sprite(&mut part);
        let rows = (full.size[1].ceil() as usize).clamp(1, 64);
        for row in 0..rows {
            let mut strip = part.clone();
            let s = sprite(&mut strip);
            let a = row as f32 / rows as f32;
            let b = (row + 1) as f32 / rows as f32;
            let y = full.position[1] + a * full.size[1];
            let next = full.position[1] + b * full.size[1];
            let phase =
                ((y + next) * 0.5 - pivot[1]) * frequency + (frame.phase as f32).to_radians();
            let dx = frame.wave as f32 * phase.sin();
            s.position = [full.position[0] + dx, y];
            s.size[1] = next - y;
            s.uv_origin[1] += a * full.uv_size[1];
            s.uv_size[1] = (b - a) * full.uv_size[1];
            if s.z_gradient & (Z_GRADIENT_ZSHAPE_FLAG | Z_GRADIENT_LINEAR_SHAPE_FLAG) != 0 {
                s.zshape_origin[0] += dx;
            } else if !unit_composite(s.z_gradient)
                && s.z_gradient & Z_GRADIENT_COMPOSITE_RECT_FLAG == 0
            {
                // Each strip is still part of the full blit for depth seeding.
                s.zshape_origin = [full.position[1], full.size[1]];
                s.z_gradient |= Z_GRADIENT_COMPOSITE_RECT_FLAG;
            }
            pieces.push(strip);
        }
    }
}

#[cfg(all(test, tests_app_presentation_instances))]
mod tests {
    use super::*;

    #[test]
    fn model_frame_keeps_pose_offsets_and_uv_coverage() {
        let mut parts = vec![SpriteInstance {
            position: [8.0, 8.0],
            size: [4.0, 4.0],
            uv_origin: [0.1, 0.25],
            uv_size: [0.2, 0.5],
            ..Default::default()
        }];
        let frame = ModelFrame {
            x: 200,
            y: 50,
            ..Default::default()
        };
        apply(frame, [10.0, 12.0], &mut parts, |s| s);
        assert_eq!(parts[0].position, [6.0, 10.0]);
        assert_eq!(parts[0].size, [8.0, 2.0]);
        let wave = ModelFrame {
            wave: 5,
            period: 8,
            ..Default::default()
        };
        apply(wave, [10.0, 12.0], &mut parts, |s| s);
        assert_eq!(parts.len(), 2);
        assert_ne!(parts[0].position[0], parts[1].position[0]);
        assert_eq!(parts[0].uv_origin[1], 0.25);
        assert_eq!(parts[1].uv_origin[1] + parts[1].uv_size[1], 0.75);
        assert_eq!(parts[1].zshape_origin, [10.0, 2.0]);
    }
}

//! Sample the current frame's own atlas regions at the normal object draw slot.
//! No screen grab, persistent atlas handle or simulation-side pixels.
use crate::app::presentation::frame::ModelFrame;
use crate::render::batch::SpriteInstance;
use crate::render::native_z::{
    Z_GRADIENT_BUILDING_FOUNDATION_FLAG, Z_GRADIENT_COMPOSITE_RECT_FLAG,
    Z_GRADIENT_LINEAR_SHAPE_FLAG, Z_GRADIENT_ZSHAPE_CLIP_FLAG, Z_GRADIENT_ZSHAPE_FLAG,
    unit_composite,
};

// The shader interprets these origins as world coordinates, never as
// (top, height). Raw SHP buildings can use clip-only masks without Z deltas.
const WORLD_ORIGIN_FLAGS: u32 = Z_GRADIENT_ZSHAPE_FLAG
    | Z_GRADIENT_ZSHAPE_CLIP_FLAG
    | Z_GRADIENT_LINEAR_SHAPE_FLAG
    | Z_GRADIENT_BUILDING_FOUNDATION_FLAG;

/// All parts share a pivot and wave. Keep the source UVs, palettes, visibility
/// checks, parent order and render policies of the admitted pieces.
pub(crate) fn apply<T: Clone>(
    frame: ModelFrame,
    pivot: [f32; 2],
    pieces: &mut Vec<T>,
    sprite: impl Fn(&mut T) -> &mut SpriteInstance,
) {
    if frame.alpha == 0 {
        pieces.clear();
        return;
    }
    if frame == ModelFrame::default() {
        return;
    }
    let offset = frame.offset.map(|value| value as f32);
    let scale = [frame.x as f32 * 0.01, frame.y as f32 * 0.01];
    for piece in pieces.iter_mut() {
        let s = sprite(piece);
        let old = s.position;
        if frame.angle != 0 {
            s.rotation = [
                (frame.angle as f32).to_radians(),
                pivot[0] + offset[0],
                pivot[1] + offset[1],
            ];
        }
        s.alpha *= frame.alpha as f32 * 0.01;
        for axis in 0..2 {
            s.position[axis] =
                offset[axis] + pivot[axis] + (s.position[axis] - pivot[axis]) * scale[axis];
            s.size[axis] *= scale[axis];
        }
        if unit_composite(s.z_gradient)
            || s.z_gradient & (Z_GRADIENT_LINEAR_SHAPE_FLAG | Z_GRADIENT_COMPOSITE_RECT_FLAG)
                == Z_GRADIENT_COMPOSITE_RECT_FLAG
        {
            s.zshape_origin[0] = offset[1] + pivot[1] + (s.zshape_origin[0] - pivot[1]) * scale[1];
            s.zshape_origin[1] *= scale[1];
        } else if s.z_gradient & Z_GRADIENT_BUILDING_FOUNDATION_FLAG != 0 {
            // The wide building's front corner follows the same pivot as its art.
            for axis in 0..2 {
                s.zshape_origin[axis] = offset[axis]
                    + pivot[axis]
                    + (s.zshape_origin[axis] - pivot[axis]) * scale[axis];
            }
        } else if s.z_gradient & WORLD_ORIGIN_FLAGS != 0 {
            s.zshape_origin[0] += s.position[0] - old[0];
            s.zshape_origin[1] += s.position[1] - old[1];
        }
    }
    if frame.wave == 0 || pieces.is_empty() {
        return;
    }

    // Subdivide only affected draws. Bound the work even for very tall art.
    // Use the same edges for adjacent strips, including subpixel scales.
    let pivot = [pivot[0] + offset[0], pivot[1] + offset[1]];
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
            if s.z_gradient & WORLD_ORIGIN_FLAGS != 0 {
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

/// The body, its embedded parts and independently ordered animation slots
/// all use the lifted building origin. Slots 0..20 are the retained art slots.
pub(super) fn building_layer<T: Clone>(
    frame: ModelFrame,
    screen: [f32; 2],
    slot: usize,
    pieces: &mut Vec<T>,
    sprite: impl Fn(&mut T) -> &mut SpriteInstance,
) {
    if slot > 21 || frame.layers & (1 << slot) == 0 {
        return;
    }
    let (x, y) = crate::render::locomotor_visual::building_art_anchor(screen[0], screen[1]);
    let pivot = [x, y];
    static CHECK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let check = *CHECK.get_or_init(|| std::env::var_os("VIOLET_LAYER_CHECK").is_some());
    let original = if check {
        pieces.first_mut().map(|p| *sprite(p))
    } else {
        None
    };
    apply(frame, pivot, pieces, &sprite);
    let count = pieces.len();
    if let (Some(before), Some(after)) = (original, pieces.first_mut()) {
        let after = sprite(after);
        if frame.angle != 0 {
            eprintln!("OreoAngle slot={slot} angle={} transform={:?}", frame.angle, after.rotation);
        }
        eprintln!(
            "VioletLayer {x} {y} {slot} {} {} {} {} {} {} {} {} {} {} {}",
            frame.x,
            frame.y,
            count,
            before.position[0],
            before.position[1],
            before.size[0],
            before.size[1],
            after.position[0],
            after.position[1],
            after.size[0],
            after.size[1]
        );
    }
}

#[cfg(all(test, tests_app_presentation_instances))]
mod tests {
    use super::*;

    #[test]
    fn rotation_shares_translated_pivot_across_parts_and_wave_strips() {
        let mut parts = vec![
            SpriteInstance {
                size: [8., 4.],
                uv_size: [0.5, 0.25],
                ..Default::default()
            };
            2
        ];
        parts[1].position = [13., 18.];
        let f = ModelFrame {
            angle: 37,
            offset: [7, -2],
            wave: 3,
            ..Default::default()
        };
        apply(f, [10., 14.], &mut parts, |p| p);
        assert_eq!(parts.len(), 8);
        for part in parts {
            assert_eq!(part.rotation, [37_f32.to_radians(), 17., 12.]);
            assert_eq!(part.uv_size, [0.5, 0.0625]);
        }
    }

    #[test]
    fn building_wave_preserves_clip_and_front_corner_origins() {
        for mode in [
            Z_GRADIENT_ZSHAPE_CLIP_FLAG,
            Z_GRADIENT_ZSHAPE_CLIP_FLAG | Z_GRADIENT_ZSHAPE_FLAG,
            Z_GRADIENT_BUILDING_FOUNDATION_FLAG,
        ] {
            let mut pieces = vec![SpriteInstance {
                position: [8., 8.],
                size: [4., 4.],
                z_gradient: mode | 2,
                zshape_origin: [6., 4.],
                ..Default::default()
            }];
            let f = ModelFrame {
                x: 200,
                y: 50,
                wave: 5,
                period: 8,
                ..Default::default()
            };
            apply(f, [10., 12.], &mut pieces, |s| s);
            assert_eq!(pieces.len(), 2);
            let [x, y] = if mode == Z_GRADIENT_BUILDING_FOUNDATION_FLAG {
                [2., 8.]
            } else {
                [4., 6.]
            };
            for p in pieces {
                assert_eq!(p.z_gradient, mode | 2);
                assert!((p.zshape_origin[0] - x - (p.position[0] - 6.)).abs() < 0.0001);
                assert_eq!(p.zshape_origin[1], y);
            }
        }
    }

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

    #[test]
    fn capture_retains_visible_parts_after_removal_and_releases() {
        use crate::app::presentation::render::draw_plan_lowering::{
            Captures, ObjectPieceInstance, ObjectTexture, PlannedObjects,
        };
        use crate::render::tactical_draw_plan::{
            BlitPolicy, ObjectDraw, RenderZPolicy, SpriteEncoding, TacticalLayer,
        };
        let mut images = Captures::default();
        let mut frame = ModelFrame {
            capture: 9,
            offset: [3, 4],
            alpha: 50,
            ..Default::default()
        };
        images.request(1, frame);
        let mut plan = PlannedObjects::default();
        let parent = ObjectDraw {
            id: 1,
            layer: TacticalLayer(2),
            display_order: 1,
            policy: BlitPolicy::z_read(SpriteEncoding::Rle),
        };
        let part = ObjectPieceInstance {
            target: ObjectTexture::ShpPage(1),
            render_z: RenderZPolicy::ReadOnly,
            instance: SpriteInstance {
                position: [10., 20.],
                alpha: 1.,
                ..Default::default()
            },
        };
        plan.object(parent, [part]);
        images.draw(&mut plan);
        assert_eq!(plan.iter().count(), 2);
        frame.offset = [6, 8];
        images.begin();
        images.request(1, frame);
        images.finish();
        let mut removed = PlannedObjects::default();
        images.draw(&mut removed);
        let p = &removed.pieces(removed.iter().next().unwrap())[0];
        assert_eq!(p.instance.position, [16., 28.]);
        assert_eq!(p.instance.alpha, 0.5);
        images.begin();
        images.finish();
        let mut released = PlannedObjects::default();
        images.draw(&mut released);
        assert!(released.is_empty());
    }

    #[test]
    fn only_selected_building_layers_move_and_fade() {
        let mut f = ModelFrame {
            offset: [3, -7],
            alpha: 50,
            layers: 1 << 3,
            ..Default::default()
        };
        let mut parts = vec![SpriteInstance {
            position: [11., 10.],
            alpha: 0.8,
            z_gradient: Z_GRADIENT_BUILDING_FOUNDATION_FLAG,
            zshape_origin: [24., 32.],
            ..Default::default()
        }];
        building_layer(f, [0., 0.], 21, &mut parts, |s| s);
        assert_eq!(parts[0].position, [11., 10.]);
        building_layer(f, [0., 0.], 3, &mut parts, |s| s);
        assert_eq!(parts[0].position, [14., 3.]);
        assert_eq!(parts[0].zshape_origin, [27., 25.]);
        assert_eq!(parts[0].alpha, 0.4);
        f.alpha = 0;
        building_layer(f, [0., 0.], 3, &mut parts, |s| s);
        assert!(parts.is_empty());
    }

    #[test]
    fn building_slots_share_the_body_pivot_for_every_shrink_tick() {
        for screen in [[85., 242.], [-312., 96.], [2048., 1344.]] {
            let (x, y) = crate::render::locomotor_visual::building_art_anchor(screen[0], screen[1]);
            for t in 0..23 {
                let percent = 100 - 99 * t / 22;
                let frame = ModelFrame {
                    x: percent,
                    y: percent,
                    ..Default::default()
                };
                let f = percent as f32 / 100.;
                for slot in 0..=21 {
                    let dx = slot as f32 * 6. - 55.;
                    let mut pieces = vec![
                        SpriteInstance {
                            position: [x + dx, y - 83.],
                            size: [115., 106.],
                            uv_size: [0.11, 0.21],
                            ..Default::default()
                        };
                        2
                    ];
                    pieces[1].position[1] += 58.;
                    building_layer(frame, screen, slot, &mut pieces, |p| p);
                    assert_eq!(pieces.len(), 2);
                    for (i, p) in pieces.iter().enumerate() {
                        assert!((p.position[0] - x - dx * f).abs() < 0.001);
                        assert!((p.position[1] - y - (-83. + i as f32 * 58.) * f).abs() < 0.001);
                        assert!((p.size[0] - 115. * f).abs() < 0.001);
                        assert!((p.size[1] - 106. * f).abs() < 0.001);
                        assert_eq!(p.uv_size, [0.11, 0.21]);
                    }
                }
            }
        }
    }
}

//! Collect visible building states and explosion animations in world coordinates.
use super::super::draw_plan_lowering::PlannedObjects;
use crate::app::match_runtime::state::MatchState;
use crate::app::renderer_state::RendererState;

pub(super) fn update(
    renderer: &RendererState,
    match_state: &MatchState,
    planned_objects: &mut PlannedObjects,
    sprites_glow: bool,
) {
    let presentation = &match_state.match_presentation;
    let have_sources = sprites_glow
        || !presentation.lasers.is_empty()
        || !presentation.electric_bolts.is_empty()
        || !presentation.radiation_beams.is_empty();
    if let Some(effects) = renderer.reshade.as_ref().filter(|effects| {
        (effects.live_lighting() || (have_sources && effects.indexed_bloom_enabled()))
            && effects.live.ensure_loaded(&renderer.gpu)
    }) {
        // The built-in glow only needs receivers. The optional sun filter owns
        // shadow replacement and its separate authored blast parameter.
        let sun = effects.live_lighting();
        // Use the same projection as vera_world_at, including Options and wheel zoom.
        let camera = renderer.batch_renderer.camera_uniform();
        let world_size = camera.screen_size.map(|pixels| pixels / camera.zoom);
        let mut grid = crate::render::live_light::LightGrid::new(camera.camera_pos, world_size);
        let mut active = crate::util::lookup_hash::LookupSet::default();
        let mut tick = 0;
        if let (Some(runtime), Some(frame)) = (
            match_state.sim_runtime.presentation(),
            match_state.sim_runtime.frame(),
        ) {
            let sim = &runtime.simulation;
            tick = sim.session().binary_frame();
            let viewer = crate::app::input::commands::preferred_local_owner_name(match_state)
                .and_then(|name| sim.interner().get(&name));
            let cells = sim
                .resolved_terrain()
                .map(crate::map::resolved_terrain::NativeCellQuery::isolated);
            let bodies = planned_objects.building_body_origins();
            for building in frame.structures() {
                let id = sim.interner().resolve(building.type_ref());
                let Some((asset, raw_rect, bounds)) = effects.live.lookup(id) else {
                    continue;
                };
                if building.in_limbo()
                    || !building.is_object_alive()
                    || building.building_up()
                    || building.building_down()
                    || building.local_look().hidden
                    || building.place.structure.is_none_or(|art| {
                        art.invisible_in_game
                            || (sun && art.current_body_frame != 0)
                            || art.gate_open_body_frame.unwrap_or(0) != 0
                    })
                    || !crate::render::draw_state::DrawState::for_entity(
                        building,
                        tick,
                        0,
                        building.seen.observer,
                    )
                    .visible
                {
                    continue;
                }
                let pos = &building.position;
                let cell = (pos.rx(), pos.ry());
                if !match_state.sandbox_full_visibility
                    && viewer.is_some_and(|v| sim.fog().is_object_fogged(v, building.stable_id()))
                {
                    continue;
                }
                if !match_state.sandbox_full_visibility
                    && viewer.zip(cells.as_ref()).is_some_and(|(id, map)| {
                        crate::sim::vision::cell_is_shrouded(sim.fog(), map, id, cell)
                    })
                {
                    continue;
                }
                let x = (f32::from(cell.0) - f32::from(cell.1)) * 30.;
                let lift = f32::from(pos.z() as i8) * 15.;
                let y = (f32::from(cell.0) + f32::from(cell.1)) * 15. - lift;
                let (x, y) = if let Some([fx, fy]) = raw_rect {
                    let Some(pos) = bodies.get(&building.stable_id()) else {
                        continue;
                    };
                    (pos[0] - f32::from(fx), pos[1] - f32::from(fy))
                } else {
                    (x, y)
                };
                let [left, top, right, bottom] = if sun {
                    bounds.map(f32::from)
                } else {
                    effects.live.front_bounds(asset).unwrap_or_else(|| bounds.map(f32::from))
                };
                grid.insert(
                    [x, y, lift, -1. - f32::from(asset)],
                    [x + left, y + top, x + right, y + bottom],
                );
                if sun {
                    active.insert(building.stable_id());
                }
            }
            if sun {
                let drawn: crate::util::lookup_hash::LookupSet<_> = planned_objects
                    .iter()
                    .filter(|p| !planned_objects.object_pieces(p).is_empty())
                    .map(|p| p.parent.id)
                    .collect();
                for (id, coord) in frame.anim_coords() {
                    let Some(anim) = sim.anim(id) else { continue };
                    let name = sim.interner().resolve(anim.type_id());
                    // One emitter per rendered AnimClass. Its simulation frame drives decay.
                    let peak = match name {
                        "TWLT100" => 1.0,
                        "TWLT070" | "S_BANG48" | "S_CLSN58" => 0.75,
                        "TWLT050" | "S_BANG34" | "S_CLSN42" => 0.50,
                        _ => continue,
                    };
                    if anim.hidden_for(viewer) {
                        continue;
                    }
                    let (rx, ry, sub_x, sub_y, _) = coord.to_cell_sub_z();
                    if !drawn.contains(&id)
                        && !match_state.sandbox_full_visibility
                        && viewer.is_some_and(|v| !sim.fog().is_cell_visible(v, rx, ry))
                    {
                        continue;
                    }
                    let (x, y) = crate::util::lepton::lepton_to_screen_exact_z(
                        rx, ry, sub_x, sub_y, coord.z,
                    );
                    let lift = crate::util::native_x87::adjust_for_z_standard(coord.z) as f32;
                    let age = anim.runtime().current_frame.max(0) as f32;
                    let power = peak * ((age + 1.) / 4.).min(1.) * (-age / 13.).exp();
                    grid.insert(
                        [x, y - 12., lift + 12., power],
                        [x - 245., y - 195., x + 245., y + 155.],
                    );
                }
            }
        }
        if sun {
            planned_objects.replace_embedded_shadows(&active);
        }
        effects.live.update(&renderer.gpu, grid, tick);
    }
}

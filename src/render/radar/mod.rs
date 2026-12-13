//! The sidebar radar (`RadarClass`): the generated terrain surface and its
//! geometry, the retained object tracker, the client-local event array, the
//! housing animation, the minimap renderer that draws them, and VERA's
//! optional HD radar.

pub mod anim;
pub(super) mod compose;
mod current_cell;
mod events;
#[cfg(test)]
pub(crate) use events::saved_radar_fixture;
pub(crate) use events::{ClientRadarEvents, SavedRadarEventsError};
pub(super) mod geometry;
mod hd;
mod helpers;
mod interaction;
pub(crate) use interaction::{NativeRadarCameraTarget, NativeRadarInputTarget};
pub mod minimap;
pub(super) mod projection;
mod terrain;
mod terrain_updates;
pub use terrain_updates::RadarTerrainBacklog;
mod tracker;

#[cfg(all(test, tests_app_presentation_instances))]
pub(crate) fn object_visible_for_test(
    record: &impl crate::render::snapshot::SnapshotObject,
    viewer: crate::sim::intern::InternedId,
    sim: &crate::sim::world::Simulation,
    rules: &crate::rules::ruleset::RuleSet,
) -> bool {
    let projection = tracker::RadarProjectionFacts {
        native_surface: None,
        world_origin_x: 0.0,
        world_origin_y: 0.0,
        world_width: 1024.0,
        world_height: 1024.0,
        map_offset_x: 0.0,
        map_offset_y: 0.0,
        map_pixel_w: 128.0,
        map_pixel_h: 128.0,
    };

    visibility::build_radar_object_update(
        record,
        Some(viewer),
        sim.fog(),
        sim.house_alliances(),
        false,
        &sim.control_projection(),
        Some(rules),
        Some(sim.interner()),
        projection,
        None,
        None,
        false,
    ).visibility.evaluate(true).visible
}
mod viewport;
mod visibility;
mod visibility_cache;
pub(crate) use visibility::RadarFacts;

#[cfg(all(test, tests_app_presentation))]
#[path = "../../app/presentation/renderer_tests/live_world_minimap_tests.rs"]
mod live_world_minimap_tests;

//! Main-thread pump for the generic local screen-pick snapshot (C9).
//!
//! Called once per render pass beside `local_selection::sync` (and the other
//! local service pumps). It publishes to the bounded mailbox that
//! `sim::ext_native`'s `LocalScreenPick` callback reads:
//!
//! - Scope follows the managed overlay's active-battlefield gate. While a
//!   replay/watcher/pause/menu/modal/load/outcome/shell surface is up an empty
//!   inactive snapshot is published.
//! - On the active battlefield (world home, not lent) the current visible
//!   screen-selection candidates are gathered in the same encounter order the
//!   stock band-box preflight uses, with their frame-pixel anchor:
//!   `round((world_screen_px - round(camera)) * zoom)`. That is the drawn
//!   position in the frame-pixel space of `LocalGestureEvent.X/Y`.
//! - `ENTRY_OWNED` is set when the local player's command projection can order
//!   the object (`ControlProjection::can_order`, the band-box ownership gate).
//! - At most `MAX_ENTRIES` entries are retained; the prefix is in encounter
//!   order and `truncated` reports whether more candidates existed.
//!
//! Read-only: this only reads the world/presentation and never writes the
//! simulation, its hash, saves, replays or network. The snapshot is cleared by
//! [`teardown`] at match retirement or world replacement.

use crate::app::presentation::frame::PresentationFrame;
use crate::app::AppState;
use crate::sim::world::Simulation;
use crate::util::ext_local_screen_pick as pick;

/// Frame-pixel anchor of one entity as drawn, from the live simulation plus the
/// presentation's painted anchor when it has one. Mirrors the formula used by
/// the stock tactical band preflight / `PresentedWorld::screen_position`.
fn frame_anchor(
    record: &crate::app::presentation::frame::ObjectRecord,
    unit_motion: &crate::app::presentation::unit_motion::UnitMotion,
    camera_x: f32,
    camera_y: f32,
    zoom: f32,
) -> Option<(i32, i32)> {
    // Painted anchor (eased unit movement) first, as `PresentedWorld` does;
    // otherwise the committed presentation pose with its visual lift.
    let id = record.stable_id();
    let [x, y] = unit_motion.painted_anchor(id).unwrap_or_else(|| {
        let [sx, sy] = record.pose.screen;
        [sx, sy - record.pose.visual_lift]
    });
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let px = ((x - camera_x) * zoom).round();
    let py = ((y - camera_y) * zoom).round();
    if px < i32::MIN as f32 || px > i32::MAX as f32 || py < i32::MIN as f32 || py > i32::MAX as f32 {
        return None;
    }
    Some((px as i32, py as i32))
}

/// Pure gather helper: fills entries from the given encounter order, stopping
/// at `MAX_ENTRIES` and reporting truncation. Exposed for tests.
#[allow(clippy::too_many_arguments)]
fn gather_entries(
    frame: &PresentationFrame,
    sim: &Simulation,
    unit_motion: &crate::app::presentation::unit_motion::UnitMotion,
    camera_x: f32,
    camera_y: f32,
    zoom: f32,
    order: &[u64],
    max_entries: usize,
) -> (Vec<pick::ScreenPickEntry>, bool) {
    let control = sim.control_projection();
    let mut entries = Vec::new();
    let mut truncated = false;
    for &id in order {
        if entries.len() >= max_entries {
            truncated = true;
            break;
        }
        let Some(record) = frame.object(id) else { continue; };
        let Some((px, py)) = frame_anchor(record, unit_motion, camera_x, camera_y, zoom) else {
            continue;
        };
        let owned = sim
            .entities()
            .get(id)
            .is_some_and(|entity| control.can_order(entity.owner()));
        entries.push(pick::ScreenPickEntry {
            subject: id,
            screen_x: px,
            screen_y: py,
            flags: if owned { pick::ENTRY_OWNED } else { 0 },
        });
    }
    (entries, truncated)
}

/// Once-per-render-pass app pump (called from `App::render_frame` beside the
/// other local service pumps, before the redraw gate and draw).
pub(crate) fn sync(state: &mut AppState) {
    // Stock runs without a loaded native extension pay nothing.
    if !crate::sim::ext_native::has_loaded_runtime() {
        return;
    }
    let mailbox = pick::mailbox();
    let active = crate::app::ext_ui::overlay_active(state);
    let source_epoch = crate::sim::ext_native::current_scenario_epoch();
    if !active {
        mailbox.publish(pick::ScreenPickView {
            active: false,
            source_epoch,
            entries: Vec::new(),
            truncated: false,
        });
        return;
    }
    // While the world is lent to a tick, keep the last published snapshot; the
    // tick's read-only copies see it. It is refreshed as soon as it is home.
    let AppState {
        platform,
        renderer,
        frontend,
        match_state,
        settings,
        ..
    } = state;
    let Some(runtime) = match_state.sim_runtime.home_runtime() else {
        return;
    };
    let sim = &runtime.simulation;
    let zoom = if match_state.input.zoom_level.is_finite() && match_state.input.zoom_level > 0.0 {
        match_state.input.zoom_level
    } else {
        1.0
    };
    let camera_x = match_state.input.camera_x.round();
    let camera_y = match_state.input.camera_y.round();
    let order = crate::app::presentation::instances::tactical_band_preflight_entity_encounter_order(
        platform,
        renderer,
        &frontend.screen,
        match_state,
        settings,
    );
    // Match the drawn frame: `SimHost::frame()` captures the presentation
    // objects; the order above already names them in display order.
    let Some(frame) = match_state.sim_runtime.frame() else {
        return;
    };
    let (entries, truncated) = gather_entries(
        frame,
        sim,
        &match_state.match_presentation.unit_motion,
        camera_x,
        camera_y,
        zoom,
        &order,
        pick::MAX_ENTRIES,
    );
    mailbox.publish(pick::ScreenPickView {
        active: true,
        source_epoch,
        entries,
        truncated,
    });
}

/// Match retirement / world replacement / extension unload: clear the
/// snapshot and bump epoch/revision when it was live. Called beside
/// `ext_ui::teardown` / `local_selection::teardown`.
pub(crate) fn teardown() {
    pick::mailbox().teardown();
}

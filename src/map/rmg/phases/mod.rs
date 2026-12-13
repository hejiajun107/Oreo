//! Generation phase bodies, one module per pipeline stage.
//!
//! Each phase is a plain function over the grid/scratch/rng owners and
//! commits state in the original's order. The stage sequencing itself lives
//! in `super::generate`.

pub mod adjacency;
pub mod area;
pub mod blob;
pub mod bridge;
pub mod bridge_deck;
pub mod carve;
pub mod carve_driver;
pub(super) mod cliff_materialization;
pub(super) mod cliff_variants;
pub mod connector;
pub mod green_spread;
pub mod hills;
pub mod hills_corners;
pub mod island_passes;
pub mod lake;
pub mod lat_fixup;
pub mod lat_patches;
pub mod meander;
pub mod ramp;
pub mod regions;
pub mod river;
pub mod rocks;
pub mod shore;
pub mod starts;
pub mod tech_buildings;
pub mod tiberium;
pub mod trees;
pub mod urban_areas;
pub mod water;
pub mod water_finalize;
pub mod zones;

#[cfg(test)] // shared by test groups
mod cliff_native_tests;

/// Empty slots consume RNG but only real cells count towards the 200 attempts.
/// Draw the last real cell before returning the native failure sentinel.
fn draw_clear_anchor(
    grid: &super::grid::RmgGrid,
    scratch: &super::scratch::RmgScratch,
    ids: &super::tiles::TileIds,
    rng: &mut super::rng::RmgRng,
    stride: i32,
) -> (i32, i32) {
    const MAX_ANCHOR_DRAWS: i32 = 200;
    let max = stride * stride - 1;
    let mut non_empty_draws = 0;
    loop {
        // Redraw until the drawn slot is a real cell (non-`(0,0)` coord).
        let (x, y) = loop {
            let idx = rng.uniform(0, max);
            let (cx, cy) = (idx % stride, idx / stride);
            let record = scratch.get(cx, cy);
            if (record.x, record.y) != (0, 0) {
                break (cx, cy);
            }
        };
        non_empty_draws += 1;
        if non_empty_draws > MAX_ANCHOR_DRAWS {
            return (0, 0);
        }
        let clear = grid
            .get(x, y)
            .is_some_and(|cell| ids.is_clear(cell.tile));
        if clear {
            return (x, y);
        }
    }
}

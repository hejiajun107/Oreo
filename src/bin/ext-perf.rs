//! Round 58 standalone release Anim/Bullet `Scripts=` performance probe.
//!
//! Round 54 ran this workload as an env-gated `#[test]` inside the core `--lib`
//! test harness, which meant every benchmark run built the whole 6,500+ test
//! release binary first. The probe now lives in the core library's
//! `sim::ext_native::perf_probe` module behind the non-default `perf-probe`
//! feature, and this small binary is the only consumer.
//!
//! It exercises the same real `Simulation::advance_tick`, `spawn_anim_at_world`,
//! `admit_projectile`, hook dispatch and gating paths as before and prints the
//! same single `anim_perf:` line consumed by `bench-anim-scripts.ps1`. One
//! process per cell (runtime/pack state is process-static). With
//! `OREO_ANIM_PERF_CASE` unset it returns immediately.
//!
//! Build/run from `I:\vera\Oreo`:
//!   cargo build --release --features perf-probe -p vera20k-core --bin ext-perf --offline
//! or let `I:\vera\bench-anim-scripts.ps1` build once and run each matrix cell.

fn main() {
    vera20k_core::sim::ext_native::perf_probe::run_from_env();
}

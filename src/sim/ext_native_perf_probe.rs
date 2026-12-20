//! Round 54/58: opt-in real Anim/Bullet `Scripts=` gating performance probe.
//!
//! This was the `sim::ext_native::tests::anim_gating_perf_probe` test and its
//! private helpers. Round 58 moves it out of the monolithic `--lib` test target
//! into the feature-gated `ext-perf` binary: the normal test harness (and normal
//! production builds) no longer compile it, while `--features perf-probe` builds
//! this real-engine benchmark without compiling the thousands of unit-test
//! modules. It is a child of `ext_native`, so the same real private engine
//! paths are exercised. Output: one `anim_perf:` line per process.
//! `perf-probe` implies the existing `test-support` fixture feature (synthetic
//! arena and ART test bindings); it does not enable `cfg(test)` modules.

// ------------------------------------------------------------------
// Round 54: opt-in real Anim / Bullet `Scripts=` gating performance
// probe. Run through `bench-anim-scripts.ps1`; ordinary regression runs
// return before touching the environment because OREO_ANIM_PERF_CASE is
// absent. The probe never alters production dispatch: `mode=scripts`
// times the real `Simulation::advance_tick` path, `mode=naive` is an
// explicitly labelled test-local direct-dispatch baseline that bypasses
// the engine's auto-script gating.
// ------------------------------------------------------------------

fn perf_env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

fn perf_opt<T: std::fmt::Display>(value: Option<T>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "na".to_string(),
    }
}

fn perf_join(values: &[f64]) -> String {
    values
        .iter()
        .map(|value| format!("{value:.4}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn perf_stats(round_ms: &[f64], ticks: usize) -> (f64, f64, f64, f64) {
    assert!(!round_ms.is_empty(), "at least one timed round");
    let mut sorted = round_ms.to_vec();
    sorted.sort_by(|left, right| left.partial_cmp(right).unwrap());
    let min_ms = sorted[0];
    let max_ms = *sorted.last().unwrap();
    let median_ms = if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2]) / 2.0
    };
    (min_ms, median_ms, max_ms, median_ms / ticks as f64)
}

/// Rules/art for the Anim matrix: `FIRE` carries `Scripts=AnimTracker` on
/// its art section, `GLOW` has no scripts. Art `LoopCount=-1` makes the
/// steady-state arenas long-lived (255 loops of `frame_count` frames);
/// churn uses `LoopCount=1` so every FIRE retires after one loop.
fn perf_rules_anim(frame_count: i32, looping: bool, script_fire: bool) -> crate::rules::ruleset::RuleSet {
    use crate::rules::art_data::ArtRegistry;
    use crate::rules::ini_parser::IniFile;
    use crate::rules::ruleset::RuleSet;
    let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
        "[Animations]\n0=FIRE\n1=GLOW\n\
         [General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
    );
    let script_line = if script_fire { "Scripts=AnimTracker\n" } else { "" };
    let loop_count = if looping { -1 } else { 1 };
    let art_ini = IniFile::from_str(&format!(
        "[FIRE]\nEnd={frame_count}\nLoopCount={loop_count}\n{script_line}\
         [GLOW]\nEnd={frame_count}\nLoopCount={loop_count}\n"
    ));
    let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
        .expect("anim perf rules");
    rules.install_art_data(ArtRegistry::from_ini(&art_ini));
    rules.bind_anim_frame_count_for_test("FIRE", frame_count);
    rules.bind_anim_frame_count_for_test("GLOW", frame_count);
    rules
}

/// Rules for the Bullet matrix: `Shell` carries `Scripts=BulletTracker`;
/// `FakeBullet` is an unscripted registry-only projectile type.
fn perf_rules_bullet() -> crate::rules::ruleset::RuleSet {
    use crate::rules::ruleset::RuleSet;
    let rules_ini = crate::sim::arena_fixture::clear_ground_ini(
        "[CombatDamage]\nC4Warhead=Super\n\
         [Warheads]\n0=Super\n1=AP\n\
         [Super]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
         [AP]\nVerses=100%,100%,100%,100%,100%,100%,100%,100%,100%,100%,100%\nCellSpread=0\n\
         [Projectiles]\n0=Shell\n1=FakeBullet\n\
         [Shell]\nInviso=no\nScripts=BulletTracker\n\
         [FakeBullet]\nInviso=no\n\
         [Weapons]\n0=Gun\n\
         [Gun]\nDamage=25\nROF=30\nRange=4\nProjectile=Shell\nSpeed=1\nWarhead=AP\n\
         [General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
    );
    RuleSet::from_ini(&rules_ini).expect("bullet perf rules")
}

fn perf_rules_tanks() -> crate::rules::ruleset::RuleSet {
    use crate::rules::ruleset::RuleSet;
    RuleSet::from_ini(&crate::sim::arena_fixture::clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         Speed=6\nROT=5\nSpeedType=Track\nMovementZone=Normal\n\
         Locomotor={4A582741-9839-11D1-B709-00A024DDAFD1}\n",
    ))
    .expect("tank perf rules")
}

/// Russian house index 0 credits: every attach/update/remove side effect
/// of `AnimTracker`/`BulletTracker` is observable here.
fn perf_credits(sim: &crate::sim::world::Simulation) -> i64 {
    let house = *sim.houses.order().get(0).expect("Russian house");
    i64::from(
        sim.houses
            .get(&house)
            .expect("Russian house state")
            .economy()
            .credits(),
    )
}

/// Minimal reader for the pack OEX1 state trailer (project convention
/// `BinaryWriter` strings: 7-bit length prefix + UTF-8). Used only to read
/// the actual attached script counts and per-entry state bytes back out of
/// the real pack; it does not influence measured work.
struct PerfCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PerfCursor<'a> {
    fn take(&mut self, count: usize) -> &'a [u8] {
        let end = self.pos + count;
        assert!(end <= self.bytes.len(), "OEX1 state truncated at byte {}", self.pos);
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        slice
    }

    fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take(4).try_into().unwrap())
    }

    fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take(8).try_into().unwrap())
    }

    fn binary_string(&mut self) -> String {
        let mut length = 0usize;
        let mut shift = 0u32;
        loop {
            let byte = self.take(1)[0];
            length |= ((byte & 0x7f) as usize) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            assert!(shift < 35, "bad 7-bit string length in OEX1 state");
        }
        String::from_utf8_lossy(self.take(length)).into_owned()
    }
}

#[derive(Default, Debug)]
struct PerfAutoState {
    attached_anim: u32,
    pending_anim: u32,
    anim_entry_bytes: usize,
    attached_bullet: u32,
    pending_bullet: u32,
    bullet_entry_bytes: usize,
    attached_sw: u32,
    pending_sw: u32,
}

fn perf_read_script_manager(cursor: &mut PerfCursor<'_>) -> (u32, u32, usize) {
    assert_eq!(cursor.u32(), 3, "ScriptManager state version");
    let _faulted = cursor.u32();
    let attached = cursor.u32();
    let start = cursor.pos;
    for _ in 0..attached {
        let _handle = cursor.u64();
        let _id = cursor.binary_string();
        let length = cursor.u32() as usize;
        cursor.take(length);
    }
    let entry_bytes = cursor.pos - start;
    let pending = cursor.u32();
    for _ in 0..pending {
        let _handle = cursor.u64();
        let _id = cursor.binary_string();
        let length = cursor.u32() as usize;
        cursor.take(length);
    }
    (attached, pending, entry_bytes)
}

fn perf_parse_auto_state(state: &[u8]) -> Option<PerfAutoState> {
    let mut offset = 0usize;
    let mut parsed = None;
    while offset + 8 <= state.len() {
        let length = u64::from_le_bytes(state[offset..offset + 8].try_into().ok()?) as usize;
        offset += 8;
        if offset + length > state.len() {
            return None;
        }
        let runtime = &state[offset..offset + length];
        offset += length;
        if runtime.len() < 4 || &runtime[..4] != b"OEX1" {
            continue;
        }
        let mut cursor = PerfCursor { bytes: runtime, pos: 4 };
        assert_eq!(cursor.u32(), 1, "OEX1 version");
        let components = cursor.u32() as usize;
        for _ in 0..components {
            let _id = cursor.binary_string();
            let _version = cursor.binary_string();
            let _schema = cursor.u32();
            let component_state = cursor.u32() as usize;
            cursor.take(component_state);
        }
        assert_eq!(cursor.u32(), 1, "auto-host trailer version");
        let (attached_anim, pending_anim, anim_entry_bytes) =
            perf_read_script_manager(&mut cursor);
        let (attached_bullet, pending_bullet, bullet_entry_bytes) =
            perf_read_script_manager(&mut cursor);
        let (attached_sw, pending_sw, _sw_entry_bytes) =
            perf_read_script_manager(&mut cursor);
        assert_eq!(cursor.pos, runtime.len(), "auto-host trailer consumed the runtime state");
        parsed = Some(PerfAutoState {
            attached_anim,
            pending_anim,
            anim_entry_bytes,
            attached_bullet,
            pending_bullet,
            bullet_entry_bytes,
            attached_sw,
            pending_sw,
        });
    }
    parsed
}

/// Spawn one real `AnimClass` object through the engine's producer path.
/// `index` only spreads positions over the 28x28 arena cells.
fn perf_spawn_anim(
    sim: &mut crate::sim::world::Simulation,
    rules: &crate::rules::ruleset::RuleSet,
    type_id: crate::sim::intern::InternedId,
    index: usize,
    looping: bool,
) {
    use crate::sim::anim_class::AnimWorldCoord;
    use crate::sim::components::AnimClassSpawnDescriptor;
    // Keep every synthetic object inside the arena's In_Bounds diamond
    // (`OPEN_PLAYFIELD` base 20 / height 20: 21 <= x+y <= 60 and
    // |x-y| < 20): cells (11..=28, 11..=28) satisfy it.
    let col = 11 + (index % 18) as u16;
    let row = 11 + ((index / 18) % 18) as u16;
    let mut descriptor = AnimClassSpawnDescriptor::new(
        type_id,
        col,
        row,
        crate::util::fixed_math::SIM_ZERO,
        crate::util::fixed_math::SIM_ZERO,
        0,
    );
    descriptor.loop_count = if looping { -1 } else { 1 };
    descriptor.draw_flags = 0x600;
    let world = AnimWorldCoord {
        x: i32::from(col) * 256 + 128,
        y: i32::from(row) * 256 + 128,
        z: 0,
    };
    sim.spawn_anim_at_world(rules, descriptor, world)
        .expect("perf anim spawns through spawn_anim_at_world");
}

/// Admit one in-flight `BulletClass` through `Simulation::admit_projectile`
/// (the same admission path firing uses after target resolution). Slow
/// straight flight over 27 cells keeps bullets live for the whole run.
fn perf_spawn_bullet(
    sim: &mut crate::sim::world::Simulation,
    type_id: crate::sim::intern::InternedId,
    warhead: crate::sim::intern::InternedId,
    source_id: u64,
    index: usize,
) {
    use crate::sim::projectile::{
        ProjectileCollisionPolicy, ProjectileCoord, ProjectilePayload, ProjectileSpawn,
        ProjectileTarget, ProjectileTrajectory, ProjectileVelocity, ProjectileVisualState,
        TargetExpiryPolicy,
    };
    // 14 lanes inside the In_Bounds diamond; origin cell (12, 10..=23)
    // and target cell (29, 10..=23) are both valid and the measured
    // flight (speed 10) never approaches the target within the run.
    let lane = (index % 14) as u16;
    let row = 10 + lane;
    let y = i32::from(row) * 256 + 128;
    let spawn = ProjectileSpawn {
        native_unique_id: 0,
        line_trail: None,
        flat: false,
        source_id,
        // Airborne synthetic in-flight bullet (above the ground-impact
        // plane), like the engine's guided-flight fixtures. Speed 10
        // avoids the native low-speed ground-impact gate (<10 while
        // old_height <10), and the target is >440 ticks away while a
        // default run is 312 ticks, so the bullet stays in flight.
        origin: ProjectileCoord::new(12 * 256 + 128, y, 1000),
        target: ProjectileTarget::Cell { rx: 29, ry: row },
        initial_target_position: ProjectileCoord::new(29 * 256, y, 0),
        payload: ProjectilePayload::new(10, warhead, Some(type_id), false),
        speed_leptons_per_frame: 10,
        velocity: ProjectileVelocity::new(10, 0, 0),
        trajectory: ProjectileTrajectory::Straight,
        guidance: None,
        visual: ProjectileVisualState::new(0, 0, 0),
        arm_frames: 0,
        fuse_frames: None,
        ranged_fuse: false,
        tracks_target: false,
        target_expiry: TargetExpiryPolicy::Expire,
        collision: ProjectileCollisionPolicy::NONE,
    };
    let stable_id = sim.substrate.allocate_stable_id();
    let admitted = sim.admit_projectile(stable_id, spawn);
    assert_eq!(admitted, stable_id, "admitted bullet identity");
}

/// Test-local naive accept-all baseline: this is `dispatch_subject_hook`'s
/// per-runtime body (hash, WorldGuard/with_state, accepts_subject, managed
/// dispatch) executed for every object/hook WITHOUT the engine's
/// auto-script catalog gating. Clearly not the production gated path.
fn perf_naive_dispatch_subject(
    sim: &mut crate::sim::world::Simulation,
    rules: &crate::rules::ruleset::RuleSet,
    hook: u32,
    subject: u64,
) {
    let type_hash = super::subject_type_name_hash(sim, hook, subject);
    super::dispatch_with_world(sim, rules, |state| {
        let mut payload = super::SubjectHookPayload { subject };
        for runtime in &state.runtimes {
            if !runtime.accepts_subject(hook, type_hash) {
                continue;
            }
            let mut call = super::OreoHookCall {
                hook_id: hook,
                payload_size: std::mem::size_of::<super::SubjectHookPayload>() as u32,
                payload: (&mut payload as *mut super::SubjectHookPayload)
                    .cast::<std::ffi::c_void>(),
                reserved0: type_hash,
                ..super::OreoHookCall::default()
            };
            let status = runtime.dispatch_call(&mut call);
            assert_eq!(status, 0, "naive dispatch hook {hook} status {status}");
        }
    });
}

fn perf_run_anim(
    label: &str,
    mode: &str,
    n: usize,
    pct: usize,
    warmup: usize,
    ticks: usize,
    rounds: usize,
) {
    use crate::rules::ruleset::RuleSet;
    use crate::sim::world::Simulation;
    assert!(pct <= 100, "scripted percent");
    assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
    let is_scripts = mode == "scripts";
    let rules: RuleSet = perf_rules_anim(20, true, true);
    let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00A1);
    let fire = sim.interner.intern("FIRE");
    let glow = sim.interner.intern("GLOW");
    let scripted_n = n * pct / 100;
    for index in 0..n {
        let type_id = if index < scripted_n { fire } else { glow };
        perf_spawn_anim(&mut sim, &rules, type_id, index, true);
    }
    assert_eq!(sim.substrate.anims.len(), n, "all anims spawned");

    let mut warmup_ms = Vec::with_capacity(warmup);
    for warmup_index in 0..warmup {
        let started = std::time::Instant::now();
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        warmup_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if warmup_index == 0 && is_scripts {
            assert!(
                super::has_loaded_runtime(),
                "ScriptsCategories pack loaded by the first warmup tick"
            );
        }
    }
    let loaded = super::has_loaded_runtime();
    let state = super::state_bytes();
    let state_len = state.as_ref().map_or(0, Vec::len);
    let parsed = state.as_deref().and_then(perf_parse_auto_state);
    if is_scripts {
        assert!(loaded, "pack loaded before measuring");
        let counts = parsed.as_ref().expect("OEX1 auto-host state parsed");
        assert_eq!(
            counts.attached_anim as usize, scripted_n,
            "state must report exactly the scripted anims attached"
        );
        assert_eq!(counts.attached_bullet, 0, "no bullet scripts in anim run");
        assert_eq!(counts.attached_sw, 0, "no superweapon scripts in anim run");
        assert_eq!(counts.pending_anim, 0, "no pending anim scripts");
    } else {
        assert!(!loaded, "no-runtime baseline must not load a runtime");
    }
    assert_eq!(sim.substrate.anims.len(), n, "all anims alive after warmup");

    let credits_start = perf_credits(&sim);
    let mut round_ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let credit_before = perf_credits(&sim);
        let started = std::time::Instant::now();
        for _ in 0..ticks {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if is_scripts {
            let expected_round = scripted_n as i64 * 10 * ticks as i64;
            assert_eq!(
                perf_credits(&sim) - credit_before,
                expected_round,
                "steady-state AnimTracker must pay +10 once per scripted anim per tick"
            );
        }
    }
    let credits_delta = perf_credits(&sim) - credits_start;
    let live_end = sim.substrate.anims.len();
    assert_eq!(live_end, n, "all anims still alive after timed rounds");
    let state_end = super::state_bytes();
    let parsed_end = state_end.as_deref().and_then(perf_parse_auto_state);
    let expected_credits = if is_scripts {
        scripted_n as i64 * 10 * ticks as i64 * rounds as i64
    } else {
        0
    };
    let updates_observed = if is_scripts {
        Some((credits_delta / 10) as u64)
    } else {
        None
    };
    let expected_updates = if is_scripts {
        Some((scripted_n * ticks * rounds) as u64)
    } else {
        None
    };
    if is_scripts {
        assert_eq!(credits_delta, expected_credits, "total steady-state credits");
        let end_counts = parsed_end.as_ref().expect("OEX1 state after rounds");
        assert_eq!(
            end_counts.attached_anim as usize, scripted_n,
            "attached anim scripts at end of rounds"
        );
    }
    let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
    let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
    let min_us_per_obj = if n > 0 {
        min_ms / ticks as f64 * 1000.0 / n as f64
    } else {
        0.0
    };
    println!(
        "anim_perf: label={label} family=anim mode={mode} n={n} scripted_pct={pct} ticks={ticks} warmup={warmup} rounds={rounds} \
         min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
         us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms={} loaded={loaded} \
         attached_anim={} attached_bullet={} attached_sw={} pending_anim={} pending_bullet={} state_len={state_len} \
         anim_entry_bytes={} bullet_entry_bytes={} credits_delta={credits_delta} expected_credits={expected_credits} \
         updates_observed={} expected_updates={} live_end={live_end} caps=0x{:x} serial_hooks={} auto_binds={}",
        perf_join(&round_ms),
        perf_join(&warmup_ms),
        perf_opt(parsed.as_ref().map(|c| c.attached_anim)),
        perf_opt(parsed.as_ref().map(|c| c.attached_bullet)),
        perf_opt(parsed.as_ref().map(|c| c.attached_sw)),
        perf_opt(parsed.as_ref().map(|c| c.pending_anim)),
        perf_opt(parsed.as_ref().map(|c| c.pending_bullet)),
        perf_opt(parsed.as_ref().map(|c| c.anim_entry_bytes)),
        perf_opt(parsed.as_ref().map(|c| c.bullet_entry_bytes)),
        perf_opt(updates_observed),
        perf_opt(expected_updates),
        super::hook_capability_mask(),
        super::serial_object_hooks_active(&rules),
        super::runtime_binds_auto_any(&[8, 9, 10, 11]),
    );
}

fn perf_run_bullet(
    label: &str,
    mode: &str,
    n: usize,
    pct: usize,
    warmup: usize,
    ticks: usize,
    rounds: usize,
) {
    use crate::rules::ruleset::RuleSet;
    use crate::sim::world::Simulation;
    assert!(pct <= 100, "scripted percent");
    assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
    let is_scripts = mode == "scripts";
    let is_permissive = mode == "permissive";
    let rules: RuleSet = perf_rules_bullet();
    let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00B1);
    let shell = sim.interner.intern("Shell");
    let fake = sim.interner.intern("FakeBullet");
    let ap = sim.interner.intern("AP");
    // A real Russian firer entity is retained by every bullet: the
    // ordinary BulletClass ground-impact arm treats a sourceless bullet
    // as an impact, while a fired bullet (live source) keeps flying.
    let source_id = sim
        .spawn_object("MTNK", "Russians", 5, 16, 0, &rules)
        .expect("bullet perf source tank spawns");
    let scripted_n = if is_scripts { n * pct / 100 } else { 0 };
    for index in 0..n {
        let type_id = if index < scripted_n { shell } else { fake };
        perf_spawn_bullet(&mut sim, type_id, ap, source_id, index);
    }
    assert_eq!(sim.projectiles.len(), n, "all bullets admitted");

    let mut warmup_ms = Vec::with_capacity(warmup);
    for warmup_index in 0..warmup {
        let started = std::time::Instant::now();
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        warmup_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if warmup_index == 0 && is_scripts {
            assert!(
                super::has_loaded_runtime(),
                "ScriptsCategories pack loaded by the first warmup tick"
            );
        }
    }
    let loaded = super::has_loaded_runtime();
    let state = super::state_bytes();
    let state_len = state.as_ref().map_or(0, Vec::len);
    let parsed = if is_scripts || mode == "none" {
        state.as_deref().and_then(perf_parse_auto_state)
    } else {
        None
    };
    if is_scripts {
        assert!(loaded, "pack loaded before measuring");
        let counts = parsed.as_ref().expect("OEX1 auto-host state parsed");
        assert_eq!(
            counts.attached_bullet as usize, scripted_n,
            "state must report exactly the scripted bullets attached"
        );
        assert_eq!(counts.attached_anim, 0, "no anim scripts in bullet run");
        assert_eq!(counts.attached_sw, 0, "no superweapon scripts in bullet run");
        assert_eq!(counts.pending_bullet, 0, "no pending bullet scripts");
    } else if is_permissive {
        assert!(loaded, "permissive pack loaded");
    } else {
        assert!(!loaded, "no-runtime baseline must not load a runtime");
    }
    let live_warm = sim.projectiles.len();
    assert_eq!(live_warm, n, "all bullets alive after warmup");
    assert_eq!(
        sim.projectiles.iter().filter(|(_, bullet)| bullet.in_logic_vector()).count(),
        n,
        "all admitted bullets are logic members"
    );

    let credits_start = perf_credits(&sim);
    let mut round_ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let credit_before = perf_credits(&sim);
        let started = std::time::Instant::now();
        for _ in 0..ticks {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if is_scripts {
            let expected_round = scripted_n as i64 * 20 * ticks as i64;
            assert_eq!(
                perf_credits(&sim) - credit_before,
                expected_round,
                "steady-state BulletTracker must pay +20 once per scripted bullet per tick"
            );
        }
    }
    let credits_delta = perf_credits(&sim) - credits_start;
    let live_end = sim.projectiles.len();
    assert_eq!(live_end, n, "all bullets still in flight after timed rounds");
    let state_end = super::state_bytes();
    let parsed_end = state_end.as_deref().and_then(perf_parse_auto_state);
    let expected_credits = if is_scripts {
        scripted_n as i64 * 20 * ticks as i64 * rounds as i64
    } else {
        0
    };
    let updates_observed = if is_scripts {
        Some((credits_delta / 20) as u64)
    } else {
        None
    };
    let expected_updates = if is_scripts {
        Some((scripted_n * ticks * rounds) as u64)
    } else {
        None
    };
    if is_scripts {
        assert_eq!(credits_delta, expected_credits, "total steady-state credits");
        let end_counts = parsed_end.as_ref().expect("OEX1 state after rounds");
        assert_eq!(
            end_counts.attached_bullet as usize, scripted_n,
            "attached bullet scripts at end of rounds"
        );
    }
    let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
    let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
    let min_us_per_obj = if n > 0 {
        min_ms / ticks as f64 * 1000.0 / n as f64
    } else {
        0.0
    };
    let reported_state_parsed = if is_scripts || mode == "none" { parsed.as_ref() } else { None };
    println!(
        "anim_perf: label={label} family=bullet mode={mode} n={n} scripted_pct={pct} ticks={ticks} warmup={warmup} rounds={rounds} \
         min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
         us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms={} loaded={loaded} \
         attached_anim={} attached_bullet={} attached_sw={} pending_anim={} pending_bullet={} state_len={state_len} \
         anim_entry_bytes={} bullet_entry_bytes={} credits_delta={credits_delta} expected_credits={expected_credits} \
         updates_observed={} expected_updates={} live_end={live_end} in_logic_end={} caps=0x{:x} serial_hooks={} auto_binds={}",
        perf_join(&round_ms),
        perf_join(&warmup_ms),
        perf_opt(reported_state_parsed.map(|c| c.attached_anim)),
        perf_opt(reported_state_parsed.map(|c| c.attached_bullet)),
        perf_opt(reported_state_parsed.map(|c| c.attached_sw)),
        perf_opt(reported_state_parsed.map(|c| c.pending_anim)),
        perf_opt(reported_state_parsed.map(|c| c.pending_bullet)),
        perf_opt(reported_state_parsed.map(|c| c.anim_entry_bytes)),
        perf_opt(reported_state_parsed.map(|c| c.bullet_entry_bytes)),
        perf_opt(updates_observed),
        perf_opt(expected_updates),
        sim.projectiles.iter().filter(|(_, bullet)| bullet.in_logic_vector()).count(),
        super::hook_capability_mask(),
        super::serial_object_hooks_active(&rules),
        super::runtime_binds_auto_any(&[8, 9, 10, 11]),
    );
}

fn perf_run_naive_anim(
    label: &str,
    n: usize,
    warmup: usize,
    ticks: usize,
    rounds: usize,
) {
    use crate::rules::ruleset::RuleSet;
    use crate::sim::world::Simulation;
    assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
    let rules: RuleSet = perf_rules_anim(20, true, true);
    let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00A2);
    let glow = sim.interner.intern("GLOW");
    for index in 0..n {
        perf_spawn_anim(&mut sim, &rules, glow, index, true);
    }
    assert_eq!(sim.substrate.anims.len(), n, "all GLOW anims spawned");
    for _ in 0..warmup {
        sim.advance_tick(&[], Some(&rules), None, None, 33);
    }
    assert!(super::has_loaded_runtime(), "ScriptsCategories pack loaded for naive baseline");
    let counts = super::state_bytes()
        .as_deref()
        .and_then(perf_parse_auto_state)
        .expect("OEX1 state in naive mode");
    assert_eq!(counts.attached_anim, 0, "all-GLOW naive run has no engine-attached scripts");
    let ids: Vec<u64> = sim.substrate.anims.iter().map(|(&id, _)| id).collect();
    assert_eq!(ids.len(), n, "naive loop reaches every anim");
    let credits_start = perf_credits(&sim);
    let mut round_ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let started = std::time::Instant::now();
        for _ in 0..ticks {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            for &id in &ids {
                perf_naive_dispatch_subject(&mut sim, &rules, 8, id);
                perf_naive_dispatch_subject(&mut sim, &rules, 9, id);
            }
        }
        round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let credits_delta = perf_credits(&sim) - credits_start;
    assert_eq!(credits_delta, 0, "unscripted GLOW must not pay AnimTracker credits");
    assert_eq!(sim.substrate.anims.len(), n, "all anims alive after naive rounds");
    let end_counts = super::state_bytes()
        .as_deref()
        .and_then(perf_parse_auto_state)
        .expect("OEX1 state after naive rounds");
    assert_eq!(end_counts.attached_anim, 0, "naive dispatch on GLOW attaches no scripts");
    let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
    let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
    let min_us_per_obj = if n > 0 {
        min_ms / ticks as f64 * 1000.0 / n as f64
    } else {
        0.0
    };
    println!(
        "anim_perf: label={label} family=anim mode=naive n={n} scripted_pct=0 ticks={ticks} warmup={warmup} rounds={rounds} \
         min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
         us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms=na loaded=true \
         attached_anim=0 attached_bullet=0 attached_sw=0 pending_anim=0 pending_bullet=0 state_len={} \
         anim_entry_bytes=0 bullet_entry_bytes=0 credits_delta=0 expected_credits=0 \
         updates_observed=0 expected_updates=0 live_end={} naive_forced_hooks_per_anim=2 caps=0x{:x} serial_hooks={} auto_binds={}",
        perf_join(&round_ms),
        super::state_bytes().as_ref().map_or(0, Vec::len),
        sim.substrate.anims.len(),
        super::hook_capability_mask(),
        super::serial_object_hooks_active(&rules),
        super::runtime_binds_auto_any(&[8, 9, 10, 11]),
    );
}

fn perf_run_naive_bullet(
    label: &str,
    n: usize,
    warmup: usize,
    ticks: usize,
    rounds: usize,
) {
    use crate::rules::ruleset::RuleSet;
    use crate::sim::world::Simulation;
    assert!(warmup >= 3 && ticks >= 1 && rounds >= 1, "steady-state timing parameters");
    let rules: RuleSet = perf_rules_bullet();
    let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00B2);
    let fake = sim.interner.intern("FakeBullet");
    let ap = sim.interner.intern("AP");
    let source_id = sim
        .spawn_object("MTNK", "Russians", 5, 16, 0, &rules)
        .expect("naive bullet perf source tank spawns");
    for index in 0..n {
        perf_spawn_bullet(&mut sim, fake, ap, source_id, index);
    }
    assert_eq!(sim.projectiles.len(), n, "all FakeBullet bullets admitted");
    for _ in 0..warmup {
        sim.advance_tick(&[], Some(&rules), None, None, 33);
    }
    assert!(super::has_loaded_runtime(), "ScriptsCategories pack loaded for naive baseline");
    let counts = super::state_bytes()
        .as_deref()
        .and_then(perf_parse_auto_state)
        .expect("OEX1 state in naive bullet mode");
    assert_eq!(counts.attached_bullet, 0, "all-FakeBullet naive run has no engine-attached scripts");
    let ids: Vec<u64> = sim.projectiles.iter().map(|(&id, _)| id).collect();
    assert_eq!(ids.len(), n, "naive loop reaches every bullet");
    let credits_start = perf_credits(&sim);
    let mut round_ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let started = std::time::Instant::now();
        for _ in 0..ticks {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
            for &id in &ids {
                perf_naive_dispatch_subject(&mut sim, &rules, 10, id);
                perf_naive_dispatch_subject(&mut sim, &rules, 11, id);
            }
        }
        round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let credits_delta = perf_credits(&sim) - credits_start;
    assert_eq!(credits_delta, 0, "unscripted FakeBullet must not pay BulletTracker credits");
    assert_eq!(sim.projectiles.len(), n, "all bullets alive after naive rounds");
    let end_counts = super::state_bytes()
        .as_deref()
        .and_then(perf_parse_auto_state)
        .expect("OEX1 state after naive bullet rounds");
    assert_eq!(end_counts.attached_bullet, 0, "naive dispatch on FakeBullet attaches no scripts");
    let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
    let us_per_obj = if n > 0 { ms_per_tick * 1000.0 / n as f64 } else { 0.0 };
    let min_us_per_obj = if n > 0 {
        min_ms / ticks as f64 * 1000.0 / n as f64
    } else {
        0.0
    };
    println!(
        "anim_perf: label={label} family=bullet mode=naive n={n} scripted_pct=0 ticks={ticks} warmup={warmup} rounds={rounds} \
         min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
         us_per_obj_tick={us_per_obj:.4} min_us_per_obj_tick={min_us_per_obj:.4} round_ms={} warmup_ms=na loaded=true \
         attached_anim=0 attached_bullet=0 attached_sw=0 pending_anim=0 pending_bullet=0 state_len={} \
         anim_entry_bytes=0 bullet_entry_bytes=0 credits_delta=0 expected_credits=0 \
         updates_observed=0 expected_updates=0 live_end={} in_logic_end={} naive_forced_hooks_per_obj=2 caps=0x{:x} serial_hooks={} auto_binds={}",
        perf_join(&round_ms),
        super::state_bytes().as_ref().map_or(0, Vec::len),
        sim.projectiles.len(),
        sim.projectiles.iter().filter(|(_, bullet)| bullet.in_logic_vector()).count(),
        super::hook_capability_mask(),
        super::serial_object_hooks_active(&rules),
        super::runtime_binds_auto_any(&[8, 9, 10, 11]),
    );
}

/// Real spawn/expire churn for short-lived scripted FIRE anims: each tick
/// queues `births_per_tick` real anims and advances the engine; every anim
/// expires, is swept by FrameEnd and pays AnimTracker's +1 attach,
/// +10/update and +100 remove. The credits identity reconstructs the
/// exact number of observed updates, proving every birth attached/updated
/// and was removed. `mode=none` runs the same spawn/advance workload
/// without a runtime for engine-cost subtraction.
fn perf_run_churn(
    label: &str,
    mode: &str,
    births_per_tick: usize,
    warmup: usize,
    ticks: usize,
) {
    use crate::rules::ruleset::RuleSet;
    use crate::sim::world::Simulation;
    assert!(births_per_tick >= 1 && warmup >= 8 && ticks >= 1, "churn parameters");
    let is_scripts = mode == "scripts";
    let rules: RuleSet = perf_rules_anim(4, false, true);
    let mut sim: Simulation = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00C1);
    let fire = sim.interner.intern("FIRE");
    let credits_start = perf_credits(&sim);
    let mut next_index = 0usize;
    let mut warmup_ms = Vec::with_capacity(warmup);
    for warmup_index in 0..warmup {
        let started = std::time::Instant::now();
        for _ in 0..births_per_tick {
            perf_spawn_anim(&mut sim, &rules, fire, next_index, false);
            next_index += 1;
        }
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        warmup_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        if warmup_index == 0 && is_scripts {
            assert!(super::has_loaded_runtime(), "pack loaded during churn warmup");
        }
    }
    let loaded = super::has_loaded_runtime();
    if is_scripts {
        assert!(loaded, "pack loaded before churn measurement");
    } else {
        assert!(!loaded, "churn baseline must not load a runtime");
    }
    let mut tick_ms = Vec::with_capacity(ticks);
    let mut peak_live = sim.substrate.anims.len();
    for _ in 0..ticks {
        let started = std::time::Instant::now();
        for _ in 0..births_per_tick {
            perf_spawn_anim(&mut sim, &rules, fire, next_index, false);
            next_index += 1;
        }
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        tick_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        peak_live = peak_live.max(sim.substrate.anims.len());
    }
    let births = next_index as i64;
    let mut drain_ticks = 0usize;
    let mut drain_ms = 0.0f64;
    loop {
        let attached_remaining = if is_scripts {
            super::state_bytes()
                .as_deref()
                .and_then(perf_parse_auto_state)
                .map_or(usize::MAX, |counts| counts.attached_anim as usize)
        } else {
            0
        };
        if sim.substrate.anims.len() == 0 && attached_remaining == 0 {
            break;
        }
        assert!(
            drain_ticks < 64,
            "churn drain exceeded 64 ticks: anims={} attached={attached_remaining}",
            sim.substrate.anims.len()
        );
        let started = std::time::Instant::now();
        sim.advance_tick(&[], Some(&rules), None, None, 33);
        drain_ms += started.elapsed().as_secs_f64() * 1000.0;
        drain_ticks += 1;
    }
    let credits_delta = perf_credits(&sim) - credits_start;
    let final_state = super::state_bytes();
    let final_counts = final_state.as_deref().and_then(perf_parse_auto_state);
    let (min_ms, median_ms, max_ms, _ms_per_tick) = perf_stats(&tick_ms, 1);
    let mean_ms = tick_ms.iter().sum::<f64>() / tick_ms.len() as f64;
    let total_ms = tick_ms.iter().sum::<f64>();
    let (_w_min, w_median, _w_max, _w_tick) = perf_stats(&warmup_ms, 1);
    if is_scripts {
        let counts = final_counts.as_ref().expect("OEX1 state after churn drain");
        assert_eq!(counts.attached_anim, 0, "all churn anim scripts swept");
        assert_eq!(counts.pending_anim, 0, "no pending churn anim scripts");
        let derived = credits_delta - 101 * births;
        assert!(
            derived >= 0 && derived % 10 == 0,
            "credits {credits_delta} must decompose into {births}*(+1 attach +100 remove) + 10*updates"
        );
        let updates = derived / 10;
        assert!(
            updates >= births && updates <= births * 8,
            "churn updates {updates} per {births} births outside one-loop lifetime bounds"
        );
        let expected_credits = 101 * births + 10 * updates;
        assert_eq!(credits_delta, expected_credits, "churn credit identity");
        println!(
            "anim_perf: label={label} family=churn mode=scripts births={births} births_per_tick={births_per_tick} \
             warmup={warmup} ticks={ticks} updates={updates} updates_per_birth={:.3} credits_delta={credits_delta} \
             expected_credits={expected_credits} attached_final={} peak_live={peak_live} loaded={loaded} \
             min_ms={min_ms:.4} median_ms={median_ms:.4} mean_ms={mean_ms:.4} max_ms={max_ms:.4} total_ms={total_ms:.4} \
             ms_per_tick={median_ms:.4} ms_per_birth={:.5} drain_ticks={drain_ticks} drain_ms={drain_ms:.4} \
             warmup_median_ms={w_median:.4} warmup_ms={} tick_ms={} state_len={} caps=0x{:x} serial_hooks={} auto_binds={}",
            updates as f64 / births as f64,
            counts.attached_anim,
            median_ms / births_per_tick as f64,
            perf_join(&warmup_ms),
            perf_join(&tick_ms),
            final_state.as_ref().map_or(0, Vec::len),
            super::hook_capability_mask(),
            super::serial_object_hooks_active(&rules),
            super::runtime_binds_auto_any(&[8, 9, 10, 11]),
        );
    } else {
        assert_eq!(sim.substrate.anims.len(), 0, "all baseline anims expired");
        println!(
            "anim_perf: label={label} family=churn mode=none births={births} births_per_tick={births_per_tick} \
             warmup={warmup} ticks={ticks} updates=na updates_per_birth=na credits_delta=0 expected_credits=0 \
             attached_final=na peak_live={peak_live} loaded={loaded} min_ms={min_ms:.4} median_ms={median_ms:.4} \
             mean_ms={mean_ms:.4} max_ms={max_ms:.4} total_ms={total_ms:.4} ms_per_tick={median_ms:.4} \
             ms_per_birth={:.5} drain_ticks={drain_ticks} drain_ms={drain_ms:.4} warmup_median_ms={w_median:.4} \
             warmup_ms={} tick_ms={} state_len=0 caps=0x0 serial_hooks=false auto_binds=false",
            median_ms / births_per_tick as f64,
            perf_join(&warmup_ms),
            perf_join(&tick_ms),
        );
    }
}

/// 48 MTNK x `ticks` with `separate_turn_streams(true)` for the T7
/// serial-pass comparison: none / FrameOnly / ScriptsCategories on rules
/// with zero Anim or Bullet `Scripts=` entries. Reports the loaded
/// capability mask and the auto-serial predicate so the wall time cannot
/// be misread as an auto-only-pack measurement when the sample's driver
/// component also binds TechnoUpdate.
fn perf_run_tanks(
    label: &str,
    mode: &str,
    warmup: usize,
    ticks: usize,
    rounds: usize,
) {
    use crate::rules::ruleset::RuleSet;
    let rules: RuleSet = perf_rules_tanks();
    let mut sim = crate::sim::arena_fixture::rival_arena(&rules, 0x7055_0054_00D1);
    sim.separate_turn_streams(true);
    for y in 0..6u16 {
        for x in 0..8u16 {
            sim.spawn_object("MTNK", "Americans", 2 + x * 3, 2 + y * 4, 0, &rules)
                .expect("tank perf unit spawns");
        }
    }
    for _ in 0..warmup {
        sim.advance_tick(&[], Some(&rules), None, None, 33);
    }
    let loaded = super::has_loaded_runtime();
    if mode == "none" {
        assert!(!loaded, "tank baseline must not load a runtime");
    } else {
        assert!(loaded, "tank pack loaded");
    }
    let mut round_ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let started = std::time::Instant::now();
        for _ in 0..ticks {
            sim.advance_tick(&[], Some(&rules), None, None, 33);
        }
        round_ms.push(started.elapsed().as_secs_f64() * 1000.0);
    }
    let (min_ms, median_ms, max_ms, ms_per_tick) = perf_stats(&round_ms, ticks);
    let rules_any_anim = rules.any_scripts_of_kind(1);
    let rules_any_bullet = rules.any_scripts_of_kind(2);
    let auto_serial_term = super::runtime_binds_auto_any(&[8, 9, 10, 11])
        && (rules_any_anim || rules_any_bullet);
    println!(
        "anim_perf: label={label} family=tanks mode={mode} n=48 ticks={ticks} warmup={warmup} rounds={rounds} \
         min_ms={min_ms:.4} median_ms={median_ms:.4} max_ms={max_ms:.4} ms_per_tick={ms_per_tick:.5} \
         round_ms={} loaded={loaded} caps=0x{:x} serial_hooks={} low_anim_hooks={} auto_anim_hooks={} \
         binds_frame_end={} binds_techno_update={} rules_any_anim_scripts={rules_any_anim} \
         rules_any_bullet_scripts={rules_any_bullet} auto_serial_term={auto_serial_term}",
        perf_join(&round_ms),
        super::hook_capability_mask(),
        super::serial_object_hooks_active(&rules),
        super::runtime_binds_any_hook(&[8, 9, 10, 11]),
        super::runtime_binds_auto_any(&[8, 9, 10, 11]),
        super::runtime_binds_hook(1),
        super::runtime_binds_hook(6),
    );
    let _ = min_ms;
}

/// Round 54/58 opt-in Anim/Bullet `Scripts=` performance probe. This binary
/// returns immediately unless `OREO_ANIM_PERF_CASE` is set by
/// `bench-anim-scripts.ps1`. One process per cell: pack/runtime state is
/// process-static.
/// Env: CASE (non-empty opt-in), FAMILY=anim|bullet|churn|tanks,
/// MODE=none|scripts|naive|permissive|frameonly, PACK=path (all non-none),
/// LABEL, N, PCT, WARMUP, TICKS, ROUNDS.
pub fn run_from_env() {
    let Ok(case) = std::env::var("OREO_ANIM_PERF_CASE") else {
        return;
    };
    if case.trim().is_empty() {
        return;
    }
    let family = std::env::var("OREO_ANIM_PERF_FAMILY")
        .unwrap_or_else(|_| "anim".to_string())
        .trim()
        .to_lowercase();
    let mode = std::env::var("OREO_ANIM_PERF_MODE")
        .unwrap_or_else(|_| "none".to_string())
        .trim()
        .to_lowercase();
    let label = std::env::var("OREO_ANIM_PERF_LABEL").unwrap_or_else(|_| case.trim().to_string());
    let n = perf_env_usize("OREO_ANIM_PERF_N", if family == "churn" { 100 } else { 1000 });
    let pct = perf_env_usize("OREO_ANIM_PERF_PCT", 0);
    let warmup = perf_env_usize("OREO_ANIM_PERF_WARMUP", 12);
    let ticks = perf_env_usize("OREO_ANIM_PERF_TICKS", 60);
    let rounds = perf_env_usize("OREO_ANIM_PERF_ROUNDS", 5);
    unsafe {
        std::env::remove_var("OREO_NATIVE_EXTENSIONS_MANIFEST");
        std::env::remove_var("OREO_NATIVE_EXTENSIONS_MODS_DIR");
        if mode == "none" {
            // Explicitly empty suppresses Mods auto-discovery too.
            std::env::set_var("OREO_NATIVE_EXTENSIONS", "");
        } else {
            let pack = std::env::var("OREO_ANIM_PERF_PACK")
                .unwrap_or_else(|_| panic!("OREO_ANIM_PERF_PACK required for mode {mode}"));
            assert!(!pack.trim().is_empty(), "OREO_ANIM_PERF_PACK must not be empty");
            std::env::set_var("OREO_NATIVE_EXTENSIONS", &pack);
        }
    }
    match (family.as_str(), mode.as_str()) {
        ("anim", "none") | ("anim", "scripts") => {
            perf_run_anim(&label, &mode, n, pct, warmup, ticks, rounds)
        }
        ("anim", "naive") => {
            assert_eq!(pct, 0, "naive Anim baseline is for unscripted GLOW only");
            perf_run_naive_anim(&label, n, warmup, ticks, rounds)
        }
        ("bullet", "none") | ("bullet", "scripts") | ("bullet", "permissive") => {
            perf_run_bullet(&label, &mode, n, pct, warmup, ticks, rounds)
        }
        ("bullet", "naive") => {
            assert_eq!(pct, 0, "naive Bullet baseline is for unscripted FakeBullet only");
            perf_run_naive_bullet(&label, n, warmup, ticks, rounds)
        }
        ("churn", "none") | ("churn", "scripts") => perf_run_churn(&label, &mode, n, warmup, ticks),
        ("tanks", "none") | ("tanks", "scripts") | ("tanks", "permissive") | ("tanks", "frameonly") => {
            perf_run_tanks(&label, &mode, warmup, ticks, rounds)
        }
        (family, mode) => panic!("unsupported OREO_ANIM_PERF_FAMILY/MODE combination: {family}/{mode}"),
    }
}

//! Round 50 headless real-retail E2E harness for the Oreo C# extension layer.
//!
//! Uses only `vera20k-core`: `headless_scenario::load` opens the real retail
//! MIX archives (rules/art/CSF), loads a real map and constructs the real
//! simulation; `SimRuntime::advance_frame_for_tooling` runs real logic frames.
//! The extension loader lives in core (`sim::ext_native`), so setting
//! `OREO_NATIVE_EXTENSIONS=<pack.dll>` or
//! `OREO_NATIVE_EXTENSIONS_MANIFEST=<manifest.json>` makes this a real
//! game-data + real-core-frames E2E of the extension layer — without the
//! client-only render/font assets that block the root `vera20k` package.
//!
//! Output is one JSON object on stdout. `e2e-headless.ps1` runs baseline /
//! NativeAOT / CoreCLR configurations and asserts the extension changed the
//! state hash, ran hooks/1C commands on real lines, and both backends agree.
//!
//! Usage:
//!   ext-e2e --ra2-dir <...\Oreo\Game\Data> [--map 2peaks.map]
//!           [--seed 0x5EED0001] [--ticks 20]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use vera20k_core::assets::asset_manager::{AssetManager, MediaArchiveMode};
use vera20k_core::headless_scenario::{self, SIM_TICK_MS};
use vera20k_core::map::entities::EntityCategory;
use vera20k_core::skirmish_launch::{AiDifficulty, LaunchCountry};
use vera20k_core::sim::ext_native;

struct Args {
    ra2_dir: PathBuf,
    map: String,
    seed: u32,
    ticks: u32,
    mod_dir: Option<PathBuf>,
    extract_inis: Option<PathBuf>,
    opponents: u32,
}

fn parse_u32(text: &str) -> Result<u32, String> {
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid hex number {text}"))
    } else {
        text.parse::<u32>().map_err(|_| format!("invalid number {text}"))
    }
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        ra2_dir: std::env::var_os("RA2_DIR")
            .map(PathBuf::from)
            .unwrap_or_default(),
        map: "2peaks.map".to_string(),
        seed: 0x5EED_0001,
        ticks: 20,
        mod_dir: None,
        extract_inis: None,
        opponents: 0,
    };
    let mut argv = std::env::args().skip(1);
    while let Some(arg) = argv.next() {
        let mut value = || argv.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--ra2-dir" => args.ra2_dir = PathBuf::from(value()?),
            "--map" => args.map = value()?,
            "--seed" => args.seed = parse_u32(&value()?)?,
            "--ticks" => {
                args.ticks = value()?
                    .parse::<u32>()
                    .map_err(|_| "invalid --ticks".to_string())?;
            }
            "--mod-dir" => args.mod_dir = Some(PathBuf::from(value()?)),
            "--extract-inis" => args.extract_inis = Some(PathBuf::from(value()?)),
            "--opponents" => {
                args.opponents = value()?
                    .parse::<u32>()
                    .map_err(|_| "invalid --opponents".to_string())?;
                if args.opponents > 10 {
                    return Err("--opponents must be 0..=10 for the stock battle roster".to_string());
                }
            }
            other => return Err(format!("unrecognised argument {other}")),
        }
    }
    if args.ra2_dir.as_os_str().is_empty() {
        return Err("--ra2-dir (or RA2_DIR) must name the retail Game\\Data directory".to_string());
    }
    if args.ticks == 0 {
        return Err("--ticks must be positive".to_string());
    }
    Ok(args)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn json_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn house_credits(scenario: &headless_scenario::HeadlessScenario) -> Vec<(String, i64)> {
    let sim = scenario.sim();
    let mut rows = Vec::new();
    for owner in sim.houses().order() {
        let name = sim.interner().resolve(*owner).to_owned();
        let credits = sim
            .houses()
            .get(owner)
            .map_or(0, |house| i64::from(house.economy().credits()));
        rows.push((name, credits));
    }
    rows
}

/// Diagnostic read-out (public state only): per-house live SuperWeapon
/// instances that have been granted, are charging, or are ready.
fn superweapon_states_json(scenario: &headless_scenario::HeadlessScenario) -> String {
    let sim = scenario.sim();
    let frame = i32::try_from(sim.session().binary_frame()).unwrap_or(i32::MAX);
    let mut rows = Vec::new();
    for (owner, supers) in sim.super_weapons() {
        let house = sim.interner().resolve(*owner);
        for (type_id, instance) in supers {
            // Inactive constructors hold charge_start=0/charge_duration=0 and
            // ready_tick=-100; omit those untouched slots from the report.
            if !instance.is_active()
                && !instance.is_ready()
                && instance.charge_start_tick() == 0
                && instance.charge_duration() == 0
            {
                continue;
            }
            rows.push(format!(
                "{{\"house\":\"{}\",\"type\":\"{}\",\"active\":{},\"ready\":{},\"suspended\":{},\"charge_start\":{},\"charge_duration\":{},\"ready_tick\":{},\"remaining\":{}}}",
                json_escape(house),
                json_escape(sim.interner().resolve(*type_id)),
                instance.is_active(),
                instance.is_ready(),
                instance.is_suspended(),
                instance.charge_start_tick(),
                instance.charge_duration(),
                instance.ready_tick(),
                instance.charge_remaining(frame),
            ));
        }
    }
    format!("[{}]", rows.join(","))
}

/// Diagnostic read-out (public state only): live structures by owner/type.
fn structure_counts_json(scenario: &headless_scenario::HeadlessScenario) -> String {
    let sim = scenario.sim();
    let mut counts: BTreeMap<(String, String), u32> = BTreeMap::new();
    for entity in sim.entities().values_sorted() {
        if !matches!(entity.category(), EntityCategory::Structure) {
            continue;
        }
        let key = (
            sim.interner().resolve(entity.owner()).to_owned(),
            sim.interner().resolve(entity.type_ref()).to_owned(),
        );
        *counts.entry(key).or_insert(0) += 1;
    }
    let rows: Vec<String> = counts
        .into_iter()
        .map(|((house, ty), count)| {
            format!(
                "\"{}:{}\":{}",
                json_escape(&house),
                json_escape(&ty),
                count
            )
        })
        .collect();
    format!("{{{}}}", rows.join(","))
}

#[derive(Clone)]
struct SuperSnapshot {
    active: bool,
    ready: bool,
    charge_start: i32,
    ready_tick: i32,
    charge_duration: i32,
}

/// Diagnostic read-out (public state only): the active/charging/ready Super
/// instances snapshot after one tick. `SimFrameOutput` consumes the frame's
/// sound events inside `advance_frame_for_tooling`, so launches are observed
/// from the native Super state instead: `SuperClass::Launch` restarts the
/// recharge timer in the launch tick (`finish_click_fire` sets charge_start
/// to that frame), which is visible here without touching engine code.
fn superweapon_snapshot(
    sim: &vera20k_core::sim::world::Simulation,
) -> BTreeMap<(String, String), SuperSnapshot> {
    let mut snapshots = BTreeMap::new();
    for (owner, supers) in sim.super_weapons() {
        let house = sim.interner().resolve(*owner).to_owned();
        for (type_id, instance) in supers {
            if !instance.is_active() && instance.charge_start_tick() == 0 {
                continue;
            }
            snapshots.insert(
                (house.clone(), sim.interner().resolve(*type_id).to_owned()),
                SuperSnapshot {
                    active: instance.is_active(),
                    ready: instance.is_ready(),
                    charge_start: instance.charge_start_tick(),
                    ready_tick: instance.ready_tick(),
                    charge_duration: instance.charge_duration(),
                },
            );
        }
    }
    snapshots
}

fn observe_superweapon_transitions(
    previous: &mut BTreeMap<(String, String), SuperSnapshot>,
    current: &BTreeMap<(String, String), SuperSnapshot>,
    tick: u32,
    counts: &mut BTreeMap<&'static str, u32>,
    launches: &mut Vec<String>,
) {
    for ((house, ty), now) in current {
        let Some(before) = previous.get(&(house.clone(), ty.clone())) else {
            if now.active {
                *counts.entry("Activated").or_insert(0) += 1;
            }
            continue;
        };
        if !before.active && now.active {
            *counts.entry("Activated").or_insert(0) += 1;
        }
        if !before.ready && now.ready {
            *counts.entry("BecameReady").or_insert(0) += 1;
        }
        if before.ready && !now.ready {
            *counts.entry("LeftReady").or_insert(0) += 1;
        }
        if before.active
            && now.active
            && now.charge_start != before.charge_start
            && now.charge_start != 0
        {
            *counts.entry("LaunchObserved").or_insert(0) += 1;
            launches.push(format!(
                "{{\"observed_after_tick\":{},\"house\":\"{}\",\"type\":\"{}\",\"was_ready\":{},\"ready_tick\":{},\"previous_charge_start\":{},\"new_charge_start\":{},\"charge_duration\":{}}}",
                tick,
                json_escape(house),
                json_escape(ty),
                before.ready,
                now.ready_tick,
                before.charge_start,
                now.charge_start,
                now.charge_duration,
            ));
        }
    }
    *previous = current.clone();
}

fn superweapon_probe_json(
    counts: &BTreeMap<&'static str, u32>,
    launches: &[String],
) -> String {
    let count_rows: Vec<String> = counts
        .iter()
        .map(|(name, count)| format!("\"{name}\":{count}"))
        .collect();
    format!(
        "{{\"counts\":{{{}}},\"launches\":[{}]}}",
        count_rows.join(","),
        launches.join(",")
    )
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if let Some(dir) = &args.extract_inis {
        // Tooling helper for the real-data mod overlay E2E: extract the retail
        // rules/art roots so a test script can append `Scripts=` to real types
        // and pass the folder via `--mod-dir`.
        std::fs::create_dir_all(dir).map_err(|error| format!("create {}: {error}", dir.display()))?;
        let assets = AssetManager::new(&args.ra2_dir, MediaArchiveMode::STOCK_DIGITAL)
            .map_err(|error| format!("open retail MIX: {error}"))?;
        let mut written = Vec::new();
        for name in ["rulesmd.ini", "artmd.ini"] {
            let Some((data, source)) = assets.get_with_source(name) else {
                return Err(format!("retail archive has no {name}"));
            };
            let path = dir.join(name);
            std::fs::write(&path, &data).map_err(|error| format!("write {}: {error}", path.display()))?;
            written.push(format!("{name}:{} bytes from {source}", data.len()));
        }
        println!("{{\"tool\":\"ext-e2e-extract\",\"files\":[{}]}}", written.iter().map(|line| format!("\"{}\"", json_escape(line))).collect::<Vec<_>>().join(","));
        return Ok(());
    }
    let load_started = Instant::now();
    let opponents: Vec<(LaunchCountry, AiDifficulty)> = (0..args.opponents)
        .map(|index| {
            let country = match index % 4 {
                0 => LaunchCountry::Russia,
                1 => LaunchCountry::America,
                2 => LaunchCountry::France,
                _ => LaunchCountry::Iraq,
            };
            (country, AiDifficulty::Normal)
        })
        .collect();
    let mut scenario = if let Some(mod_dir) = &args.mod_dir {
        if opponents.is_empty() {
            headless_scenario::load_with_mod_folder_for_tooling(&args.ra2_dir, &args.map, args.seed, mod_dir)?
        } else {
            headless_scenario::load_with_mod_folder_and_opponents_for_tooling(&args.ra2_dir, &args.map, args.seed, mod_dir, &opponents)?
        }
    } else if opponents.is_empty() {
        headless_scenario::load(&args.ra2_dir, &args.map, args.seed)?
    } else {
        headless_scenario::load_session(&args.ra2_dir, &args.map, args.seed, headless_scenario::battle_session(&args.map, &opponents))?
    };
    let load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
    let loaded_runtime = ext_native::has_loaded_runtime();
    let caps = ext_native::hook_capability_mask();
    let binds_techno_update = ext_native::runtime_binds_hook(6);
    let binds_frame_end = ext_native::runtime_binds_hook(1);
    let binds_anim_update = ext_native::runtime_binds_hook(8)
        || ext_native::runtime_binds_auto_hook(8);
    let binds_bullet_update = ext_native::runtime_binds_hook(10)
        || ext_native::runtime_binds_auto_hook(10);
    let entities_at_load = scenario.sim().entities().len();
    let credits_at_load = house_credits(&scenario);
    let structures_at_load = structure_counts_json(&scenario);
    let supers_at_load = superweapon_states_json(&scenario);

    let tick_started = Instant::now();
    let mut sw_probe_counts: BTreeMap<&'static str, u32> = BTreeMap::new();
    let mut sw_launch_log: Vec<String> = Vec::new();
    let mut sw_previous = superweapon_snapshot(scenario.sim());
    for tick_index in 0..args.ticks {
        scenario
            .runtime
            .advance_frame_for_tooling(&[], SIM_TICK_MS)
            .map_err(|error| error.to_string())?;
        let sw_current = superweapon_snapshot(scenario.sim());
        observe_superweapon_transitions(
            &mut sw_previous,
            &sw_current,
            tick_index + 1,
            &mut sw_probe_counts,
            &mut sw_launch_log,
        );
    }
    let tick_ms = tick_started.elapsed().as_secs_f64() * 1000.0;

    let sim = scenario.sim();
    let final_hash = sim.state_hash();
    let tick = sim.session().tick();
    let binary_frame = sim.session().binary_frame();
    let entities = sim.entities().len();
    let credits_after = house_credits(&scenario);
    let ext_state = ext_native::state_bytes();
    let structures_end = structure_counts_json(&scenario);
    let supers_end = superweapon_states_json(&scenario);
    let sw_probe = superweapon_probe_json(&sw_probe_counts, &sw_launch_log);
    let (ext_state_len, ext_state_fnv) = match &ext_state {
        Some(bytes) => (bytes.len(), Some(fnv1a64(bytes))),
        None => (0, None),
    };
    let mut deltas = Vec::new();
    for (index, (name, after)) in credits_after.iter().enumerate() {
        let before = credits_at_load
            .iter()
            .find(|(candidate, _)| candidate == name)
            .map_or(0, |(_, value)| *value);
        deltas.push((name.clone(), after - before, index));
    }
    let credits_json = credits_after
        .iter()
        .map(|(name, value)| format!("\"{}\":{}", json_escape(name), value))
        .collect::<Vec<_>>()
        .join(",");
    let deltas_json = deltas
        .iter()
        .map(|(name, delta, _)| format!("\"{}\":{}", json_escape(name), delta))
        .collect::<Vec<_>>()
        .join(",");
    let ext_fnv_json = ext_state_fnv
        .map(|value| format!("\"{value:016x}\""))
        .unwrap_or_else(|| "null".to_string());
    println!(
        "{{\"tool\":\"ext-e2e\",\"map\":\"{}\",\"seed\":{},\"ticks\":{},\"tick\":{},\"binary_frame\":{},\"loaded_runtime\":{},\"capabilities\":\"{:016x}\",\"binds_techno_update\":{},\"binds_frame_end\":{},\"binds_anim_update\":{},\"binds_bullet_update\":{},\"entities_at_load\":{},\"entities\":{},\"house_credits\":{{{}}},\"house_credit_deltas\":{{{}}},\"final_hash\":\"{:016x}\",\"ext_state_len\":{},\"ext_state_fnv\":{},\"load_ms\":{:.1},\"tick_ms\":{:.1},\"structures_at_load\":{},\"structures_end\":{},\"supers_at_load\":{},\"supers_end\":{},\"sw_probe\":{}}}",
        json_escape(&args.map),
        args.seed,
        args.ticks,
        tick,
        binary_frame,
        loaded_runtime,
        caps,
        binds_techno_update,
        binds_frame_end,
        binds_anim_update,
        binds_bullet_update,
        entities_at_load,
        entities,
        credits_json,
        deltas_json,
        final_hash,
        ext_state_len,
        ext_fnv_json,
        load_ms,
        tick_ms,
        structures_at_load,
        structures_end,
        supers_at_load,
        supers_end,
        sw_probe,
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}

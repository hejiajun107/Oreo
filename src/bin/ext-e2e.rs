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

use std::path::PathBuf;
use std::time::Instant;

use vera20k_core::assets::asset_manager::{AssetManager, MediaArchiveMode};
use vera20k_core::headless_scenario::{self, SIM_TICK_MS};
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

    let tick_started = Instant::now();
    for _ in 0..args.ticks {
        scenario
            .runtime
            .advance_frame_for_tooling(&[], SIM_TICK_MS)
            .map_err(|error| error.to_string())?;
    }
    let tick_ms = tick_started.elapsed().as_secs_f64() * 1000.0;

    let sim = scenario.sim();
    let final_hash = sim.state_hash();
    let tick = sim.session().tick();
    let binary_frame = sim.session().binary_frame();
    let entities = sim.entities().len();
    let credits_after = house_credits(&scenario);
    let ext_state = ext_native::state_bytes();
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
        "{{\"tool\":\"ext-e2e\",\"map\":\"{}\",\"seed\":{},\"ticks\":{},\"tick\":{},\"binary_frame\":{},\"loaded_runtime\":{},\"capabilities\":\"{:016x}\",\"binds_techno_update\":{},\"binds_frame_end\":{},\"binds_anim_update\":{},\"binds_bullet_update\":{},\"entities_at_load\":{},\"entities\":{},\"house_credits\":{{{}}},\"house_credit_deltas\":{{{}}},\"final_hash\":\"{:016x}\",\"ext_state_len\":{},\"ext_state_fnv\":{},\"load_ms\":{:.1},\"tick_ms\":{:.1}}}",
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
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}

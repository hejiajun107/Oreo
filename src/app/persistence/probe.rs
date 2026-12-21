//! Round 64 (G4/G5): test-only real-client save/load probe.
//!
//! This module is a diagnostic harness for the hidden muted client
//! (`vera20k.exe -SPAWN -NOAUDIO`, `VERA20K_SPAWN_HIDDEN_WINDOW=1`). It is
//! inert unless `VERA20K_SAVE_LOAD_PROBE_DIR` is set to a non-empty directory:
//! with the variable unset the only work is one cached environment lookup per
//! rendered frame, no files or directories are created, and no simulation,
//! persistence, presentation or ABI behavior changes.
//!
//! When enabled, `poll` runs at the exact point where the production event
//! loop pumps a pending saved-game load (`commands::pump_saved_game_load`,
//! called at the start of every rendered frame/frame pass). At declared
//! simulation ticks it drives only existing production entry points:
//!
//! * `save@<tick>`   -> `persistence::commands::save_game` (manual player-slot
//!   save: `prepare_save` -> `PreparedSave::write` ->
//!   `GameSnapshot::save_validated_with_presentation` -> `write_player_slot`).
//! * `autosave@<tick>` -> `persistence::commands::autosave_game` (same writer,
//!   `SaveDestination::Autosave` -> `write_autosave`).
//! * `load@<tick>`   -> `persistence::commands::request_saved_game_load`,
//!   which arms the real `PersistenceState::pending_load`; the production
//!   `pump_saved_game_load` then presents the saved-game loading frame and on
//!   the following pass calls `restore_save_file` ->
//!   `PreparedSavedGame::from_repository`/`prepare` ->
//!   `match_runtime::restore::commit_prepared_load` -> `commit_into` ->
//!   `GameSnapshot::commit_extension_state_bytes` ->
//!   `ext_native::restore_scenario_state`. The probe only observes when the
//!   pending request has drained and compares the restored world.
//! * `badload@<tick>` -> negative control: a deterministically truncated copy
//!   of the latest save is submitted to `commands::try_load_save_file` (the
//!   saved-games browser's synchronous prepare+restore helper) and the probe
//!   requires a returned error with a byte-identical live fingerprint.
//!
//! All saves are isolated into `VERA20K_SAVE_LOAD_PROBE_DIR` through the
//! production `PersistenceState::isolate_capture_saves` (the same mechanism a
//! one-shot capture uses). The player's ordinary save directory is never
//! touched. Save files are the real player-slot / autosave files written by
//! production code, not synthetic snapshots.
//!
//! Environment (all unset in normal play):
//! * `VERA20K_SAVE_LOAD_PROBE_DIR`      required absolute directory to enable;
//!                                      must not already exist (it is created
//!                                      by `isolate_capture_saves`).
//! * `VERA20K_SAVE_LOAD_PROBE_STEPS`    optional comma/semicolon/space list of
//!                                      `save@T`, `autosave@T`, `load@T`,
//!                                      `badload@T` (T is a simulation tick,
//!                                      steps are evaluated in ascending T;
//!                                      a successful load rewinds the world to
//!                                      the saved tick, so later targets are
//!                                      reached again by replay).
//! * `VERA20K_SAVE_LOAD_PROBE_PERIODIC` optional positive integer N: log a
//!                                      state fingerprint at ticks N, 2N, ...
//!                                      (and again after a load rewinds).
//! * `VERA20K_SAVE_LOAD_PROBE_LOAD_PATH` optional save file from an earlier
//!                                      process used until this run writes one
//!                                      (cross-process load experiments).
//! * `VERA20K_SAVE_LOAD_PROBE_TAG`      optional label copied to the init line.
//!
//! Every emitted line starts with `[SAVE-PROBE]`. Lines are ASCII, single
//! line, and contain no wall-clock timestamp. `state` lines carry the engine
//! state hash (`Simulation::state_hash`), every House's authoritative ledger
//! credits, local-player credits, live entity count, scenario epoch and a
//! SHA-256 over the complete framed native-extension runtime state
//! (`ext_native::state_bytes`, i.e. OEXT entries plus auto-script/component
//! state) with its per-runtime byte lengths. This probe is diagnostic only:
//! it adds no gameplay behavior, no new ABI, and is not compiled into the
//! browser target.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use crate::app::AppState;
use crate::sim::snapshot::GameSnapshot;
use crate::ui::game_screen::GameScreen;

const ENV_DIR: &str = "VERA20K_SAVE_LOAD_PROBE_DIR";
const ENV_STEPS: &str = "VERA20K_SAVE_LOAD_PROBE_STEPS";
const ENV_PERIODIC: &str = "VERA20K_SAVE_LOAD_PROBE_PERIODIC";
const ENV_LOAD_PATH: &str = "VERA20K_SAVE_LOAD_PROBE_LOAD_PATH";
const ENV_TAG: &str = "VERA20K_SAVE_LOAD_PROBE_TAG";

/// Latched once per process. The unset case is a single atomic load.
fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var(ENV_DIR)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Save,
    Autosave,
    Load,
    BadLoad,
}

impl StepKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Save => "save",
            Self::Autosave => "autosave",
            Self::Load => "load",
            Self::BadLoad => "badload",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Step {
    kind: StepKind,
    target_tick: u64,
    fired: bool,
}

#[derive(Debug)]
struct Config {
    dir: PathBuf,
    steps: Vec<Step>,
    periodic: u64,
}

/// Parse `kind@tick` tokens. Returns an error for any malformed token so a
/// typed schedule never silently runs with a missing step.
fn parse_steps(raw: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    for token in raw.split(|c: char| c == ',' || c == ';' || c.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Some((kind, tick)) = token.split_once('@') else {
            return Err(format!("step '{token}' is not kind@tick"));
        };
        let kind = match kind {
            "save" => StepKind::Save,
            "autosave" => StepKind::Autosave,
            "load" => StepKind::Load,
            "badload" => StepKind::BadLoad,
            other => return Err(format!("unknown step kind '{other}'")),
        };
        let target_tick: u64 = tick
            .parse()
            .map_err(|_| format!("step '{token}' has an invalid tick"))?;
        if target_tick == 0 {
            return Err(format!("step '{token}' targets tick 0"));
        }
        steps.push(Step {
            kind,
            target_tick,
            fired: false,
        });
    }
    // Stable sort: steps with the same target keep the written order.
    steps.sort_by_key(|step| step.target_tick);
    Ok(steps)
}

/// One immutable observation of the running world.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    tick: u64,
    binary_frame: u32,
    epoch: u64,
    state_hash: String,
    local_owner: String,
    local_credits: i64,
    houses: String,
    entities: usize,
    ext_loaded: bool,
    ext_len: usize,
    ext_frames: String,
    ext_sha256: String,
}

#[derive(Debug, Clone)]
struct SavedInfo {
    path: PathBuf,
    /// False when the file came from `VERA20K_SAVE_LOAD_PROBE_LOAD_PATH`
    /// (the probe did not observe the world it was written from).
    known: bool,
    tick: u64,
    state_hash: String,
    local_owner: String,
    local_credits: i64,
    houses: String,
    entities: usize,
    ext_len: usize,
    ext_sha256: String,
}

impl SavedInfo {
    fn from_fingerprint(path: PathBuf, fp: &Fingerprint) -> Self {
        Self {
            path,
            known: true,
            tick: fp.tick,
            state_hash: fp.state_hash.clone(),
            local_owner: fp.local_owner.clone(),
            local_credits: fp.local_credits,
            houses: fp.houses.clone(),
            entities: fp.entities,
            ext_len: fp.ext_len,
            ext_sha256: fp.ext_sha256.clone(),
        }
    }

    fn external(path: PathBuf) -> Self {
        Self {
            path,
            known: false,
            tick: 0,
            state_hash: String::new(),
            local_owner: String::new(),
            local_credits: 0,
            houses: String::new(),
            entities: 0,
            ext_len: 0,
            ext_sha256: String::new(),
        }
    }
}

#[derive(Debug)]
struct AwaitingLoad {
    step_index: usize,
    before: Fingerprint,
    epoch_before: u64,
    saved: SavedInfo,
}

#[derive(Debug)]
struct Probe {
    config: Config,
    /// True once `isolate_capture_saves` succeeded. Save/load steps are only
    /// admitted while this holds, so a failed isolation can never write into
    /// the player's ordinary save directory.
    isolated: bool,
    segment: u64,
    next_periodic: u64,
    save: Option<SavedInfo>,
    awaiting: Option<AwaitingLoad>,
}

static PROBE: OnceLock<Mutex<Option<Probe>>> = OnceLock::new();

fn probe_state() -> &'static Mutex<Option<Probe>> {
    PROBE.get_or_init(|| Mutex::new(None))
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::util::sha256::sha256_hex(bytes)
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn ident(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "-".to_string()
    } else {
        cleaned
    }
}

/// Per-runtime byte lengths from the engine's `[u64 len][bytes]` frame blob.
fn ext_frame_lens(bytes: &[u8]) -> String {
    let mut lengths = Vec::new();
    let mut offset = 0usize;
    while offset < bytes.len() {
        if offset + 8 > bytes.len() {
            return "malformed".to_string();
        }
        let len = u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("8 bytes"));
        offset += 8;
        let Ok(len) = usize::try_from(len) else {
            return "malformed".to_string();
        };
        let Some(end) = offset.checked_add(len) else {
            return "malformed".to_string();
        };
        if end > bytes.len() {
            return "malformed".to_string();
        }
        lengths.push(len.to_string());
        offset = end;
    }
    if lengths.is_empty() {
        "-".to_string()
    } else {
        lengths.join("+")
    }
}

/// Capture the running world's observation. `None` while no match world is
/// installed or before its first tick.
fn fingerprint(state: &AppState) -> Option<Fingerprint> {
    // Only the live home runtime may be hashed: while a tick is lent to the
    // simulation worker `runtime()` publishes a detached presentation copy
    // whose entity store intentionally panics on `state_hash()`/`fold_state`.
    // `poll` joins an ended tick first so this is the live world.
    let runtime = state.match_state.sim_runtime.home_runtime()?;
    let sim = &runtime.simulation;
    let tick = sim.session().tick();
    if tick == 0 {
        return None;
    }
    let local_owner = state
        .match_state
        .local_player_owner()
        .map(str::to_owned)
        .unwrap_or_else(|| "-".to_string());
    let mut local_credits: i64 = 0;
    let mut local_seen = false;
    let mut houses = Vec::new();
    let ledger = sim.houses();
    for id in ledger.order() {
        let name = sim.interner().resolve(*id);
        if let Some(house) = ledger.get(id) {
            let credits = i64::from(house.economy().credits());
            if name == local_owner {
                local_credits = credits;
                local_seen = true;
            }
            houses.push(format!("{}:{}", ident(name), credits));
        }
    }
    if !local_seen {
        local_credits = 0;
    }
    let ext_bytes = crate::sim::ext_native::state_bytes();
    let ext_loaded = crate::sim::ext_native::has_loaded_runtime();
    let (ext_len, ext_frames, ext_sha256) = match ext_bytes {
        Some(bytes) => (
            bytes.len(),
            ext_frame_lens(&bytes),
            sha256_hex(&bytes),
        ),
        None => (0, "-".to_string(), "none".to_string()),
    };
    Some(Fingerprint {
        tick,
        binary_frame: sim.session().binary_frame(),
        epoch: crate::sim::ext_native::current_scenario_epoch(),
        state_hash: format!("{:016x}", sim.state_hash()),
        local_owner: ident(&local_owner),
        local_credits,
        houses: houses.join(","),
        entities: sim.entities().len(),
        ext_loaded,
        ext_len,
        ext_frames,
        ext_sha256,
    })
}

fn log_state(tag: &str, step: &str, fp: &Fingerprint, segment: u64) {
    log::info!(
        "[SAVE-PROBE] state tag={} step={} seg={} tick={} frame={} epoch={} state_hash={} local_owner={} local_credits={} entities={} ext_loaded={} ext_len={} ext_frames={} ext_sha256={} houses={}",
        tag,
        step,
        segment,
        fp.tick,
        fp.binary_frame,
        fp.epoch,
        fp.state_hash,
        fp.local_owner,
        fp.local_credits,
        fp.entities,
        fp.ext_loaded,
        fp.ext_len,
        fp.ext_frames,
        fp.ext_sha256,
        fp.houses,
    );
}

fn next_periodic_after(tick: u64, periodic: u64) -> u64 {
    if periodic == 0 {
        return u64::MAX;
    }
    tick.checked_div(periodic)
        .and_then(|quotient| quotient.checked_add(1))
        .and_then(|next| next.checked_mul(periodic))
        .unwrap_or(u64::MAX)
}

fn init_probe(state: &mut AppState) -> Probe {
    let raw_dir = std::env::var(ENV_DIR).unwrap_or_default();
    let dir = PathBuf::from(raw_dir.trim());
    let dir = if dir.is_absolute() {
        dir
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(&dir),
            Err(_) => dir,
        }
    };
    let tag = std::env::var(ENV_TAG)
        .map(|value| ident(value.trim()))
        .unwrap_or_else(|_| "-".to_string());
    let periodic = std::env::var(ENV_PERIODIC)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let steps_raw = std::env::var(ENV_STEPS).unwrap_or_default();
    let parsed = parse_steps(&steps_raw);
    let load_path = std::env::var(ENV_LOAD_PATH)
        .ok()
        .map(|value| PathBuf::from(value.trim()))
        .filter(|path| !path.as_os_str().is_empty());

    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let isolation = state.persistence.isolate_capture_saves(&dir);
    let isolated = isolation.is_ok();
    let mut steps = match parsed {
        Ok(steps) => steps,
        Err(error) => {
            log::error!(
                "[SAVE-PROBE] error stage=parse-steps raw='{}' err={}",
                one_line(&steps_raw),
                one_line(&error)
            );
            Vec::new()
        }
    };
    if !isolated {
        steps.clear();
    }
    match &isolation {
        Ok(()) => log::info!(
            "[SAVE-PROBE] init tag={} dir={} isolated=true periodic={} steps={} load_path={}",
            tag,
            dir.display(),
            periodic,
            steps
                .iter()
                .map(|step| format!("{}@{}", step.kind.as_str(), step.target_tick))
                .collect::<Vec<_>>()
                .join(","),
            load_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "-".to_string()),
        ),
        Err(error) => log::error!(
            "[SAVE-PROBE] error stage=isolate dir={} err={}",
            dir.display(),
            one_line(&error.to_string())
        ),
    }
    let save = load_path.map(SavedInfo::external);
    let next_periodic = if periodic > 0 {
        periodic
    } else {
        u64::MAX
    };
    Probe {
        config: Config {
            dir,
            steps,
            periodic,
        },
        isolated,
        segment: 0,
        next_periodic,
        save,
        awaiting: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveKind {
    Manual,
    Autosave,
}

impl SaveKind {
    fn label(self) -> &'static str {
        match self {
            Self::Manual => "save",
            Self::Autosave => "autosave",
        }
    }

    fn before_tag(self) -> &'static str {
        match self {
            Self::Manual => "save-before",
            Self::Autosave => "autosave-before",
        }
    }

    fn after_tag(self) -> &'static str {
        match self {
            Self::Manual => "saved",
            Self::Autosave => "autosaved",
        }
    }
}

fn run_save(state: &mut AppState, probe: &mut Probe, step_no: usize, kind: SaveKind) {
    let step = step_no.to_string();
    let Some(before) = fingerprint(state) else {
        log::error!("[SAVE-PROBE] error stage=save step={step} err=no-running-world");
        return;
    };
    log_state(kind.before_tag(), &step, &before, probe.segment);
    let tick = before.tick;
    let description = match kind {
        SaveKind::Manual => format!("R64-probe-save-tick-{tick}"),
        SaveKind::Autosave => format!("R64-probe-autosave-tick-{tick}"),
    };
    let result = {
        let AppState {
            platform,
            renderer,
            frontend,
            match_state,
            persistence,
            settings,
            audio,
            diag,
            process_assets,
            ..
        } = state;
        match kind {
            SaveKind::Manual => super::commands::save_game(
                platform,
                renderer,
                &frontend.screen,
                match_state,
                persistence,
                settings,
                audio,
                diag,
                process_assets,
                &description,
                None,
            ),
            SaveKind::Autosave => super::commands::autosave_game(
                platform,
                renderer,
                &frontend.screen,
                match_state,
                persistence,
                settings,
                audio,
                diag,
                process_assets,
                &description,
            ),
        }
    };
    match result {
        Ok(path) => {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    log::info!(
                        "[SAVE-PROBE] save step={step} kind={} tick={tick} ok=true path={} read_err={}",
                        kind.label(),
                        path.display(),
                        one_line(&error.to_string())
                    );
                    return;
                }
            };
            let file_sha = sha256_hex(&bytes);
            let after = fingerprint(state).unwrap_or_else(|| before.clone());
            let header = GameSnapshot::read_metadata(&bytes);
            let (header_tick, header_map_hash, header_rules_hash, header_extra) = match header {
                Ok(header) => (
                    header.tick.to_string(),
                    format!("{:016x}", header.map_hash),
                    format!("{:016x}", header.rules_hash),
                    String::new(),
                ),
                Err(error) => (
                    "err".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                    format!(" header_err={}", one_line(&error.to_string())),
                ),
            };
            let header_tick_match = header_tick == after.tick.to_string();
            log::info!(
                "[SAVE-PROBE] save step={step} kind={} tick={} ok=true path={} bytes={} sha256={} header_tick={} header_map_hash={} header_rules_hash={} header_tick_match={} state_hash={} ext_len={} ext_sha256={} local_credits={} entities={}{}",
                kind.label(),
                after.tick,
                path.display(),
                bytes.len(),
                file_sha,
                header_tick,
                header_map_hash,
                header_rules_hash,
                header_tick_match,
                after.state_hash,
                after.ext_len,
                after.ext_sha256,
                after.local_credits,
                after.entities,
                header_extra,
            );
            if after != before {
                log::warn!(
                    "[SAVE-PROBE] warning stage=save-post-state step={step} state changed across save (before tick={} after tick={})",
                    before.tick,
                    after.tick
                );
            }
            log_state(kind.after_tag(), &step, &after, probe.segment);
            probe.save = Some(SavedInfo::from_fingerprint(path, &after));
        }
        Err(error) => {
            log::info!(
                "[SAVE-PROBE] save step={step} kind={} tick={tick} ok=false err={}",
                kind.label(),
                one_line(&format!("{error}")),
            );
        }
    }
}

fn request_load(state: &mut AppState, probe: &mut Probe, step_no: usize) {
    let step = step_no.to_string();
    let Some(before) = fingerprint(state) else {
        log::error!("[SAVE-PROBE] error stage=load step={step} err=no-running-world");
        return;
    };
    log_state("load-request-before", &step, &before, probe.segment);
    let Some(saved) = probe.save.clone() else {
        log::info!(
            "[SAVE-PROBE] load step={step} tick={} outcome=error ok=false err=no-saved-file",
            before.tick
        );
        return;
    };
    if state.persistence.pending_load.is_some() {
        log::info!(
            "[SAVE-PROBE] load step={step} tick={} from={} outcome=error ok=false err=pending-load-already-set",
            before.tick,
            saved.path.display()
        );
        return;
    }
    log::info!(
        "[SAVE-PROBE] load-request step={step} tick={} from={} saved_tick={} saved_known={} epoch_before={} via=pending-pump",
        before.tick,
        saved.path.display(),
        saved.tick,
        saved.known,
        before.epoch,
    );
    let epoch_before = before.epoch;
    let from = saved.path.clone();
    {
        let AppState {
            platform,
            persistence,
            ..
        } = state;
        super::commands::request_saved_game_load(platform, persistence, from);
    }
    probe.awaiting = Some(AwaitingLoad {
        step_index: step_no - 1,
        before,
        epoch_before,
        saved,
    });
}

/// Finish a pending production load once `pump_saved_game_load` has consumed
/// `pending_load` (presentation frame plus restore frame). Returns the new
/// current tick when the world may have been rewound.
fn finish_awaiting(state: &AppState, probe: &mut Probe) -> Option<u64> {
    if probe.awaiting.is_none() {
        return None;
    }
    // Still armed: this pass belongs to the production pump.
    if state.persistence.pending_load.is_some() {
        return Some(fingerprint(state).map_or(0, |fp| fp.tick));
    }
    let awaited = probe.awaiting.take().expect("checked awaiting");
    let step = (awaited.step_index + 1).to_string();
    let Some(after) = fingerprint(state) else {
        log::error!(
            "[SAVE-PROBE] load step={step} tick_before={} outcome=error ok=false err=no-running-world",
            awaited.before.tick
        );
        return None;
    };
    let before = &awaited.before;
    let saved = &awaited.saved;
    let tick_match = saved.known && after.tick == saved.tick;
    let hash_match = saved.known && after.state_hash == saved.state_hash;
    let credits_match = saved.known && after.houses == saved.houses;
    let local_match = saved.known
        && after.local_owner == saved.local_owner
        && after.local_credits == saved.local_credits;
    let entities_match = saved.known && after.entities == saved.entities;
    let ext_match = saved.known
        && after.ext_sha256 == saved.ext_sha256
        && after.ext_len == saved.ext_len;
    let adopted = if saved.known {
        tick_match
            && hash_match
            && credits_match
            && local_match
            && entities_match
            && ext_match
    } else {
        after.tick < before.tick && after.tick > 0
    };
    let live_unchanged = after == *before;
    if adopted {
        probe.segment = probe.segment.wrapping_add(1);
    }
    if after.tick < before.tick {
        probe.next_periodic = next_periodic_after(after.tick, probe.config.periodic);
    }
    log_state("load-after", &step, &after, probe.segment);
    log::info!(
        "[SAVE-PROBE] load step={step} tick_before={} tick_after={} saved_tick={} saved_known={} epoch_before={} epoch_after={} epoch_delta={} from={} via=pending-pump outcome={} adopted={} ok={} live_unchanged={} restored_tick_match={} restored_state_hash_match={} restored_credits_match={} restored_local_match={} restored_entities_match={} restored_ext_match={} state_hash_before={} state_hash_after={} ext_len_before={} ext_len_after={} ext_sha256_after={} seg_after={}",
        before.tick,
        after.tick,
        saved.tick,
        saved.known,
        awaited.epoch_before,
        after.epoch,
        after.epoch.wrapping_sub(awaited.epoch_before),
        saved.path.display(),
        if adopted { "adopted" } else { "not-adopted" },
        adopted,
        adopted,
        live_unchanged,
        if saved.known { tick_match.to_string() } else { "n/a".to_string() },
        if saved.known { hash_match.to_string() } else { "n/a".to_string() },
        if saved.known { credits_match.to_string() } else { "n/a".to_string() },
        if saved.known { local_match.to_string() } else { "n/a".to_string() },
        if saved.known { entities_match.to_string() } else { "n/a".to_string() },
        if saved.known { ext_match.to_string() } else { "n/a".to_string() },
        before.state_hash,
        after.state_hash,
        before.ext_len,
        after.ext_len,
        after.ext_sha256,
        probe.segment,
    );
    Some(after.tick)
}

fn run_badload(state: &mut AppState, probe: &mut Probe, step_no: usize) {
    let step = step_no.to_string();
    let Some(before) = fingerprint(state) else {
        log::error!("[SAVE-PROBE] error stage=badload step={step} err=no-running-world");
        return;
    };
    log_state("badload-before", &step, &before, probe.segment);
    let Some(saved) = probe.save.clone() else {
        log::info!(
            "[SAVE-PROBE] badload step={step} tick={} outcome=error ok=false err=no-saved-file",
            before.tick
        );
        return;
    };
    let bytes = match std::fs::read(&saved.path) {
        Ok(bytes) => bytes,
        Err(error) => {
            log::info!(
                "[SAVE-PROBE] badload step={step} tick={} from={} outcome=error ok=false err={}",
                before.tick,
                saved.path.display(),
                one_line(&error.to_string())
            );
            return;
        }
    };
    let keep = bytes.len() / 2;
    let bad_path = probe
        .config
        .dir
        .join(format!("probe-corrupt-step{step}-tick{}.sav", before.tick));
    if let Err(error) = std::fs::write(&bad_path, &bytes[..keep]) {
        log::info!(
            "[SAVE-PROBE] badload step={step} tick={} from={} outcome=error ok=false err={}",
            before.tick,
            saved.path.display(),
            one_line(&error.to_string())
        );
        return;
    }
    let bad_sha = sha256_hex(&bytes[..keep]);
    let result = super::commands::try_load_save_file(state, &bad_path);
    let after = fingerprint(state);
    let unchanged = after.as_ref() == Some(&before);
    if let Some(after) = after.as_ref() {
        log_state("badload-after", &step, after, probe.segment);
    }
    let state_hash_after = after
        .as_ref()
        .map_or_else(|| "none".to_string(), |fp| fp.state_hash.clone());
    let epoch_after = after
        .as_ref()
        .map_or_else(|| 0, |fp| fp.epoch);
    match result {
        Ok(()) => {
            log::info!(
                "[SAVE-PROBE] badload step={step} tick={} from={} corrupt_path={} corrupt_bytes={} corrupt_sha256={} outcome=accepted ok=false expected_failure=true rejected=false unchanged={} epoch_before={} epoch_after={} state_hash_before={} state_hash_after={}",
                before.tick,
                saved.path.display(),
                bad_path.display(),
                keep,
                bad_sha,
                unchanged,
                before.epoch,
                epoch_after,
                before.state_hash,
                state_hash_after,
            );
        }
        Err(error) => {
            let rejected = true;
            log::info!(
                "[SAVE-PROBE] badload step={step} tick={} from={} corrupt_path={} corrupt_bytes={} corrupt_sha256={} outcome=rejected ok={} expected_failure=true rejected={} unchanged={} epoch_before={} epoch_after={} state_hash_before={} state_hash_after={} err={}",
                before.tick,
                saved.path.display(),
                bad_path.display(),
                keep,
                bad_sha,
                unchanged,
                rejected,
                unchanged,
                before.epoch,
                epoch_after,
                before.state_hash,
                state_hash_after,
                one_line(&format!("{error}")),
            );
        }
    }
}

/// Entry point called from `commands::pump_saved_game_load` at the start of
/// each rendered frame pass. Returns immediately (one cached atomic check)
/// unless the probe directory environment variable was set before startup.
pub(crate) fn poll(state: &mut AppState) {
    if !enabled() {
        return;
    }
    if state.frontend.screen != GameScreen::InGame {
        return;
    }
    // A desktop match runs ticks on the simulation thread. At frame-pass entry
    // an ended tick may still be lent (and a running one has not ended): join
    // it through the ordinary production frame-finish owner, exactly as
    // `commit_prepared_load` and `service_match_runtime_once` do, so the
    // diagnostic reads the live home world rather than the presentation copy.
    // With the probe disabled this line is never reached.
    crate::app::match_runtime::sim_tick::finish_threaded_frame(state);
    if state.frontend.screen != GameScreen::InGame {
        return;
    }
    let Some(mut tick) = state
        .match_state
        .sim_runtime
        .home_runtime()
        .map(|runtime| runtime.simulation.session().tick())
        .filter(|tick| *tick > 0)
    else {
        return;
    };
    if fingerprint(state).is_none() {
        return;
    }
    let mut guard = probe_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(init_probe(state));
    }
    let probe = guard.as_mut().expect("probe initialized");

    if let Some(updated) = finish_awaiting(state, probe) {
        if probe.awaiting.is_some() {
            // The production pump still owns the pending load this pass.
            return;
        }
        tick = updated;
    }

    if probe.config.periodic > 0 && tick >= probe.next_periodic {
        if let Some(fp) = fingerprint(state) {
            log_state("periodic", "-", &fp, probe.segment);
        }
        probe.next_periodic = next_periodic_after(tick, probe.config.periodic);
    }

    loop {
        let next = probe
            .config
            .steps
            .iter()
            .enumerate()
            .filter(|(_, step)| !step.fired && tick >= step.target_tick)
            .min_by_key(|(_, step)| step.target_tick)
            .map(|(index, _)| index);
        let Some(index) = next else {
            break;
        };
        let kind = probe.config.steps[index].kind;
        probe.config.steps[index].fired = true;
        let step_no = index + 1;
        if !probe.isolated && matches!(kind, StepKind::Save | StepKind::Autosave | StepKind::Load) {
            log::error!(
                "[SAVE-PROBE] error stage=step step={step_no} kind={} err=save-directory-not-isolated",
                kind.as_str()
            );
            continue;
        }
        match kind {
            StepKind::Save => run_save(state, probe, step_no, SaveKind::Manual),
            StepKind::Autosave => run_save(state, probe, step_no, SaveKind::Autosave),
            StepKind::BadLoad => run_badload(state, probe, step_no),
            StepKind::Load => {
                request_load(state, probe, step_no);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_steps_in_target_order_and_keeps_same_tick_order() {
        let steps = parse_steps("load@90, save@30; badload@90 autosave@120").expect("valid");
        let summary: Vec<(StepKind, u64)> = steps
            .iter()
            .map(|step| (step.kind, step.target_tick))
            .collect();
        assert_eq!(
            summary,
            vec![
                (StepKind::Save, 30),
                (StepKind::Load, 90),
                (StepKind::BadLoad, 90),
                (StepKind::Autosave, 120),
            ]
        );
        assert!(steps.iter().all(|step| !step.fired));
    }

    #[test]
    fn rejects_malformed_or_zero_tick_steps() {
        assert!(parse_steps("save@0").is_err());
        assert!(parse_steps("jump@30").is_err());
        assert!(parse_steps("save").is_err());
        assert!(parse_steps("save@abc").is_err());
        assert!(parse_steps("  ").expect("empty schedule").is_empty());
    }

    #[test]
    fn periodic_schedule_advances_to_the_next_multiple() {
        assert_eq!(next_periodic_after(30, 30), 60);
        assert_eq!(next_periodic_after(31, 30), 60);
        assert_eq!(next_periodic_after(59, 60), 60);
        assert_eq!(next_periodic_after(u64::MAX - 1, 30), u64::MAX);
        assert_eq!(next_periodic_after(5, 0), u64::MAX);
    }

    #[test]
    fn extension_frame_lengths_parse_the_engine_blob() {
        let mut blob = Vec::new();
        blob.extend_from_slice(&3u64.to_le_bytes());
        blob.extend_from_slice(&[1, 2, 3]);
        blob.extend_from_slice(&0u64.to_le_bytes());
        assert_eq!(ext_frame_lens(&blob), "3+0");
        assert_eq!(ext_frame_lens(&[]), "-");
        assert_eq!(ext_frame_lens(&blob[..blob.len() - 1]), "malformed");
    }
}

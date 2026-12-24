//! Round 60/61: pure `ext_native` Host-contract tests, extracted from the
//! monolithic `sim::ext_native::tests` module into their own Cargo integration
//! test target (Round 59 §4; Round 60 first slice, Round 61 second slice).
//!
//! These tests exercise the private Host callback contract only through
//! `vera20k_core::sim::ext_native::test_support` and the public fixture APIs.
//! Moving them here means editing a test in this file rebuilds this small
//! integration target instead of the whole 6,500+ test `--lib` harness.
//!
//! Run from `I:\vera\Oreo`:
//!   cargo test -p vera20k-core --test ext_native_host_contract --features test-support --offline
//! `test-engine.ps1` runs this target explicitly; it needs no pack, runtime,
//! network or environment variable.
//!
//! Moved from `sim::ext_native::tests` (assertions and comments preserved;
//! only the private-state setup goes through the safe facade):
//! * `world_guard_bounds_reentrancy_depth_and_host_access`
//! * `host_callbacks_refuse_over_depth_and_foreign_thread`
//! * `host_ini_value_reads_final_merged_extension_metadata`
//! * `decision_hooks_refuse_host_writes_with_status_8`
//!
//! Round 61 second slice (moved from `sim::ext_native::tests`, assertions and
//! comments preserved; only private-state setup uses the extended facade):
//! * `host_money_read_and_action_prevalidation_contract`
//!
//! Round 86: `host_ini_value_reads_final_merged_extension_metadata` also
//! covers category 4 functional feature sections (`[Oreo.Extensions.<...>]`)
//! through the real Host callback.
//! Round 86: `host_ini_value_reads_resolved_type_text_metadata_category_five`
//! covers the computed category 5 type/ART text metadata through the same
//! callback and a real rules + fixed-ART RuleSet world.
//! Round 86: `host_get_passenger_roster_slots_follow_cargo_then_garrison_order`
//! covers the generic per-passenger roster slots (custom properties
//! `PassengerSlotFirst` 300 .. `PassengerSlotFirst + PassengerSlotCount - 1`
//! 427) through the real Host `Get` callback.

use vera20k_core::rules::art_data::ArtRegistry;
use vera20k_core::rules::extension_ini::{
    ExtensionIniState, feature_section_hash, type_name_hash,
};
use vera20k_core::rules::ini_parser::IniFile;
use vera20k_core::rules::native_processing::{RulesLayerKind, RulesLayerStack};
use vera20k_core::rules::ruleset::RuleSet;
use vera20k_core::sim::arena_fixture::{clear_ground_ini, rival_arena};
use vera20k_core::sim::ext_native::test_support as host;
use vera20k_core::sim::ext_native::test_support::IniValueBuffer;
use vera20k_core::sim::world::Simulation;
use std::sync::atomic::{AtomicUsize, Ordering};

static READ_MODEL_PROVIDER_CALLS: AtomicUsize = AtomicUsize::new(0);
static READ_MODEL_WORLD: AtomicUsize = AtomicUsize::new(0);
static READ_MODEL_RULES: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn read_model_seam_provider(
    world: *const std::ffi::c_void,
    rules: *const std::ffi::c_void,
    requests: *const std::ffi::c_void,
    request_count: usize,
    results: *mut std::ffi::c_void,
    result_capacity: usize,
) -> i32 {
    READ_MODEL_PROVIDER_CALLS.fetch_add(1, Ordering::SeqCst);
    READ_MODEL_WORLD.store(world as usize, Ordering::SeqCst);
    READ_MODEL_RULES.store(rules as usize, Ordering::SeqCst);
    if world.is_null() || rules.is_null() || requests.is_null() || results.is_null() {
        return 2;
    }
    if result_capacity < request_count {
        return 1;
    }
    let requests = unsafe {
        std::slice::from_raw_parts(
            requests.cast::<host::OreoReadModelRequest>(),
            request_count,
        )
    };
    let results = unsafe {
        std::slice::from_raw_parts_mut(
            results.cast::<host::OreoReadModelResult>(),
            request_count,
        )
    };
    for (index, request) in requests.iter().enumerate() {
        results[index] = host::OreoReadModelResult {
            status: 0,
            kind: 2,
            payload: request.subject ^ (request.field_id as u64) ^ ((request.family as u64) << 32),
        };
    }
    0
}

#[test]
fn world_guard_bounds_reentrancy_depth_and_host_access() {
    let mut sim = Simulation::new();
    let rules = RuleSet::empty_for_test();
    assert_eq!(host::world_depth(), 0);
    host::with_world_guard(&mut sim, rules, || {
        assert_eq!(host::world_depth(), 1);
        assert!(host::host_world_access_permitted());
    });
    assert_eq!(host::world_depth(), 0);
    let permitted_over_deep = host::with_world_depth_override(
        host::MAX_WORLD_REENTRANCY_DEPTH + 1,
        host::host_world_access_permitted,
    );
    assert!(
        !permitted_over_deep,
        "host world access is refused beyond the reentrancy bound"
    );
    assert_eq!(host::world_depth(), 0);
}

/// The Host callbacks themselves (not only the helper) must refuse world
/// access past the reentrancy bound (error 7), and a callback on another
/// thread sees no thread-local world (error 2).
#[test]
fn host_callbacks_refuse_over_depth_and_foreign_thread() {
    let mut sim = Simulation::new();
    let rules = RuleSet::empty_for_test();
    let (get, set, action) = host::with_world_guard(&mut sim, rules, || {
        host::with_world_depth_override(host::MAX_WORLD_REENTRANCY_DEPTH + 1, || {
            let mut out = 0i64;
            let mut result = 0i64;
            let get = host::host_get(1, 3, &mut out);
            let set = host::host_set(1, 3, 100);
            let action = host::host_action(1034, 0, 7, &mut result);
            (get, set, action)
        })
    });
    assert_eq!(host::world_depth(), 0);
    assert_eq!(get, host::HOST_WORLD_REFUSED, "host_get refused over depth");
    assert_eq!(set, host::HOST_WORLD_REFUSED, "host_set refused over depth");
    assert_eq!(
        action,
        host::HOST_WORLD_REFUSED,
        "host_action refused over depth"
    );
    let foreign = std::thread::spawn(|| {
        let mut out = 0i64;
        host::host_get(1, 3, &mut out)
    })
    .join()
    .expect("foreign thread joins");
    assert_eq!(foreign, 2, "foreign thread sees no thread-local world");
    drop(sim);
}

/// Round 57: the Host `IniValue` callback reads the Round 55 final merged
/// raw extension INI store on the hook thread. Return contract: required
/// UTF-8 byte length > 0 and copy when the buffer fits; 0 when missing;
/// -1 invalid argument; -2 no rules/outside a hook world; -7 over-deep
/// access refused. The sizing query (null/0) never writes. Round 86 C1:
/// category 4 additionally answers the one-byte NUL wire marker for an
/// authored explicit empty (`Key=`), which the SDK decodes to `Empty`.
#[test]
fn host_ini_value_reads_final_merged_extension_metadata() {
    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         AuraRange=12\nEnabled=yes\nTag=alpha\nNote=αβ\n\
         [Oreo.Extensions.Mars.UI.UnitFilterBar]\n\
         Enabled=yes\nOrder=name, count ,asc\n\
         [Oreo.Extensions.Demo]\n\
         Mode=Alpha\nEmptyKey=\n",
    ))
    .expect("ini-value host rules");
    let mtnk = type_name_hash("MTNK");
    let demo = feature_section_hash("Oreo.Extensions.Demo");
    let filter_bar = feature_section_hash("Oreo.Extensions.Mars.UI.UnitFilterBar");
    assert_eq!(rules.extension_ini_value(0, mtnk, "AuraRange"), Some("12"));
    assert_eq!(rules.extension_ini_value(0, mtnk, "Tag"), Some("alpha"));
    // Round 86 (C1 alpha): category 4 retains final merged functional feature
    // sections keyed by FNV-1a of the ASCII-lowercased full section name.
    assert_eq!(rules.extension_ini_value(4, demo, "Mode"), Some("Alpha"));
    assert_eq!(
        rules.extension_ini_value(4, demo, "mode"),
        Some("Alpha"),
        "feature key lookup is ASCII case-insensitive"
    );
    assert_eq!(
        rules.extension_ini_value(4, filter_bar, "ORDER"),
        Some("name, count ,asc"),
        "raw list spacing is preserved"
    );
    assert_eq!(
        rules.extension_ini_value(4, demo, "EmptyKey"),
        None,
        "raw value API returns only non-empty strings"
    );
    assert_eq!(
        rules.extension_ini_state(4, demo, "EmptyKey"),
        ExtensionIniState::Empty,
        "Round 86 C1: explicit empty is retained as its own state"
    );
    assert_eq!(
        rules.extension_ini_state(4, demo, "MissingKey"),
        ExtensionIniState::Missing
    );
    let mut sim = Simulation::new();
    let key = b"AuraRange";
    let mut out = [0u8; 32];
    // Outside a hook world: the rules pointer is not installed.
    assert_eq!(
        host::host_ini_value(0, mtnk, key, IniValueBuffer::Buffer(&mut out[..])),
        -2,
        "outside a hook world the callback reports rules unavailable"
    );
    host::with_world_guard(&mut sim, &rules, || {
        // Sizing query: null buffer, zero capacity.
        let required = host::host_ini_value(0, mtnk, key, IniValueBuffer::Sizing);
        assert_eq!(required, 2, "AuraRange=12 requires two UTF-8 bytes");
        // Short buffer: required length is returned and nothing is written.
        let mut tiny = [0xAAu8; 1];
        let short = host::host_ini_value(0, mtnk, key, IniValueBuffer::Buffer(&mut tiny[..]));
        assert_eq!(short, required);
        assert_eq!(tiny, [0xAA], "a too-small buffer is left untouched");
        // Null buffer with non-zero capacity is still only a sizing query.
        let sized = host::host_ini_value(
            0,
            mtnk,
            key,
            IniValueBuffer::NullWithCapacity(out.len() as u32),
        );
        assert_eq!(sized, required);
        let written =
            host::host_ini_value(0, mtnk, key, IniValueBuffer::Buffer(&mut out[..]));
        assert_eq!(written, required);
        assert_eq!(&out[..written as usize], b"12", "found value bytes are copied");
        // Key lookup is ASCII case-insensitive (the store lowercases keys).
        for spelling in [&b"aurarange"[..], &b"AURARANGE"[..]] {
            let mut buffer = [0u8; 8];
            let status =
                host::host_ini_value(0, mtnk, spelling, IniValueBuffer::Buffer(&mut buffer[..]));
            assert_eq!(status, 2, "key casing is ASCII-insensitive");
            assert_eq!(&buffer[..2], b"12");
        }
        // Multi-byte UTF-8 value: required length is bytes, not chars.
        let note_key = b"Note";
        let note_required = host::host_ini_value(0, mtnk, note_key, IniValueBuffer::Sizing);
        let mut note = [0u8; 8];
        let note_written =
            host::host_ini_value(0, mtnk, note_key, IniValueBuffer::Buffer(&mut note[..]));
        assert_eq!(note_required, "αβ".len() as i32);
        assert_eq!(note_written, note_required);
        assert_eq!(&note[..note_written as usize], "αβ".as_bytes());
        // Round 86 (C1 alpha): category 4 reads functional feature sections
        // through this same callback. The hash operand is the
        // feature-section hash (lowercased full section name), not a type
        // name; keys are ASCII case-insensitive and values are raw strings.
        let mut mode = [0u8; 16];
        let mode_written =
            host::host_ini_value(4, demo, b"mode", IniValueBuffer::Buffer(&mut mode[..]));
        assert_eq!(mode_written, 5, "Mode=Alpha requires five UTF-8 bytes");
        assert_eq!(&mode[..mode_written as usize], b"Alpha");
        let order_required = "name, count ,asc".len() as i32;
        assert_eq!(
            host::host_ini_value(4, filter_bar, b"ORDER", IniValueBuffer::Sizing),
            order_required,
            "feature keys are ASCII case-insensitive"
        );
        let mut order = [0u8; 32];
        let order_written = host::host_ini_value(
            4,
            filter_bar,
            b"ORDER",
            IniValueBuffer::Buffer(&mut order[..]),
        );
        assert_eq!(order_written, order_required);
        assert_eq!(
            &order[..order_written as usize],
            b"name, count ,asc",
            "feature values are final merged raw strings"
        );
        assert_eq!(
            host::host_ini_value(
                4,
                type_name_hash("Oreo.Extensions.Demo"),
                b"Mode",
                IniValueBuffer::Sizing
            ),
            0,
            "the raw-cased section name is not the feature lookup hash"
        );
        assert_eq!(
            host::host_ini_value(
                4,
                feature_section_hash("OREO.EXTENSIONS.DEMO"),
                b"Mode",
                IniValueBuffer::Sizing
            ),
            5,
            "section names hash ASCII-case-insensitively"
        );
        assert_eq!(
            host::host_ini_value(4, demo, b"MissingKey", IniValueBuffer::Sizing),
            0,
            "a missing feature key answers missing"
        );
        assert_eq!(
            host::host_ini_value(4, demo, b"EmptyKey", IniValueBuffer::Sizing),
            1,
            "an explicitly empty feature value answers the one-byte NUL wire marker"
        );
        let mut empty_wire = [0xAAu8; 4];
        let empty_required = host::host_ini_value(
            4,
            demo,
            b"EmptyKey",
            IniValueBuffer::Buffer(&mut empty_wire[..]),
        );
        assert_eq!(empty_required, 1, "explicit-empty wire length is one byte");
        assert_eq!(
            &empty_wire[..1],
            b"\0",
            "explicit empty is encoded as a single NUL, never copied as a visible value"
        );
        assert_eq!(empty_wire[1..], [0xAA, 0xAA, 0xAA], "only the wire byte is written");
        assert_eq!(
            host::host_ini_value(
                4,
                demo,
                b"EmptyKey",
                IniValueBuffer::Buffer(&mut [])
            ),
            1,
            "a zero-capacity buffer still reports the required wire length without writing"
        );
        assert_eq!(
            host::host_ini_value(4, mtnk, key, IniValueBuffer::Sizing),
            0,
            "a type-name hash does not alias category 4"
        );
        assert_eq!(
            host::host_ini_value(0, demo, b"Mode", IniValueBuffer::Sizing),
            0,
            "a feature-section hash does not alias the Techno category"
        );
        assert_eq!(
            host::host_ini_value(
                4,
                feature_section_hash("Oreo.Extensions.NotAuthored"),
                key,
                IniValueBuffer::Sizing
            ),
            0,
            "an unauthored feature section answers missing"
        );
        // Missing key / unknown type / reserved category all answer 0.
        let missing_key = b"NotAuthored";
        assert_eq!(
            host::host_ini_value(0, mtnk, missing_key, IniValueBuffer::Sizing),
            0,
            "an unauthored key is missing"
        );
        assert_eq!(
            host::host_ini_value(
                0,
                type_name_hash("NoSuchType"),
                key,
                IniValueBuffer::Sizing
            ),
            0,
            "an unknown type hash is missing"
        );
        assert_eq!(
            host::host_ini_value(5, mtnk, key, IniValueBuffer::Sizing),
            0,
            "an unsupported category-5 key answers missing"
        );
        assert_eq!(
            host::host_ini_value(6, mtnk, key, IniValueBuffer::Sizing),
            0,
            "a reserved category byte answers missing"
        );
        // Invalid arguments: null key, empty key, non-UTF-8 key, category > 255.
        assert_eq!(
            host::host_ini_value_with_null_key(0, mtnk, 3),
            -1,
            "null key pointer is rejected"
        );
        assert_eq!(
            host::host_ini_value(0, mtnk, &[], IniValueBuffer::Sizing),
            -1,
            "empty key is rejected"
        );
        let invalid_utf8 = [0xFFu8, 0xFE];
        assert_eq!(
            host::host_ini_value(0, mtnk, &invalid_utf8, IniValueBuffer::Sizing),
            -1,
            "non-UTF-8 key is rejected"
        );
        assert_eq!(
            host::host_ini_value(256, mtnk, key, IniValueBuffer::Sizing),
            -1,
            "category above 255 is rejected"
        );
        // Foreign thread inside the guard: no thread-local rules pointer.
        let foreign = std::thread::spawn(move || {
            host::host_ini_value(0, mtnk, b"AuraRange", IniValueBuffer::Sizing)
        })
        .join()
        .expect("foreign ini_value caller joins");
        assert_eq!(foreign, -2, "foreign thread sees no thread-local rules");
        // Over-deep reentrancy is refused with the shared host status 7.
        let refused = host::with_world_depth_override(
            host::MAX_WORLD_REENTRANCY_DEPTH + 1,
            || host::host_ini_value(0, mtnk, key, IniValueBuffer::Sizing),
        );
        assert_eq!(refused, -7, "over-deep access is refused");
    });
    assert_eq!(host::world_depth(), 0);
}

/// Round 86: category 5 (`EXTENSION_INI_CATEGORY_TYPE_TEXT`) resolves
/// read-only type/ART text metadata on read through the real Host `IniValue`
/// callback and a rules + fixed-ART `RuleSet` world. Values are final parsed
/// strings (borrowed from the resolved `ObjectType`/bound ART registry), keys
/// are ASCII case-insensitive, and unknown types/keys or `None`/empty fields
/// answer `0` like other missing values. Category 5 is never stored and does
/// not alter categories 0-4.
#[test]
fn host_ini_value_reads_resolved_type_text_metadata_category_five() {
    let rules_ini = clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n1=GHOST\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         AuraRange=12\n\
         Name=Name:MTNK\nUIName=Name:MTNKDisplay\nImage=HTNK\nArmor=heavy\n\
         [GHOST]\nStrength=200\n",
    );
    let art_ini = IniFile::from_str(
        "[HTNK]\n\
         Image=BODY\n\
         Cameo=cameo.shp\n\
         AltCameo=altcameo.shp\n\
         CameoPCX=cameo.pcx\n\
         AltCameoPCX=altcameo.pcx\n\
         CameoPicture=cameo.png\n\
         AltCameoPicture=altcameo.png\n",
    );
    let mut rules = RuleSet::from_ini_with_fixed_art_for_test(&rules_ini, &art_ini)
        .expect("category-5 host rules load");
    rules.install_art_data(ArtRegistry::from_ini(&art_ini));
    let mtnk = type_name_hash("MTNK");
    let ghost = type_name_hash("GHOST");
    // Category 5 is computed on read, not retained in the extension INI map.
    assert_eq!(rules.extension_ini_value(5, mtnk, "Id"), None);
    assert!(
        rules
            .extension_ini_entries()
            .all(|(category, _, _, _)| category < 5)
    );

    let mut sim = Simulation::new();
    host::with_world_guard(&mut sim, &rules, || {
        for (key, expected) in [
            ("Id", "MTNK"),
            ("GroupAs", "MTNK"),
            ("Name", "Name:MTNK"),
            ("UiName", "Name:MTNKDisplay"),
            ("Image", "HTNK"),
            ("Armor", "heavy"),
            ("ArtImage", "BODY"),
            ("Cameo", "cameo.shp"),
            ("AltCameo", "altcameo.shp"),
            ("CameoPCX", "cameo.pcx"),
            ("AltCameoPCX", "altcameo.pcx"),
            ("CameoPicture", "cameo.png"),
            ("AltCameoPicture", "altcameo.png"),
        ] {
            let mut buffer = [0u8; 64];
            let written = host::host_ini_value(
                5,
                mtnk,
                key.as_bytes(),
                IniValueBuffer::Buffer(&mut buffer[..]),
            );
            assert_eq!(
                written,
                expected.len() as i32,
                "category-5 {key} required byte length"
            );
            assert_eq!(
                &buffer[..written as usize],
                expected.as_bytes(),
                "category-5 {key} value bytes"
            );
        }
        // Sizing query writes nothing.
        assert_eq!(
            host::host_ini_value(5, mtnk, b"CameoPCX", IniValueBuffer::Sizing),
            "cameo.pcx".len() as i32
        );
        // A too-small buffer returns the required length and is left untouched.
        let mut tiny = [0xAAu8; 3];
        let required = host::host_ini_value(
            5,
            mtnk,
            b"AltCameoPicture",
            IniValueBuffer::Buffer(&mut tiny[..]),
        );
        assert_eq!(required, "altcameo.png".len() as i32);
        assert_eq!(tiny, [0xAA; 3], "a too-small buffer is left untouched");
        // Key lookup is ASCII case-insensitive.
        let mut group = [0u8; 8];
        let written = host::host_ini_value(
            5,
            mtnk,
            b"groupas",
            IniValueBuffer::Buffer(&mut group[..]),
        );
        assert_eq!(written, 4);
        assert_eq!(&group[..4], b"MTNK");
        let mut art_image = [0u8; 8];
        let written = host::host_ini_value(
            5,
            mtnk,
            b"ARTIMAGE",
            IniValueBuffer::Buffer(&mut art_image[..]),
        );
        assert_eq!(written, 4);
        assert_eq!(&art_image[..4], b"BODY");

        // GHOST keeps the rules defaults (Image defaults to the id, Armor to
        // "none") and has no ART section: its ART keys are `None` -> missing.
        let mut buffer = [0u8; 32];
        let written =
            host::host_ini_value(5, ghost, b"Image", IniValueBuffer::Buffer(&mut buffer[..]));
        assert_eq!(written, 5);
        assert_eq!(&buffer[..5], b"GHOST");
        let written =
            host::host_ini_value(5, ghost, b"Armor", IniValueBuffer::Buffer(&mut buffer[..]));
        assert_eq!(written, 4);
        assert_eq!(&buffer[..4], b"none");
        for key in [
            &b"Name"[..],
            &b"UiName"[..],
            &b"ArtImage"[..],
            &b"Cameo"[..],
            &b"CameoPCX"[..],
        ] {
            assert_eq!(
                host::host_ini_value(5, ghost, key, IniValueBuffer::Sizing),
                0,
                "GHOST has no resolved {} for category 5",
                String::from_utf8_lossy(key)
            );
        }

        // Unknown type hash, case-mismatched type hash, unsupported key and
        // raw rules keys that are not part of category 5 all answer 0.
        for key in [&b"Id"[..], &b"GroupAs"[..], &b"Image"[..], &b"Armor"[..]] {
            assert_eq!(
                host::host_ini_value(
                    5,
                    type_name_hash("NoSuchType"),
                    key,
                    IniValueBuffer::Sizing
                ),
                0,
                "unknown type hash is missing"
            );
        }
        assert_eq!(
            host::host_ini_value(
                5,
                type_name_hash("mtnk"),
                b"Id",
                IniValueBuffer::Sizing
            ),
            0,
            "type-name hash lookup is byte-exact and case-sensitive"
        );
        for key in [&b"AuraRange"[..], &b"Strength"[..], &b"NotAKey"[..]] {
            assert_eq!(
                host::host_ini_value(5, mtnk, key, IniValueBuffer::Sizing),
                0,
                "unsupported category-5 key is missing"
            );
        }
        // Generic argument validation still applies to category 5.
        assert_eq!(
            host::host_ini_value(5, mtnk, &[], IniValueBuffer::Sizing),
            -1,
            "empty key is rejected for category 5"
        );
        assert_eq!(
            host::host_ini_value(6, mtnk, b"Id", IniValueBuffer::Sizing),
            0,
            "category bytes above 5 remain reserved and answer missing"
        );

        // Categories 0-4 keep their existing behavior; computed category-5
        // keys are not stored there.
        let mut raw = [0u8; 8];
        let written =
            host::host_ini_value(0, mtnk, b"AuraRange", IniValueBuffer::Buffer(&mut raw[..]));
        assert_eq!(written, 2);
        assert_eq!(&raw[..2], b"12");
        for key in [&b"Id"[..], &b"GroupAs"[..], &b"ArtImage"[..], &b"Cameo"[..]] {
            assert_eq!(
                host::host_ini_value(0, mtnk, key, IniValueBuffer::Sizing),
                0,
                "category-5 key is not stored under category 0"
            );
            assert_eq!(
                host::host_ini_value(1, mtnk, key, IniValueBuffer::Sizing),
                0,
                "category-5 key is not stored under category 1"
            );
        }
    });
    assert_eq!(host::world_depth(), 0);
}

/// D20 1C hardening: while a decision Hook 16/17 dispatches, the Host
/// callbacks themselves must refuse Set, every non-Log Action and Modify
/// with the explicit status 8 without queueing anything, while Get and
/// Log keep working and the guard is restored/cleared correctly.
#[test]
fn decision_hooks_refuse_host_writes_with_status_8() {
    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
    ))
    .expect("decision read-only unit rules");
    let mut sim = rival_arena(&rules, 0x7055_0000_0012);
    let id = sim
        .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
        .expect("read-only probe tank spawns");
    sim.entity_mut_for_test(id)
        .expect("read-only probe tank")
        .health
        .set_for_test(280);
    let russian = sim.houses().order().get(0).copied().expect("Russians house");
    let credits_before = sim
        .houses()
        .get(&russian)
        .expect("Russians state")
        .economy()
        .credits();

    // Install the same thread-local world/frame/read-only state a damage
    // decision callback observes.
    let ((), queued) = host::with_safe_dispatch_frame(|| {
        host::with_world_guard(&mut sim, &rules, || {
            let _readonly16 = host::enter_decision_readonly_hook(16);
            assert_eq!(host::decision_readonly_hook(), Some(16));
            {
                let _readonly17 = host::enter_decision_readonly_hook(17);
                assert_eq!(host::decision_readonly_hook(), Some(17));
                assert_eq!(
                    host::host_set(id, 3, 300),
                    host::HOST_DECISION_READONLY_REFUSED,
                    "nested guard keeps writes refused"
                );
            }
            assert_eq!(
                host::decision_readonly_hook(),
                Some(16),
                "nested guard restores the outer decision hook"
            );
            let mut out = 0i64;
            assert_eq!(
                host::host_get(id, 3, &mut out),
                0,
                "Get stays available in decision hooks"
            );
            assert_eq!(out, 280, "Get returns the authoritative Health");
            let mut result: i64;
            assert_eq!(
                host::host_set(id, 3, 300),
                host::HOST_DECISION_READONLY_REFUSED,
                "Set Health refused with status 8"
            );
            assert_eq!(
                host::host_set(id, 1, 0x0000_8000_0000_0000),
                host::HOST_DECISION_READONLY_REFUSED,
                "Set Owner refused with status 8"
            );
            // The receipt starts at the sentinel 7 before the first refused
            // action and every refusal must leave it untouched, so each later
            // action also starts at 7.
            result = 7;
            for action in [1007i32, 1006, 1004, 1005, 1015, 1022] {
                assert_eq!(
                    host::host_action(action, id, 25, &mut result),
                    host::HOST_DECISION_READONLY_REFUSED,
                    "write action {action} refused with status 8"
                );
                assert_eq!(
                    result, 7,
                    "refused action {action} leaves the out receipt untouched"
                );
            }
            result = 9;
            assert_eq!(
                host::host_modify(id, 39, 0, 0x10000, -1, 0, 0, &mut result),
                host::HOST_DECISION_READONLY_REFUSED,
                "Modify refused with status 8"
            );
            assert_eq!(result, 9, "refused Modify leaves the out handle untouched");
            let mut logged = 0i64;
            assert_eq!(
                host::host_action(1034, 0, 4242, &mut logged),
                0,
                "Log action stays available in decision hooks"
            );
            assert_eq!(logged, 4242, "Log returns its immediate value");
        });
    });
    assert_eq!(
        host::decision_readonly_hook(),
        None,
        "guard restores read-write state"
    );
    assert_eq!(queued, 0, "refused Host writes enqueue nothing");
    let entity = sim.entity_mut_for_test(id).expect("tank still alive");
    assert_eq!(entity.health.current(), 280, "refused writes did not change Health");
    assert_eq!(
        sim.houses()
            .get(&russian)
            .expect("Russians state")
            .economy()
            .credits(),
        credits_before,
        "refused AddMoney did not change credits"
    );
}

/// Round 45/61: read-only house credit visibility (`Money` property 82) plus
/// enqueue-time prevalidation mirrors for the newly guarded Actions.
///
/// Moved from `sim::ext_native::tests` in Round 61 (second split slice). The
/// original set `CURRENT_WORLD`/`CURRENT_RULES` and pushed/popped
/// `SAFE_FRAMES` by hand; here `host::with_world_safe_frame` installs the
/// world pointers plus one frame and drains it through the production
/// `drain_safe_commands` on scope exit, `host::with_host_world` reads Money
/// after the drain, and `host::with_safe_dispatch_frame` checks that the
/// rejected enqueue-time calls queue nothing. Assertions are unchanged.
#[test]
fn host_money_read_and_action_prevalidation_contract() {
    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n",
    ))
    .expect("money/prevalidation rules");
    let mut sim = rival_arena(&rules, 0x7055_0000_0024);
    let id = sim
        .spawn_object("MTNK", "Russians", 7, 7, 0, &rules)
        .expect("prevalidation tank spawns");
    sim.entity_mut_for_test(id)
        .expect("prevalidation tank")
        .health
        .set_for_test(250);
    let russian = sim.houses().order().get(0).copied().expect("Russians house");
    let credits_before = sim
        .houses()
        .get(&russian)
        .expect("Russians state")
        .economy()
        .credits();
    let house_ref = 0x0000_8000_0000_0000u64;
    let mut result = 0i64;

    // World context + one fresh safe-dispatch frame; the frame is popped and
    // drained through the production drain on scope exit.
    host::with_world_safe_frame(&mut sim, &rules, |sim, rules| {
        let mut money = 0i64;
        assert_eq!(
            host::host_get(house_ref, host::HOST_PROPERTY_MONEY, &mut money),
            0,
            "Money(82) reads a house reference before entity lookup"
        );
        assert_eq!(
            money,
            i64::from(credits_before),
            "Money returns the authoritative pre-drain credits"
        );
        assert_eq!(
            host::safe_handle_action(sim, rules, 1015, house_ref, 25, &mut result),
            0
        );
        assert_eq!(result, 1);
        let mut pending_money = 0i64;
        assert_eq!(
            host::host_get(house_ref, host::HOST_PROPERTY_MONEY, &mut pending_money),
            0
        );
        assert_eq!(
            pending_money,
            i64::from(credits_before),
            "queued AddMoney is not overlaid on Money Get in the same callback"
        );
    });

    host::with_host_world(&sim, &rules, || {
        let mut after_money = 0i64;
        assert_eq!(
            host::host_get(house_ref, host::HOST_PROPERTY_MONEY, &mut after_money),
            0
        );
        assert_eq!(
            after_money,
            i64::from(credits_before) + 25,
            "after drain, Money(82) exposes the committed AddMoney result to later callbacks"
        );
    });

    // Invalid enqueue-time inputs are now rejected before receipt 1 and
    // leave the SafeFrame queue empty.
    result = 0;
    let ((), queued) = host::with_safe_dispatch_frame(|| {
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1006, id, -1, &mut result),
            5,
            "Damage rejects a negative amount at enqueue"
        );
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1000, id, 2, &mut result),
            5,
            "FireWeapon rejects a slot outside 0/1 at enqueue"
        );
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1000, id, 0, &mut result),
            3,
            "FireWeapon rejects a shooter without an attack target at enqueue"
        );
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1003, id, -1, &mut result),
            5,
            "AttachAnim rejects an invalid AnimType index at enqueue"
        );
        let cell = host::cell_ref(5, 5);
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1002, cell as u64, -1, &mut result),
            5,
            "SpawnAnim rejects an invalid AnimType index at enqueue"
        );
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1026, cell as u64, -1, &mut result),
            5,
            "DetonateWarhead rejects a negative damage value at enqueue"
        );
        assert_eq!(
            host::safe_handle_action(&sim, &rules, 1024, 9999, 1, &mut result),
            5,
            "SetVar rejects an unknown declared variable id at enqueue"
        );
        assert_eq!(
            host::action_targets_entity_slot(1024),
            false,
            "SetVar target is a variable id, never an entity slot"
        );
        assert_eq!(host::action_targets_entity_slot(1006), true);
    });
    assert_eq!(
        queued, 0,
        "all rejected calls left the deferred queue empty"
    );
}

/// Round 86: the generic read-only object properties appended to Host `Get`
/// (`OreoProperty.Experience` 15, `Storage` 17, `Transport` 18,
/// `PassengerCount` 19, `TransportSpaceLeft` 20, `DisguiseType` 23,
/// `DisguiseOwner` 24, `Facing` 27, `TurretFacing` 28, `Armor` 29, `DoorOpen`
/// 36, `Animating` 37) read through the wasm modules' `ext_modules::Reader`.
/// A constructed arena fixture proves the values without a pack or runtime.
#[test]
fn host_get_generic_object_properties_reuse_the_module_reader() {
    use vera20k_core::sim::movement::FacingClass;
    use vera20k_core::sim::passenger::{PassengerCargo, PassengerRole};

    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         Armor=medium\nTurret=yes\nPassengers=7\n",
    ))
    .expect("generic property rules");
    let mut sim = rival_arena(&rules, 0x7055_0000_0086);
    let carrier = sim
        .spawn_object("MTNK", "Russians", 6, 6, 0, &rules)
        .expect("carrier tank spawns");
    let rider = sim
        .spawn_object("MTNK", "Russians", 8, 8, 0, &rules)
        .expect("rider tank spawns");

    {
        let entity = sim.entity_mut_for_test(carrier).expect("carrier entity");
        entity.veterancy.set_veteran();
        entity.body_facing = FacingClass::new(0x4000, 5);
        entity.barrel_facing = Some(FacingClass::new(0xC000, 5));
        let mut cargo = PassengerCargo::new(7, 10.0);
        cargo.board_forced_chain(&[(501, 1.0), (502, 2.0)]);
        entity.set_passenger_role_for_test(PassengerRole::transport(cargo));
    }
    {
        let entity = sim.entity_mut_for_test(rider).expect("rider entity");
        entity.veterancy.set_elite();
        entity.set_passenger_role_for_test(PassengerRole::inside_for_test(4242, false));
    }

    host::with_host_world(&sim, &rules, || {
        let get = |subject: u64, property: i32| {
            let mut out = -1i64;
            let status = host::host_get(subject, property, &mut out);
            (status, out)
        };

        // Existing arms keep their behavior: Health (3) and the custom
        // TypeNameHash (26) are untouched, and unknown ids still return 4.
        assert_eq!(get(carrier, 3), (0, 300), "existing Health arm");
        assert_eq!(
            get(carrier, 26),
            (0, type_name_hash("MTNK") as i64),
            "property 26 stays the custom TypeNameHash, not wasm Moving"
        );
        assert_eq!(get(carrier, 99), (4, -1), "unknown property is rejected");

        // Carrier: role Transport with two riders of total Size 3 in a hold
        // of Passengers=7, veteran, body/turret headings and Armor=medium.
        assert_eq!(get(carrier, 15), (0, 100), "Experience: veteran is 100%");
        assert_eq!(get(carrier, 17), (0, 0), "Storage: a plain tank holds no bales");
        assert_eq!(get(carrier, 18), (0, 0), "Transport: a carrier is not inside another transport");
        assert_eq!(get(carrier, 19), (0, 2), "PassengerCount: two carried riders");
        assert_eq!(get(carrier, 20), (0, 4), "TransportSpaceLeft: Passengers 7 - Size 3");
        assert_eq!(get(carrier, 23), (0, 0), "DisguiseType: undisguised reads 0");
        assert_eq!(get(carrier, 24), (0, 0), "DisguiseOwner: undisguised reads the zero reference");
        assert_eq!(get(carrier, 27), (0, 0x40), "Facing: high byte of body heading 0x4000");
        assert_eq!(get(carrier, 28), (0, 0xC0), "TurretFacing: high byte of turret heading 0xC000");
        assert_eq!(get(carrier, 29), (0, 4), "ArmorType: Armor=medium binds armor index 4");
        assert_eq!(get(carrier, 36), (0, 0), "DoorOpen: a freshly spawned door is closed");
        assert_eq!(
            get(carrier, 37),
            (4, -1),
            "Animating: Reader Unsupported on a non-structure stays host status 4, not a zero success"
        );

        // Rider: elite passenger inside transport subject 4242.
        assert_eq!(get(rider, 15), (0, 200), "Experience: elite is 200%");
        assert_eq!(get(rider, 18), (0, 4242), "Transport: raw inside-transport subject id");
        assert_eq!(get(rider, 19), (0, 0), "PassengerCount: a passenger carries none");
        assert_eq!(get(rider, 20), (0, 0), "TransportSpaceLeft: no hold, no garrison");
    });
}

/// Round 86: resolved type-level metadata for Mars UnitFilterBar /
/// BatchBoarding. Host `Get` exposes four custom read-only properties whose
/// IDs sit above every wasm `PROPERTIES` id (0..=250) so no module property
/// number is reinterpreted:
/// * 251 `PassengerCapacity`: raw signed `Passengers=` (i64 widened, negatives
///   preserved);
/// * 252 `SizeLimitBits`: raw IEEE-754 binary64 bits of `SizeLimit=`;
/// * 253 `TypeInsignificant`: authored `Insignificant=` byte;
/// * 254 `TypeDontScore`: authored `DontScore=` byte.
/// The real rules fixture proves an authored transport type, an unflagged type
/// with its own capacity, and a negative signed capacity; values come from the
/// resolved `ObjectType` the object's interned type reference names.
#[test]
fn host_get_type_level_techno_metadata_uses_the_resolved_object_type() {
    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n1=HARV\n2=NEGV\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         Passengers=7\nSizeLimit=2.5\nInsignificant=yes\nDontScore=yes\n\
         [HARV]\nOwner=Americans,Russians\nCost=1400\nTechLevel=1\nStrength=1000\nSight=6\n\
         Passengers=5\n\
         [NEGV]\nOwner=Americans,Russians\nCost=500\nTechLevel=1\nStrength=200\nSight=6\n\
         Passengers=-3\n",
    ))
    .expect("type-level metadata rules");
    let mut sim = rival_arena(&rules, 0x7055_0000_0087);
    let flagged = sim
        .spawn_object("MTNK", "Russians", 6, 6, 0, &rules)
        .expect("flagged transport type spawns");
    let unflagged = sim
        .spawn_object("HARV", "Russians", 8, 8, 0, &rules)
        .expect("unflagged type spawns");
    let negative = sim
        .spawn_object("NEGV", "Russians", 10, 10, 0, &rules)
        .expect("negative-capacity type spawns");

    host::with_host_world(&sim, &rules, || {
        let get = |subject: u64, property: i32| {
            let mut out = -1i64;
            let status = host::host_get(subject, property, &mut out);
            (status, out)
        };

        // MTNK: Passengers=7, SizeLimit=2.5, Insignificant=yes, DontScore=yes.
        const SIZE_LIMIT_2_5_BITS: i64 = 0x4004_0000_0000_0000;
        assert_eq!(
            get(flagged, 251),
            (0, 7),
            "PassengerCapacity: signed Passengers=7 widened to i64"
        );
        let raw_bits = get(flagged, 252);
        assert_eq!(
            raw_bits,
            (0, SIZE_LIMIT_2_5_BITS),
            "SizeLimitBits: raw IEEE-754 binary64 bits of SizeLimit=2.5"
        );
        assert_eq!(
            raw_bits.1,
            2.5_f64.to_bits() as i64,
            "SizeLimitBits matches the native f64 bit pattern"
        );
        assert_eq!(
            f64::from_bits(raw_bits.1 as u64),
            2.5,
            "decoding the raw IEEE-754 bits recovers 2.5 (the SDK's Int64BitsToDouble decode)"
        );
        assert_eq!(get(flagged, 253), (0, 1), "TypeInsignificant: Insignificant=yes");
        assert_eq!(get(flagged, 254), (0, 1), "TypeDontScore: DontScore=yes");

        // HARV: unflagged type with Passengers=5 and no SizeLimit= key, so
        // the flags read 0 and the native binary64 constructor seed is +0.0.
        assert_eq!(
            get(unflagged, 251),
            (0, 5),
            "PassengerCapacity: capacity is independent of the type flags"
        );
        assert_eq!(get(unflagged, 252), (0, 0), "SizeLimitBits: default SizeLimit=0.0 bits");
        assert_eq!(get(unflagged, 253), (0, 0), "TypeInsignificant: absent Insignificant= is 0");
        assert_eq!(get(unflagged, 254), (0, 0), "TypeDontScore: absent DontScore= is 0");

        // NEGV: Passengers=-3 is kept as the raw signed native value rather
        // than being clamped or cast to an unsigned hold size.
        assert_eq!(
            get(negative, 251),
            (0, -3),
            "PassengerCapacity: negative signed Passengers= is preserved"
        );
        assert_eq!(get(negative, 252), (0, 0), "SizeLimitBits: default SizeLimit=0.0 bits");
        assert_eq!(get(negative, 253), (0, 0), "TypeInsignificant: absent Insignificant= is 0");
        assert_eq!(get(negative, 254), (0, 0), "TypeDontScore: absent DontScore= is 0");

        // Module property numbers (including 90 Kills and 250 FrameAngle) stay
        // outside this custom binding range: Host Get still rejects them.
        assert_eq!(
            get(flagged, 90),
            (4, -1),
            "wasm house property 90 (Kills) is not reinterpreted"
        );
        assert_eq!(
            get(flagged, 250),
            (4, -1),
            "last wasm property 250 (FrameAngle) is not overridden"
        );
    });
}

/// Round 86: generic per-passenger roster subjects for extensions that
/// enumerate loaded passengers/garrison occupants and combine them with
/// `PassengerCount`, `TransportSubject`, `PassengerCapacity` and
/// `SizeLimit`. Custom read-only Host `Get` properties 300..=427
/// (`PassengerSlotFirst` .. + `PassengerSlotCount` - 1) index the same
/// authoritative role `PassengerCount` sums: cargo passengers first in
/// CargoClass list order, then building garrison occupants in vector order.
/// Out-of-range/empty slots answer host status 3 (Gone); 299 and 428 stay
/// unbound and answer 4 (Unsupported). Existing IDs keep their behavior.
#[test]
fn host_get_passenger_roster_slots_follow_cargo_then_garrison_order() {
    use vera20k_core::sim::passenger::{PassengerCargo, PassengerRole};

    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [BuildingTypes]\n0=GAPILE\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         Passengers=7\nSizeLimit=10\n\
         [GAPILE]\nOwner=Americans,Russians\nCost=500\nTechLevel=1\nStrength=500\nSight=6\n\
         MaxNumberOccupants=5\n",
    ))
    .expect("roster rules");
    let mut sim = rival_arena(&rules, 0x7055_0000_0088);
    let carrier = sim
        .spawn_object("MTNK", "Russians", 6, 6, 0, &rules)
        .expect("carrier tank spawns");
    let plain = sim
        .spawn_object("MTNK", "Russians", 10, 6, 0, &rules)
        .expect("plain tank spawns");
    let full = sim
        .spawn_object("MTNK", "Russians", 14, 6, 0, &rules)
        .expect("full-roster tank spawns");
    let barracks = sim
        .spawn_object("GAPILE", "Russians", 20, 20, 0, &rules)
        .expect("barracks spawns");

    // Carrier: two cargo passengers (CargoClass head order 501, 502) plus two
    // independent garrison occupants (701, 702) on the same role.
    {
        let entity = sim.entity_mut_for_test(carrier).expect("carrier entity");
        let mut cargo = PassengerCargo::new(7, 10.0);
        cargo.board_forced_chain(&[(501, 1.0), (502, 2.0)]);
        let mut role = PassengerRole::transport(cargo);
        role.set_occupants_for_test(vec![701, 702], 0);
        entity.set_passenger_role_for_test(role);
    }
    // Full roster: exactly PassengerSlotCount (128) occupants fill 300..=427.
    {
        let entity = sim.entity_mut_for_test(full).expect("full-roster entity");
        let mut role = PassengerRole::default();
        role.set_occupants_for_test((1000..1128).collect(), 0);
        entity.set_passenger_role_for_test(role);
    }
    // Building: a real Structure with only garrison occupants, no cargo hold.
    {
        let entity = sim
            .entity_mut_for_test(barracks)
            .expect("barracks entity");
        let mut role = PassengerRole::default();
        role.set_occupants_for_test(vec![801, 802, 803], 0);
        entity.set_passenger_role_for_test(role);
    }

    host::with_host_world(&sim, &rules, || {
        let get = |subject: u64, property: i32| {
            let mut out = -1i64;
            let status = host::host_get(subject, property, &mut out);
            (status, out)
        };

        // Mixed carrier: PassengerCount is cargo (2) + occupants (2), and the
        // roster lists cargo first, then occupants.
        assert_eq!(
            get(carrier, 19),
            (0, 4),
            "PassengerCount sums two cargo passengers and two garrison occupants"
        );
        assert_eq!(get(carrier, 300), (0, 501), "slot 0: first cargo passenger");
        assert_eq!(get(carrier, 301), (0, 502), "slot 1: second cargo passenger");
        assert_eq!(get(carrier, 302), (0, 701), "slot 2: first garrison occupant");
        assert_eq!(get(carrier, 303), (0, 702), "slot 3: second garrison occupant");
        assert_eq!(
            get(carrier, 304),
            (3, -1),
            "first slot past PassengerCount is Gone, out untouched"
        );
        assert_eq!(
            get(carrier, 427),
            (3, -1),
            "last reserved roster slot is Gone when empty"
        );
        assert_eq!(
            get(carrier, 299),
            (4, -1),
            "property 299 just below the roster is not reinterpreted"
        );
        assert_eq!(
            get(carrier, 428),
            (4, -1),
            "property 428 just above the roster is not reinterpreted"
        );
        // Existing properties on the same carrier keep their values.
        assert_eq!(get(carrier, 251), (0, 7), "PassengerCapacity stays Passengers=7");
        assert_eq!(
            get(carrier, 20),
            (0, 4),
            "TransportSpaceLeft stays Passengers=7 less cargo Size=3"
        );
        assert_eq!(get(carrier, 18), (0, 0), "Transport stays 0: carrier is not inside");

        // Non-transport without a role: zero passengers, every slot is Gone.
        assert_eq!(get(plain, 19), (0, 0), "plain tank has PassengerCount 0");
        assert_eq!(get(plain, 300), (3, -1), "non-transport slot 300 is Gone");
        assert_eq!(get(plain, 427), (3, -1), "non-transport slot 427 is Gone");

        // Inclusive upper bound: 128 occupants occupy 300..=427 exactly.
        assert_eq!(get(full, 19), (0, 128), "full roster PassengerCount is 128");
        assert_eq!(get(full, 300), (0, 1000), "first roster slot");
        assert_eq!(get(full, 427), (0, 1127), "last roster slot 427 is readable");
        assert_eq!(get(full, 428), (4, -1), "property 428 is outside the roster");

        // Real building garrison: occupants alone fill the roster from 300.
        assert_eq!(
            get(barracks, 19),
            (0, 3),
            "garrison building PassengerCount is its occupant count"
        );
        assert_eq!(get(barracks, 300), (0, 801), "garrison slot 0");
        assert_eq!(get(barracks, 301), (0, 802), "garrison slot 1");
        assert_eq!(get(barracks, 302), (0, 803), "garrison slot 2");
        assert_eq!(
            get(barracks, 303),
            (3, -1),
            "garrison slot past the occupant count is Gone"
        );
    });
}

/// Round 86 C1: the real Host `IniValue` callback keeps missing, explicit
/// empty and non-empty feature values distinct across rules/mode/map layers.
/// Category 4 answers the one-byte NUL wire marker for an explicit empty;
/// missing answers `0`, a value copies its raw bytes, and categories 0-3 never
/// emit the marker.
#[test]
fn host_ini_value_distinguishes_missing_and_explicit_empty_feature_values() {
    let mut layers = RulesLayerStack::new(IniFile::from_str(
        "[VehicleTypes]\n\
         0=MTNK\n\
         [MTNK]\n\
         Strength=400\n\
         AuraRange=\n\
         [Oreo.Extensions.HostLayer]\n\
         Mode=Alpha\n\
         Title=Base Title\n\
         Keep=yes\n",
    ));
    layers.push(
        RulesLayerKind::LangRule,
        IniFile::from_str(
            "[Oreo.Extensions.HostLayer]\nMode=\nTitle=\nOnlyEmpty=\n",
        ),
    );
    layers.push(
        RulesLayerKind::Scenario,
        IniFile::from_str(
            "[Oreo.Extensions.HostLayer]\nMode=MapMode\nTitle=\n",
        ),
    );
    let rules = RuleSet::from_rules_layers(&layers).expect("layered feature host rules load");
    let section = feature_section_hash("Oreo.Extensions.HostLayer");
    let mtnk = type_name_hash("MTNK");
    assert_eq!(
        rules.extension_ini_state(4, section, "Mode"),
        vera20k_core::rules::extension_ini::ExtensionIniState::Value("MapMode")
    );
    assert_eq!(
        rules.extension_ini_state(4, section, "Title"),
        vera20k_core::rules::extension_ini::ExtensionIniState::Empty
    );
    assert_eq!(
        rules.extension_ini_state(4, section, "OnlyEmpty"),
        vera20k_core::rules::extension_ini::ExtensionIniState::Empty
    );
    assert_eq!(
        rules.extension_ini_state(4, section, "MissingKey"),
        vera20k_core::rules::extension_ini::ExtensionIniState::Missing
    );
    assert_eq!(
        rules.extension_ini_state(0, mtnk, "AuraRange"),
        vera20k_core::rules::extension_ini::ExtensionIniState::Missing,
        "category 0 still drops an authored empty value"
    );

    let mut sim = Simulation::new();
    host::with_world_guard(&mut sim, &rules, || {
        // Revived by the later scenario layer under the same exact spelling.
        let mut mode = [0u8; 8];
        let mode_written =
            host::host_ini_value(4, section, b"Mode", IniValueBuffer::Buffer(&mut mode[..]));
        assert_eq!(mode_written, 7);
        assert_eq!(&mode[..7], b"MapMode");

        // Explicit empties answer the one-byte NUL wire marker on every key
        // casing, including an empty introduced by the language layer and
        // cleared again by the scenario layer.
        for key in [&b"Title"[..], &b"TITLE"[..], &b"OnlyEmpty"[..], &b"onlyempty"[..]] {
            assert_eq!(
                host::host_ini_value(4, section, key, IniValueBuffer::Sizing),
                1,
                "explicit-empty wire length for {:?}",
                String::from_utf8_lossy(key)
            );
            let mut wire = [0xAAu8; 2];
            let written =
                host::host_ini_value(4, section, key, IniValueBuffer::Buffer(&mut wire[..]));
            assert_eq!(written, 1);
            assert_eq!(&wire[..1], b"\0", "explicit empty is the NUL wire marker");
            assert_eq!(wire[1], 0xAA, "only the one wire byte is written");
        }
        // Missing feature key remains 0, distinct from the marker above.
        assert_eq!(
            host::host_ini_value(4, section, b"MissingKey", IniValueBuffer::Sizing),
            0
        );
        // Untouched value stays a raw value string.
        let mut keep = [0u8; 4];
        let keep_written =
            host::host_ini_value(4, section, b"Keep", IniValueBuffer::Buffer(&mut keep[..]));
        assert_eq!(keep_written, 3);
        assert_eq!(&keep[..3], b"yes");
        // Categories 0-3 keep their native behavior: an authored empty is not
        // stored and does not emit the category-4 marker.
        assert_eq!(
            host::host_ini_value(0, mtnk, b"AuraRange", IniValueBuffer::Sizing),
            0,
            "category 0 empty is still missing, never the feature marker"
        );
        // The section hash must be the feature-section hash and keys for a
        // non-feature category do not alias the feature channel.
        assert_eq!(
            host::host_ini_value(
                4,
                type_name_hash("Oreo.Extensions.HostLayer"),
                b"Title",
                IniValueBuffer::Sizing
            ),
            0,
            "raw-cased section name is not the feature hash"
        );
    });
}

/// Round 86 S1/S2 generic seam: the native host has no read-model field logic;
/// it validates shape/guard state and forwards the raw buffers plus the live
/// world/rules pointers to the set-once extension-layer provider.
#[test]
fn host_read_model_forwards_to_installed_provider_only_inside_world_guard() {
    let mut sim = Simulation::new();
    let rules = RuleSet::empty_for_test();
    let request = host::OreoReadModelRequest {
        subject: 0x1234_5678,
        type_name_hash: 0xABCD,
        house_id: 0,
        section_name_hash: 0,
        cell_x: 0,
        cell_y: 0,
        family: 1,
        field_id: 26,
        aux_index: 0,
        conversion: 3,
        arg_len: 0,
        flags: 0,
        arg_utf8: std::ptr::null(),
    };
    let requests = [request];
    let sentinel = || host::OreoReadModelResult {
        status: 123,
        kind: 99,
        payload: 0xDEAD,
    };
    let mut results = [sentinel()];

    // Before any provider is installed the host reports HostUnavailable and
    // does not touch a callback. Zero requests remain a valid no-op.
    assert_eq!(unsafe { host::host_read_model(&[], &mut []) }, 0);
    host::with_world_guard(&mut sim, &rules, || {
        assert_eq!(
            unsafe { host::host_read_model(&requests, &mut results) },
            2
        );
    });
    assert_eq!(results[0].status, 123);
    assert_eq!(READ_MODEL_PROVIDER_CALLS.load(Ordering::SeqCst), 0);

    // Install order is startup-before-use and set-once.
    assert!(host::install_read_model_provider(read_model_seam_provider));
    assert!(!host::install_read_model_provider(read_model_seam_provider));
    assert!(host::has_read_model_provider());

    // Outside the WorldGuard the seam returns HostUnavailable without calling
    // the provider, so no dangling world/rules pointer can ever be forwarded.
    assert_eq!(
        unsafe { host::host_read_model(&requests, &mut results) },
        2
    );
    assert_eq!(READ_MODEL_PROVIDER_CALLS.load(Ordering::SeqCst), 0);
    assert_eq!(results[0].status, 123);

    // Inside the real guard the provider receives the live world/rules pointers
    // and the exact request/result buffers.
    let expected_world = (&sim as *const Simulation).cast::<std::ffi::c_void>() as usize;
    let expected_rules = (rules as *const RuleSet).cast::<std::ffi::c_void>() as usize;
    host::with_world_guard(&mut sim, &rules, || {
        let status = unsafe { host::host_read_model(&requests, &mut results) };
        assert_eq!(status, 0);
        assert_eq!(READ_MODEL_PROVIDER_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(READ_MODEL_WORLD.load(Ordering::SeqCst), expected_world);
        assert_eq!(READ_MODEL_RULES.load(Ordering::SeqCst), expected_rules);
    });
    assert_eq!(results[0].status, 0);
    assert_eq!(results[0].kind, 2);
    assert_eq!(
        results[0].payload,
        0x1234_5678u64 ^ 26u64 ^ (1u64 << 32)
    );

    // The existing reentrancy bound refuses before any provider call.
    let mut refused = [sentinel()];
    let status = host::with_world_guard(&mut sim, &rules, || {
        host::with_world_depth_override(host::MAX_WORLD_REENTRANCY_DEPTH + 1, || unsafe {
            host::host_read_model(&requests, &mut refused)
        })
    });
    assert_eq!(status, host::HOST_WORLD_REFUSED);
    assert_eq!(READ_MODEL_PROVIDER_CALLS.load(Ordering::SeqCst), 1);
    assert_eq!(refused[0].status, 123);

    // Fixed limits and buffer shape are checked before crossing into the
    // provider: oversized batches and insufficient capacity return 1.
    let oversized = vec![request; host::READ_MODEL_MAX_REQUESTS as usize + 1];
    let mut oversized_results = vec![sentinel(); oversized.len()];
    assert_eq!(
        unsafe { host::host_read_model(&oversized, &mut oversized_results) },
        1
    );
    let mut no_capacity: [host::OreoReadModelResult; 0] = [];
    assert_eq!(
        unsafe { host::host_read_model(&requests, &mut no_capacity) },
        1
    );
    assert_eq!(READ_MODEL_PROVIDER_CALLS.load(Ordering::SeqCst), 1);

    // Keep documented limits aligned with the engine/provider contract.
    assert_eq!(host::READ_MODEL_MAX_REQUESTS, 4096);
    assert_eq!(host::READ_MODEL_MAX_CUSTOM_ARG_BYTES, 1024);
}

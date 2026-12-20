//! Round 60: pure `ext_native` Host-contract tests, extracted from the
//! monolithic `sim::ext_native::tests` module into their own Cargo integration
//! test target (Round 59 §4, first slice).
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

use vera20k_core::rules::extension_ini::type_name_hash;
use vera20k_core::rules::ruleset::RuleSet;
use vera20k_core::sim::arena_fixture::{clear_ground_ini, rival_arena};
use vera20k_core::sim::ext_native::test_support as host;
use vera20k_core::sim::ext_native::test_support::IniValueBuffer;
use vera20k_core::sim::world::Simulation;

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
/// access refused. The sizing query (null/0) never writes.
#[test]
fn host_ini_value_reads_final_merged_extension_metadata() {
    let rules = RuleSet::from_ini(&clear_ground_ini(
        "[General]\nBaseUnit=AMCV\n\
         [VehicleTypes]\n0=MTNK\n\
         [MTNK]\nOwner=Americans,Russians\nCost=700\nTechLevel=1\nStrength=300\nSight=6\n\
         AuraRange=12\nEnabled=yes\nTag=alpha\nNote=αβ\n",
    ))
    .expect("ini-value host rules");
    let mtnk = type_name_hash("MTNK");
    assert_eq!(rules.extension_ini_value(0, mtnk, "AuraRange"), Some("12"));
    assert_eq!(rules.extension_ini_value(0, mtnk, "Tag"), Some("alpha"));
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
            host::host_ini_value(4, mtnk, key, IniValueBuffer::Sizing),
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

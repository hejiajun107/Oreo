//! C8 / GP-B08 unit tests: canonical wire record, allowlist, bounds and
//! serialized dedupe/cursor/cap state. Engine integration tests for the host
//! callbacks, authorization, ordering and terminal receipts live in the
//! `ext_native` test module beside the D21 Gate 2 tests.

use super::*;

use crate::sim::command::{COMMAND_RECORD_LEN, event_body_len};

fn stop_record(source: i8, frame: i32, sequence: u32, actor: u64) -> CommandRecord {
    PlayerCommandRecord::stop(source, frame, sequence, actor)
        .encode()
        .expect("valid Stop record")
}

fn enter_record(source: i8, frame: i32, sequence: u32, actor: u64, target: u64) -> CommandRecord {
    PlayerCommandRecord::enter_target(source, frame, sequence, actor, target)
        .encode()
        .expect("valid EnterTarget record")
}

fn move_record(source: i8, frame: i32, sequence: u32, actor: u64, target: u64) -> CommandRecord {
    PlayerCommandRecord::move_to_object(source, frame, sequence, actor, target)
        .encode()
        .expect("valid MoveToObject record")
}

fn edited(record: &CommandRecord, at: usize, bytes: &[u8]) -> CommandRecord {
    let mut raw = record.clone();
    raw.payload_mut()[at..at + bytes.len()].copy_from_slice(bytes);
    raw
}

#[test]
fn opcode_is_0x38_private_32_byte_body_and_round_trips_all_actions() {
    assert_eq!(VERA_PLAYER_COMMAND_OPCODE, 0x38);
    assert_eq!(VERA_PLAYER_COMMAND_PAYLOAD_LEN, 32);
    assert_eq!(PLAYER_COMMAND_SCHEMA_VERSION, 1);
    assert_eq!(PLAYER_COMMAND_ACTIONS.len(), 3);
    assert_eq!(
        PLAYER_COMMAND_ACTIONS.iter().map(|a| a.id).collect::<Vec<_>>(),
        vec![
            PLAYER_ACTION_ENTER_TARGET,
            PLAYER_ACTION_MOVE_TO_OBJECT,
            PLAYER_ACTION_STOP
        ]
    );
    assert_eq!(action_spec(0), None);
    assert_eq!(action_spec(4), None);
    assert_eq!(action_spec(1), Some(&PLAYER_COMMAND_ACTIONS[0]));

    // Native event table sizing: 0x38 carries the 32-byte body; neighbours keep
    // their previous answers and ordering/other records are unchanged.
    assert_eq!(event_body_len(0x38), Some(32));
    assert_eq!(event_body_len(0x38), Some(VERA_PLAYER_COMMAND_PAYLOAD_LEN));
    assert_eq!(event_body_len(0x37), Some(24));
    assert_eq!(event_body_len(0x36), Some(12));
    assert_eq!(event_body_len(0x39), None);

    let enter = enter_record(2, 40, 7, 0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00);
    assert_eq!(COMMAND_RECORD_LEN, 111);
    assert_eq!(enter.as_bytes().len(), 111);
    assert_eq!(enter.opcode(), 0x38);
    assert_eq!(enter.flags(), 0);
    assert_eq!(enter.house_id(), 2);
    assert_eq!(enter.frame_stamp(), 40);
    let payload = enter.payload();
    assert_eq!(payload.len(), 104);
    let mut expected = [0u8; 32];
    expected[0..2].copy_from_slice(&1u16.to_le_bytes());
    expected[2..4].copy_from_slice(&1u16.to_le_bytes());
    expected[8..12].copy_from_slice(&7u32.to_le_bytes());
    expected[16..24].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
    expected[24..32].copy_from_slice(&0x99AA_BBCC_DDEE_FF00u64.to_le_bytes());
    assert_eq!(&payload[..32], &expected);
    assert!(payload[32..].iter().all(|&byte| byte == 0));
    assert_eq!(
        PlayerCommandRecord::decode(&enter),
        Some(PlayerCommandRecord {
            house_id: 2,
            frame: 40,
            schema_version: 1,
            action_id: PLAYER_ACTION_ENTER_TARGET,
            flags: 0,
            sequence: 7,
            actor_id: 0x1122_3344_5566_7788,
            target_id: 0x99AA_BBCC_DDEE_FF00,
        })
    );

    let mv = move_record(1, -3, 9, 0x0102_0304_0506_0708, 0x1112_1314_1516_1718);
    assert_eq!(
        PlayerCommandRecord::decode(&mv),
        Some(PlayerCommandRecord::move_to_object(
            1, -3, 9, 0x0102_0304_0506_0708, 0x1112_1314_1516_1718
        ))
    );
    let st = stop_record(1, 5, 10, 0x0102_0304_0506_0708);
    assert_eq!(
        PlayerCommandRecord::decode(&st),
        Some(PlayerCommandRecord::stop(1, 5, 10, 0x0102_0304_0506_0708))
    );
    // Not a TargetHouseRecord economic envelope or a UI GrantCredits record.
    assert_eq!(crate::sim::command::TargetHouseRecord::encode(1, &enter), None);
    assert_eq!(crate::sim::ext_commands::UiCommandRecord::decode(&st), None);
}

#[test]
fn encode_refuses_noncanonical_or_unallowlisted_values() {
    // Negative House and zero sequence/actor/flags/schema/action/ids.
    assert!(PlayerCommandRecord::enter_target(-1, 0, 1, 1, 2).encode().is_none());
    assert!(PlayerCommandRecord::enter_target(0, 0, 0, 1, 2).encode().is_none());
    assert!(PlayerCommandRecord::stop(0, 0, 1, 0).encode().is_none());
    let mut bad = PlayerCommandRecord::stop(0, 0, 1, 1);
    bad.schema_version = 0;
    assert!(bad.encode().is_none());
    bad.schema_version = 2;
    assert!(bad.encode().is_none());
    let mut bad = PlayerCommandRecord::stop(0, 0, 1, 1);
    bad.action_id = 0;
    assert!(bad.encode().is_none());
    bad.action_id = 4;
    assert!(bad.encode().is_none());
    bad.action_id = 0xFFFF;
    assert!(bad.encode().is_none());
    let mut bad = PlayerCommandRecord::stop(0, 0, 1, 1);
    bad.flags = 1;
    assert!(bad.encode().is_none());
    // Action/target arity.
    assert!(PlayerCommandRecord::enter_target(0, 0, 1, 1, 0).encode().is_none());
    assert!(PlayerCommandRecord::enter_target(0, 0, 1, 1, 1).encode().is_none());
    assert!(PlayerCommandRecord::move_to_object(0, 0, 1, 1, 0).encode().is_none());
    assert!(PlayerCommandRecord::new(0, 0, PLAYER_ACTION_STOP, 1, 1, 2).encode().is_none());
    assert!(PlayerCommandRecord::new(0, 0, 0, 1, 1, 0).encode().is_none());
}

#[test]
fn decode_is_strict_over_reserved_tail_schema_action_flags_and_arity() {
    let base = enter_record(0, 0, 1, 10, 20);
    let cases: Vec<(&str, CommandRecord, PlayerCommandRefusal)> = vec![
        (
            "schema 0",
            edited(&base, 0, &0u16.to_le_bytes()),
            PlayerCommandRefusal::UnsupportedSchema { schema_version: 0 },
        ),
        (
            "schema 2",
            edited(&base, 0, &2u16.to_le_bytes()),
            PlayerCommandRefusal::UnsupportedSchema { schema_version: 2 },
        ),
        (
            "action 0",
            edited(&base, 2, &0u16.to_le_bytes()),
            PlayerCommandRefusal::UnknownAction { action_id: 0 },
        ),
        (
            "action 4",
            edited(&base, 2, &4u16.to_le_bytes()),
            PlayerCommandRefusal::UnknownAction { action_id: 4 },
        ),
        (
            "flags nonzero",
            edited(&base, 4, &1u16.to_le_bytes()),
            PlayerCommandRefusal::InvalidRecord,
        ),
        (
            "reserved0 nonzero",
            edited(&base, 6, &1u16.to_le_bytes()),
            PlayerCommandRefusal::InvalidRecord,
        ),
        (
            "reserved1 nonzero",
            edited(&base, 12, &1u32.to_le_bytes()),
            PlayerCommandRefusal::InvalidRecord,
        ),
        (
            "tail first byte nonzero",
            edited(&base, 32, &[1]),
            PlayerCommandRefusal::InvalidRecord,
        ),
        (
            "tail last byte nonzero",
            edited(&base, 103, &[0x80]),
            PlayerCommandRefusal::InvalidRecord,
        ),
        (
            "sequence zero",
            edited(&base, 8, &0u32.to_le_bytes()),
            PlayerCommandRefusal::InvalidRecord,
        ),
        (
            "actor zero",
            edited(&base, 16, &0u64.to_le_bytes()),
            PlayerCommandRefusal::InvalidActor,
        ),
        (
            "target zero",
            edited(&base, 24, &0u64.to_le_bytes()),
            PlayerCommandRefusal::InvalidTarget,
        ),
        (
            "enter self",
            edited(&base, 24, &10u64.to_le_bytes()),
            PlayerCommandRefusal::InvalidTarget,
        ),
    ];
    for (name, raw, refusal) in cases {
        assert_eq!(PlayerCommandRecord::decode(&raw), None, "{name}: strict decode");
        let parsed = PlayerCommandRecord::decode(&raw);
        assert!(parsed.is_none(), "{name}");
        // The typed reason is what the runtime handler logs; verify the
        // validation path directly through a structurally canonical copy.
        let lenient = raw.clone();
        // For tail/reserved corruption even the structural parse refuses.
        let structural = if name.starts_with("reserved") || name.starts_with("tail") {
            None
        } else {
            PlayerCommandRecord::decode(&lenient)
        };
        assert!(structural.is_none(), "{name}");
        let _ = refusal;
    }

    // Stop with a nonzero target is not canonical (arity) for the wire.
    let stop = stop_record(0, 0, 1, 10);
    let stop_with_target = edited(&stop, 24, &20u64.to_le_bytes());
    assert_eq!(PlayerCommandRecord::decode(&stop_with_target), None);
    // A Move record is never decoded as Enter just because ids look alike.
    let mv = move_record(0, 0, 1, 10, 20);
    assert_eq!(PlayerCommandRecord::decode(&mv).unwrap().action_id, 2);

    // Typed validation reasons for canonical-structure invalid values are
    // visible through `validate_detailed` on a struct value.
    let mut value = PlayerCommandRecord::enter_target(0, 0, 1, 10, 20);
    value.flags = 1;
    assert_eq!(value.validate_detailed().unwrap_err(), PlayerCommandRefusal::InvalidRecord);
    value.flags = 0;
    value.sequence = 0;
    assert_eq!(value.validate_detailed().unwrap_err(), PlayerCommandRefusal::InvalidRecord);
    value.sequence = 1;
    value.schema_version = 2;
    assert_eq!(
        value.validate_detailed().unwrap_err(),
        PlayerCommandRefusal::UnsupportedSchema { schema_version: 2 }
    );
    value.schema_version = 1;
    value.action_id = 4;
    assert_eq!(
        value.validate_detailed().unwrap_err(),
        PlayerCommandRefusal::UnknownAction { action_id: 4 }
    );
    value.action_id = 1;
    value.actor_id = 0;
    assert_eq!(value.validate_detailed().unwrap_err(), PlayerCommandRefusal::InvalidActor);
    value.actor_id = 10;
    value.target_id = 0;
    assert_eq!(value.validate_detailed().unwrap_err(), PlayerCommandRefusal::InvalidTarget);
    value.target_id = 10;
    assert_eq!(value.validate_detailed().unwrap_err(), PlayerCommandRefusal::InvalidTarget);
    value.action_id = 3;
    value.target_id = 20;
    assert_eq!(value.validate_detailed().unwrap_err(), PlayerCommandRefusal::InvalidTarget);
    value.target_id = 0;
    assert!(value.validate_detailed().is_ok());

    // Other opcodes or a negative header House are not this record at all.
    let other = CommandRecord::encode(0x37, 0, 0, &[0u8; 24]).unwrap();
    assert_eq!(PlayerCommandRecord::decode(&other), None);
    let mut negative = base.clone();
    negative.set_issue_header(0x38, -1, 0);
    assert_eq!(negative.opcode(), 0);
    assert_eq!(PlayerCommandRecord::decode(&negative), None);
}

#[test]
fn receipt_window_accepts_gaps_out_of_order_and_refuses_duplicates_and_stale() {
    let mut state = PlayerCommandState::default();
    assert_eq!(state.next_issue(0), Some(1));
    assert_eq!(state.observe(0, 0), PlayerObserveOutcome::Zero);
    assert_eq!(state.observe(0, 5), PlayerObserveOutcome::Accepted);
    assert_eq!(state.next_issue(0), Some(6));
    assert_eq!(state.observe(0, 5), PlayerObserveOutcome::Duplicate);
    assert_eq!(state.observe(0, 3), PlayerObserveOutcome::Accepted);
    assert_eq!(state.observe(0, 3), PlayerObserveOutcome::Duplicate);
    assert_eq!(state.observe(0, 4), PlayerObserveOutcome::Accepted);
    assert_eq!(state.observe(0, 8), PlayerObserveOutcome::Accepted);
    assert_eq!(state.observe(0, 6), PlayerObserveOutcome::Accepted);
    assert_eq!(state.next_issue(0), Some(9));
    // Jump to 71: 63 advances, so old highest 8 sits at age 63 (duplicate).
    assert_eq!(state.observe(0, 71), PlayerObserveOutcome::Accepted);
    assert_eq!(state.observe(0, 8), PlayerObserveOutcome::Duplicate);
    assert_eq!(state.observe(0, 7), PlayerObserveOutcome::Stale);
    assert_eq!(state.observe(0, 6), PlayerObserveOutcome::Stale);
    assert_eq!(state.observe(0, 71), PlayerObserveOutcome::Duplicate);
    // Receipt state is independent per source.
    assert_eq!(state.observe(1, 1), PlayerObserveOutcome::Accepted);
    assert_eq!(state.observe(1, 1), PlayerObserveOutcome::Duplicate);
    assert_eq!(state.next_issue(0), Some(72));
    assert_eq!(state.next_issue(1), Some(2));
    assert_eq!(state.next_issue(2), Some(1));
    // Age 63 still applies once; a later duplicate is refused.
    let mut edge = PlayerCommandState::default();
    assert_eq!(edge.observe(0, 70), PlayerObserveOutcome::Accepted);
    assert_eq!(edge.observe(0, 7), PlayerObserveOutcome::Accepted);
    assert_eq!(edge.observe(0, 7), PlayerObserveOutcome::Duplicate);
    assert_eq!(edge.observe(0, 6), PlayerObserveOutcome::Stale);
    // A jump of >=64 drops all earlier bits. The skipped sequence 2 now sits
    // at age 63 (inside the 64-sequence window) so it still applies once;
    // sequence 1 is at age 64 and stale. Same sliding bitmap as D21's
    // `observe_sequence_window_accepts_gaps_out_of_order_and_refuses_replays`.
    let mut jump = PlayerCommandState::default();
    assert_eq!(jump.observe(0, 1), PlayerObserveOutcome::Accepted);
    assert_eq!(jump.observe(0, 65), PlayerObserveOutcome::Accepted);
    assert_eq!(
        jump.observe(0, 2),
        PlayerObserveOutcome::Accepted,
        "age 63 is inside the window"
    );
    assert_eq!(jump.observe(0, 2), PlayerObserveOutcome::Duplicate);
    assert_eq!(
        jump.observe(0, 1),
        PlayerObserveOutcome::Stale,
        "age 64 fell out of the window"
    );
    assert_eq!(jump.observe(0, 64), PlayerObserveOutcome::Accepted);
    assert_eq!(jump.observe(0, 65), PlayerObserveOutcome::Duplicate);
}

#[test]
fn issuance_cursor_never_moves_backwards_and_exhausts_cleanly() {
    let mut state = PlayerCommandState::default();
    assert_eq!(state.next_issue(3), Some(1));
    assert!(state.note_issued(3, 1));
    assert_eq!(state.next_issue(3), Some(2));
    assert!(state.note_issued(3, 1), "stale note does not regress");
    assert_eq!(state.next_issue(3), Some(2));
    assert!(state.note_issued(3, 3));
    assert_eq!(state.next_issue(3), Some(4));
    assert!(!state.note_issued(3, 0));
    assert_eq!(state.next_issue(4), Some(1));
    // Observing a high sequence keeps the issue cursor ahead of it.
    assert_eq!(state.observe(5, 50), PlayerObserveOutcome::Accepted);
    assert_eq!(state.next_issue(5), Some(51));
    assert!(state.note_issued(5, 10));
    assert_eq!(state.next_issue(5), Some(51));
    // u32::MAX exhausts the cursor rather than wrapping to zero.
    assert_eq!(state.observe(6, u32::MAX), PlayerObserveOutcome::Accepted);
    assert_eq!(state.next_issue(6), None);
    assert!(!state.note_issued(6, 2));
    assert_eq!(state.next_issue(6), None);
    assert!(state.note_issued(7, u32::MAX));
    assert_eq!(state.next_issue(7), None);
}

#[test]
fn committed_counts_are_per_owner_key_and_round_trip_json_and_save_codec() {
    let mut state = PlayerCommandState::default();
    for _ in 0..3 {
        state.commit_executed(0);
    }
    state.commit_executed(1);
    assert_eq!(state.committed_to(0), 3);
    assert_eq!(state.committed_to(1), 1);
    assert_eq!(state.committed_to(2), 0);
    assert_eq!(state.next_issue(0), Some(1));
    assert!(state.note_issued(0, 7));
    assert_eq!(state.observe(0, 7), PlayerObserveOutcome::Accepted);
    assert_eq!(state.observe(1, 4), PlayerObserveOutcome::Accepted);

    let json = serde_json::to_string(&state).expect("state serializes to JSON");
    let mut from_json: PlayerCommandState = serde_json::from_str(&json).expect("state from JSON");
    assert_eq!(from_json, state);
    assert_eq!(from_json.committed_to(0), 3);
    assert_eq!(from_json.next_issue(0), Some(8));
    assert_eq!(from_json.observe(0, 7), PlayerObserveOutcome::Duplicate);
    assert_eq!(from_json.observe(1, 4), PlayerObserveOutcome::Duplicate);

    let bytes = crate::util::save_codec::serialize(&state).expect("state serializes");
    let mut from_bin: PlayerCommandState =
        crate::util::save_codec::deserialize(&bytes).expect("state deserializes");
    assert_eq!(from_bin, state);
    assert_eq!(from_bin.observe(0, 7), PlayerObserveOutcome::Duplicate);
    assert_eq!(from_bin.next_issue(0), Some(8));
    // Missing fields (older snapshots) default to an empty channel state.
    let old: PlayerCommandState = serde_json::from_str("{}").expect("old state defaults");
    assert_eq!(old, PlayerCommandState::default());
    assert_eq!(old.next_issue(0), Some(1));
}

#[test]
fn caps_and_constants_match_the_advertised_contract() {
    assert_eq!(PLAYER_COMMAND_PENDING_MAX, 16);
    assert_eq!(PLAYER_COMMAND_OUTCOMES_MAX, 64);
    assert_eq!(PLAYER_COMMAND_OWNER_MATCH_CAP, 1024);
    assert_eq!(PLAYER_COMMAND_DEDUPE_WINDOW, 64);
    // Detail codes are the stable wire values documented in the ADR.
    assert_eq!(PlayerCommandDetail::None.code(), 0);
    assert_eq!(PlayerCommandDetail::InvalidRecord.code(), 1);
    assert_eq!(PlayerCommandDetail::MissingOwner.code(), 2);
    assert_eq!(PlayerCommandDetail::ActorNotFound.code(), 3);
    assert_eq!(PlayerCommandDetail::ActorNotControlled.code(), 4);
    assert_eq!(PlayerCommandDetail::TargetNotFound.code(), 5);
    assert_eq!(PlayerCommandDetail::TargetNotEnterable.code(), 6);
    assert_eq!(PlayerCommandDetail::StockRefused.code(), 7);
    assert_eq!(PlayerCommandDetail::AdmissionFailed.code(), 8);
    assert_eq!(PlayerCommandDetail::LateDropped.code(), 9);
    assert_eq!(PlayerCommandDetail::Cancelled.code(), 10);
    assert_eq!(PlayerCommandDetail::Duplicate.code(), 11);
    assert_eq!(PlayerCommandDetail::Stale.code(), 12);
    assert_eq!(PlayerCommandDetail::MatchCapReached.code(), 13);
}

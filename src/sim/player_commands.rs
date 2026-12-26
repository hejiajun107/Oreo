//! C8 / GP-B08: generic authoritative replicated player-command channel.
//!
//! This is the generic successor shape to D21's single-action `GrantCredits`
//! command (`sim::ext_commands`). It defines one VERA-private synchronized
//! record opcode (`0x38`) with a fixed canonical 32-byte body carried by the
//! existing [`Command::SynchronizedRecord`](crate::sim::command::Command)
//! OutList -> DoList, LAN, relay, replay and save path.
//!
//! The table below is compiled into the engine. A pack selects an action id
//! and two stable object ids; it cannot register an action, supply record
//! bytes, choose a House/source, or reach a raw command writer. The handler in
//! `sim::world::world_commands` re-dispatches the mapped stock command through
//! the ordinary receiver so stock admission and gameplay remain the only
//! authority.
//!
//! Serialized state lives in `ExtensionCommandState::player` (trailing field
//! of `Simulation`, serde-default for older saves), like D21's state. Pending
//! intents, in-flight ledgers and terminal receipts are process-local and are
//! never serialized, hashed or put on the wire.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::sim::command::CommandRecord;

/// VERA-private `EventClass` opcode carrying one generic player command.
pub(crate) const VERA_PLAYER_COMMAND_OPCODE: u8 = 0x38;
/// Wire body size of [`PlayerCommandRecord`]; the rest of the 104-byte payload
/// is canonical zero tail.
pub(crate) const VERA_PLAYER_COMMAND_PAYLOAD_LEN: u8 = 32;
/// The only record schema understood by this build.
pub(crate) const PLAYER_COMMAND_SCHEMA_VERSION: u16 = 1;

/// Action 1: order `actor` to enter `target` using the stock Enter mission.
pub(crate) const PLAYER_ACTION_ENTER_TARGET: u16 = 1;
/// Action 2: order `actor` to move onto `target` using stock MoveToObject.
pub(crate) const PLAYER_ACTION_MOVE_TO_OBJECT: u16 = 2;
/// Action 3: stop `actor` using the stock Stop order.
pub(crate) const PLAYER_ACTION_STOP: u16 = 3;

/// Most tentatively accepted player-command intents per FrameEnd across all
/// runtimes. Enforced by the host submit callback against its thread-local
/// bounded FIFO; further calls return `OreoStatus.Limit`.
pub(crate) const PLAYER_COMMAND_PENDING_MAX: usize = 16;
/// Most outstanding (queued + pending) terminal outcomes one runtime may hold.
/// A submit beyond this returns `Limit` rather than allowing outcome loss.
pub(crate) const PLAYER_COMMAND_OUTCOMES_MAX: usize = 64;
/// Executed player commands one owning House may commit in one match.
pub(crate) const PLAYER_COMMAND_OWNER_MATCH_CAP: u32 = 1024;
/// Dedupe window width in sequences (same sliding bitmap shape as D21).
pub(crate) const PLAYER_COMMAND_DEDUPE_WINDOW: u32 = 64;

/// One compiled-in generic player action and whether it targets an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlayerCommandActionSpec {
    pub(crate) id: u16,
    pub(crate) schema: u16,
    /// `EnterTarget`/`MoveToObject` need a nonzero target and actor != target;
    /// `Stop` requires target == 0.
    pub(crate) requires_target: bool,
}

/// The whole compiled allowlist. Adding an action is an ADR/code change, never
/// a record- or pack-supplied callback.
pub(crate) const PLAYER_COMMAND_ACTIONS: &[PlayerCommandActionSpec] = &[
    PlayerCommandActionSpec {
        id: PLAYER_ACTION_ENTER_TARGET,
        schema: PLAYER_COMMAND_SCHEMA_VERSION,
        requires_target: true,
    },
    PlayerCommandActionSpec {
        id: PLAYER_ACTION_MOVE_TO_OBJECT,
        schema: PLAYER_COMMAND_SCHEMA_VERSION,
        requires_target: true,
    },
    PlayerCommandActionSpec {
        id: PLAYER_ACTION_STOP,
        schema: PLAYER_COMMAND_SCHEMA_VERSION,
        requires_target: false,
    },
];

/// Look up one allowlisted action by its wire id.
pub(crate) fn action_spec(action_id: u16) -> Option<&'static PlayerCommandActionSpec> {
    PLAYER_COMMAND_ACTIONS.iter().find(|spec| spec.id == action_id)
}

/// Why one record failed structural/allowlist validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayerCommandRefusal {
    /// Non-canonical bytes/tail/reserved, zero sequence, nonzero flags,
    /// negative House or a record that is not a player command at all.
    InvalidRecord,
    UnsupportedSchema { schema_version: u16 },
    UnknownAction { action_id: u16 },
    /// Actor id zero, or Stop with a nonzero target, or Enter with actor == target.
    InvalidActor,
    /// Enter/MoveToObject with a zero target, or Stop with a nonzero target.
    InvalidTarget,
}

impl PlayerCommandRefusal {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::InvalidRecord => "invalid_record",
            Self::UnsupportedSchema { .. } => "unsupported_schema",
            Self::UnknownAction { .. } => "unknown_action",
            Self::InvalidActor => "invalid_actor",
            Self::InvalidTarget => "invalid_target",
        }
    }
}

/// Terminal refusal detail carried in `OreoPlayerCommandOutcome.detail`.
/// Zero means "none"; an `Executed` outcome always carries zero.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayerCommandDetail {
    None = 0,
    /// Record failed canonical/allowlist validation (never expected for a
    /// record the local engine itself encoded).
    InvalidRecord = 1,
    /// The authenticated source no longer maps to a registered House.
    MissingOwner = 2,
    /// Actor object id is not present in the world.
    ActorNotFound = 3,
    /// Actor exists but its House may not be ordered by this issuer (foreign,
    /// enemy, observer, ungranted shared-control seat).
    ActorNotControlled = 4,
    /// Enter/MoveToObject target id is not present in the world.
    TargetNotFound = 5,
    /// Enter target is not a valid entry receiver for this actor
    /// (`Simulation::can_enter_transport` refused it).
    TargetNotEnterable = 6,
    /// A stock receiver/admission gate refused the mapped order (dead/limbo
    /// actor, enslaved actor, tether, token gate, Wasm veto, ...).
    StockRefused = 7,
    /// Tentatively accepted, but post-FrameEnd OutList admission failed
    /// (issuer changed, queue full, encode/stamp failure). Sequence is spent.
    AdmissionFailed = 8,
    /// The local record was skipped as network-late before reaching the handler.
    LateDropped = 9,
    /// Reserved for explicit cancellation; pending intents are cleared without
    /// an outcome on scenario epoch/unload in this slice.
    Cancelled = 10,
    /// The receipt window already contained this `(source, sequence)`.
    Duplicate = 11,
    /// The receipt window had moved past this `(source, sequence)`.
    Stale = 12,
    /// The owning House already committed the per-match command cap.
    MatchCapReached = 13,
}

impl PlayerCommandDetail {
    pub(crate) fn code(self) -> i32 {
        self as i32
    }
}

/// One canonical decoded 32-byte generic player-command record plus the native
/// header fields it owns.
///
/// `house_id` and `frame` come from the 7-byte native header; the body carries
/// only schema/action/flags/sequence and the two stable object ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlayerCommandRecord {
    pub(crate) house_id: i8,
    pub(crate) frame: i32,
    pub(crate) schema_version: u16,
    pub(crate) action_id: u16,
    pub(crate) flags: u16,
    pub(crate) sequence: u32,
    pub(crate) actor_id: u64,
    pub(crate) target_id: u64,
}

const BODY_LEN: usize = VERA_PLAYER_COMMAND_PAYLOAD_LEN as usize;
const _: () = assert!(BODY_LEN == 32);
const _: () = assert!(BODY_LEN <= crate::sim::command::COMMAND_RECORD_PAYLOAD_LEN);

impl PlayerCommandRecord {
    /// Build an unvalidated record value; use [`Self::encode`] to validate.
    pub(crate) fn new(
        house_id: i8,
        frame: i32,
        action_id: u16,
        sequence: u32,
        actor_id: u64,
        target_id: u64,
    ) -> Self {
        Self {
            house_id,
            frame,
            schema_version: PLAYER_COMMAND_SCHEMA_VERSION,
            action_id,
            flags: 0,
            sequence,
            actor_id,
            target_id,
        }
    }

    /// A `Stop` record for `source`/`actor` (target must be zero).
    pub(crate) fn stop(house_id: i8, frame: i32, sequence: u32, actor_id: u64) -> Self {
        Self::new(house_id, frame, PLAYER_ACTION_STOP, sequence, actor_id, 0)
    }

    /// A `MoveToObject` record.
    pub(crate) fn move_to_object(
        house_id: i8,
        frame: i32,
        sequence: u32,
        actor_id: u64,
        target_id: u64,
    ) -> Self {
        Self::new(
            house_id,
            frame,
            PLAYER_ACTION_MOVE_TO_OBJECT,
            sequence,
            actor_id,
            target_id,
        )
    }

    /// An `EnterTarget` record.
    pub(crate) fn enter_target(
        house_id: i8,
        frame: i32,
        sequence: u32,
        actor_id: u64,
        target_id: u64,
    ) -> Self {
        Self::new(
            house_id,
            frame,
            PLAYER_ACTION_ENTER_TARGET,
            sequence,
            actor_id,
            target_id,
        )
    }

    /// Validate this value against the compiled allowlist and canonical rules.
    pub(crate) fn validate_detailed(&self) -> Result<&'static PlayerCommandActionSpec, PlayerCommandRefusal> {
        if self.house_id < 0 || self.flags != 0 || self.sequence == 0 {
            return Err(PlayerCommandRefusal::InvalidRecord);
        }
        if self.schema_version != PLAYER_COMMAND_SCHEMA_VERSION {
            return Err(PlayerCommandRefusal::UnsupportedSchema {
                schema_version: self.schema_version,
            });
        }
        let Some(spec) = action_spec(self.action_id) else {
            return Err(PlayerCommandRefusal::UnknownAction {
                action_id: self.action_id,
            });
        };
        if spec.schema != self.schema_version {
            return Err(PlayerCommandRefusal::UnsupportedSchema {
                schema_version: self.schema_version,
            });
        }
        if self.actor_id == 0 {
            return Err(PlayerCommandRefusal::InvalidActor);
        }
        if spec.requires_target {
            if self.target_id == 0 {
                return Err(PlayerCommandRefusal::InvalidTarget);
            }
            if self.action_id == PLAYER_ACTION_ENTER_TARGET && self.target_id == self.actor_id {
                return Err(PlayerCommandRefusal::InvalidTarget);
            }
        } else if self.target_id != 0 {
            return Err(PlayerCommandRefusal::InvalidTarget);
        }
        Ok(spec)
    }

    /// Build one native record, or `None` when this value is not a legal
    /// allowlisted command. Reserved words and the payload tail are zero.
    pub(crate) fn encode(self) -> Option<CommandRecord> {
        self.validate_detailed().ok()?;
        let mut payload = [0u8; BODY_LEN];
        payload[0..2].copy_from_slice(&self.schema_version.to_le_bytes());
        payload[2..4].copy_from_slice(&self.action_id.to_le_bytes());
        payload[4..6].copy_from_slice(&self.flags.to_le_bytes());
        // payload[6..8] reserved0 = 0
        payload[8..12].copy_from_slice(&self.sequence.to_le_bytes());
        // payload[12..16] reserved1 = 0
        payload[16..24].copy_from_slice(&self.actor_id.to_le_bytes());
        payload[24..32].copy_from_slice(&self.target_id.to_le_bytes());
        CommandRecord::encode(
            VERA_PLAYER_COMMAND_OPCODE,
            i32::from(self.house_id),
            self.frame,
            &payload,
        )
        .ok()
    }

    /// Strict canonical decode: opcode `0x38`, non-negative header House, zero
    /// reserved words and payload tail, and a valid allowlisted action.
    pub(crate) fn decode(record: &CommandRecord) -> Option<Self> {
        let decoded = Self::parse(record)?;
        decoded.validate_detailed().ok()?;
        Some(decoded)
    }

    /// Canonical structural parse only; policy is checked separately.
    fn parse(record: &CommandRecord) -> Option<Self> {
        if record.opcode() != VERA_PLAYER_COMMAND_OPCODE || record.house_id() < 0 {
            return None;
        }
        if record.payload_field::<6, 2>() != [0u8; 2] || record.payload_field::<12, 4>() != [0u8; 4] {
            return None;
        }
        if record.payload()[BODY_LEN..].iter().any(|&byte| byte != 0) {
            return None;
        }
        Some(Self {
            house_id: record.house_id(),
            frame: record.frame_stamp(),
            schema_version: u16::from_le_bytes(record.payload_field::<0, 2>()),
            action_id: u16::from_le_bytes(record.payload_field::<2, 2>()),
            flags: u16::from_le_bytes(record.payload_field::<4, 2>()),
            sequence: u32::from_le_bytes(record.payload_field::<8, 4>()),
            actor_id: u64::from_le_bytes(record.payload_field::<16, 8>()),
            target_id: u64::from_le_bytes(record.payload_field::<24, 8>()),
        })
    }
}

/// Result of checking one `(source, sequence)` against the player-command
/// receipt window. Mirrors D21's `ObserveOutcome` shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayerObserveOutcome {
    /// Sequence zero: never a valid receipt; no state changes.
    Zero,
    /// First time this source's window sees the sequence; may apply once.
    Accepted,
    /// Already seen within the window; no state changes.
    Duplicate,
    /// Older than the 64-sequence window; no state changes.
    Stale,
}

/// One source's receipt window: `window` bit `i` says sequence `highest - i`
/// was already accepted. A zero `highest` means nothing seen. Same layout as
/// D21's private `SeenSequences`, kept separate so each channel's sequence
/// space and window are independent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SeenSequences {
    highest: u32,
    window: u64,
}

/// Serialized generic player-command state, held in
/// `ExtensionCommandState::player` so it rides the existing trailing
/// simulation field. Fresh matches start empty; saves round-trip issuance
/// cursors, receipt windows and per-owner committed counts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlayerCommandState {
    /// `source -> next sequence to assign`; absent or 1 means the first one.
    /// Zero is the exhausted sentinel after `u32::MAX` was issued/observed.
    #[serde(default)]
    next_issue: BTreeMap<i8, u32>,
    /// `source -> sliding receipt window` for at-most-once execution.
    #[serde(default)]
    seen: BTreeMap<i8, SeenSequences>,
    /// `resolved owner House index (as i8) -> executed commands committed this
    /// match`. Keyed by the owning House's stable registration index, not the
    /// wire source byte, so shared-control sources share one cap.
    #[serde(default)]
    committed: BTreeMap<i8, u32>,
}

impl PlayerCommandState {
    /// Next sequence the engine should reserve for `source`, or `None` when
    /// the source has exhausted the `u32` sequence space.
    pub(crate) fn next_issue(&self, source: i8) -> Option<u32> {
        match self.next_issue.get(&source) {
            None => Some(1),
            Some(&0) => None,
            Some(&next) => Some(next),
        }
    }

    /// Record that `sequence` was issued to the local OutList for `source`,
    /// advancing the next-issue cursor to at least `sequence + 1`. A zero
    /// sequence or an already exhausted cursor is refused. Lower/retransmitted
    /// sequences never move the cursor backwards.
    pub(crate) fn note_issued(&mut self, source: i8, sequence: u32) -> bool {
        if sequence == 0 {
            return false;
        }
        let slot = self.next_issue.entry(source).or_insert(1);
        if *slot == 0 {
            return false;
        }
        let next = sequence.checked_add(1).unwrap_or(0);
        if next == 0 {
            *slot = 0;
        } else if next > *slot {
            *slot = next;
        }
        true
    }

    /// Executed commands committed to the owning House at `owner_key`.
    pub(crate) fn committed_to(&self, owner_key: i8) -> u32 {
        self.committed.get(&owner_key).copied().unwrap_or(0)
    }

    /// Sliding-window receipt check. `Accepted` means this delivery is the
    /// first observation of `(source, sequence)` inside the window.
    pub(crate) fn observe(&mut self, source: i8, sequence: u32) -> PlayerObserveOutcome {
        if sequence == 0 {
            return PlayerObserveOutcome::Zero;
        }
        let entry = self.seen.entry(source).or_default();
        let outcome = if entry.highest == 0 {
            entry.highest = sequence;
            entry.window = 1;
            PlayerObserveOutcome::Accepted
        } else if sequence > entry.highest {
            // Gaps are allowed; older bits fall out beyond 63.
            let advance = sequence - entry.highest;
            entry.highest = sequence;
            entry.window = if advance >= 64 {
                1
            } else {
                (entry.window << advance) | 1
            };
            PlayerObserveOutcome::Accepted
        } else {
            let age = entry.highest - sequence;
            if age >= 64 {
                PlayerObserveOutcome::Stale
            } else {
                let bit = 1u64 << age;
                if entry.window & bit != 0 {
                    PlayerObserveOutcome::Duplicate
                } else {
                    entry.window |= bit;
                    PlayerObserveOutcome::Accepted
                }
            }
        };
        if outcome == PlayerObserveOutcome::Accepted {
            self.note_observed(source, sequence);
        }
        outcome
    }

    /// Keep the issuance cursor ahead of anything already seen for this
    /// source; an exhausted cursor stays exhausted.
    fn note_observed(&mut self, source: i8, sequence: u32) {
        let next = sequence.checked_add(1).unwrap_or(0);
        match self.next_issue.get_mut(&source) {
            None => {
                self.next_issue.insert(source, next);
            }
            Some(slot) => {
                if *slot == 0 {
                    return;
                }
                if next == 0 {
                    *slot = 0;
                } else if next > *slot {
                    *slot = next;
                }
            }
        }
    }

    /// Commit one executed command against `owner_key`'s match cap. The caller
    /// checked `committed_to(owner_key) < PLAYER_COMMAND_OWNER_MATCH_CAP`.
    pub(crate) fn commit_executed(&mut self, owner_key: i8) {
        let slot = self.committed.entry(owner_key).or_insert(0);
        *slot = slot.saturating_add(1);
    }
}

// C8 tests belong to the sim-p-s group (tools/group_tests.py); the earlier
// tests_sim_c_g tag left them out of a focused sim-p-s build.
#[cfg(all(test, tests_sim_p_s))]
#[path = "player_commands_tests.rs"]
mod tests;

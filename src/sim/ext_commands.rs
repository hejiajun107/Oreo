//! VERA-private UI gameplay commands (ADR-001, D21 Gate 1).
//!
//! One fixed 24-byte body rides inside the native 111-byte [`CommandRecord`]
//! under the VERA-private opcode `0x37`. The record is decoded as the existing
//! raw `Command::SynchronizedRecord` carrier: no new `Command` variant is
//! needed, and the generic native OutList -> DoList, LAN, relay and replay
//! paths carry it unchanged.
//!
//! The first and only whitelisted action is the engine-owned `GrantCredits`
//! for the `OreoPack.UiGrantDemo` test namespace: amount `1..=500`, cumulative
//! per owning House at most `1000` credits per match, checked `i32` addition
//! and at-most-once delivery through a per-source sliding sequence window.
//! Sequence uniqueness/dedupe is keyed by wire `source` (shared control lets
//! several sources issue the same sequence number), while the cumulative cap
//! is keyed by the resolved owner House index: two sources controlling one
//! House share that House's single cap.
//! The issuer is the record header's authenticated source, resolved to its
//! owning House by `command_sender_owner`; the body names no target House.
//! Arbitrary pack-registered handlers and the optional ABI belong to Gate 2.
//!
//! Dedupe/cap state is serialized with the simulation so a restored save keeps
//! both the credit totals and the receipt window. Credits themselves are
//! already covered by the multiplayer checksum, the state hash and R67's
//! extension-state fold; no additional hash fold is added for this state.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::sim::command::CommandRecord;
use crate::sim::houses::Houses;
use crate::sim::intern::InternedId;

/// VERA-private `EventClass` opcode carrying one UI gameplay command body.
pub(crate) const VERA_UI_COMMAND_OPCODE: u8 = 0x37;
/// Wire body size of [`UiCommandRecord`]; the rest of the 104-byte payload is
/// canonical zero tail.
pub(crate) const VERA_UI_COMMAND_PAYLOAD_LEN: u8 = 24;
/// The only record schema understood by this build.
pub(crate) const UI_COMMAND_SCHEMA_VERSION: u16 = 1;
/// `GrantCredits`: credit the issuing House by `amount`.
pub(crate) const UI_ACTION_GRANT_CREDITS: u16 = 1;
/// Smallest legal `GrantCredits` amount.
pub(crate) const GRANT_CREDITS_MIN_AMOUNT: u16 = 1;
/// Largest single `GrantCredits` amount.
pub(crate) const GRANT_CREDITS_MAX_AMOUNT: u16 = 500;
/// Cumulative `GrantCredits` total one owning House may receive in one match.
/// Enforced across every source that controls that House.
pub(crate) const GRANT_CREDITS_PER_SOURCE_MATCH_CAP: u32 = 1_000;

/// The generator's runtime id for the test-only pack: `oreo-pack:<AssemblyName>`
/// where the assembly is `OreoPack.UiGrantDemo`.
#[allow(dead_code, reason = "documented allowlist identity read by tests and Gate 2 bind")]
pub(crate) const UI_GRANT_DEMO_RUNTIME_ID: &str = "oreo-pack:OreoPack.UiGrantDemo";
/// 64-bit FNV-1a of [`UI_GRANT_DEMO_RUNTIME_ID`], as fixed by ADR-001 §7.
/// This is the only namespace allowlisted for `GrantCredits`.
pub(crate) const UI_GRANT_DEMO_NAMESPACE_ID: u64 = 0xAAA5_ED42_820C_CAC9;

const BODY_LEN: usize = VERA_UI_COMMAND_PAYLOAD_LEN as usize;
const _: () = assert!(BODY_LEN == 24);
const _: () = assert!(BODY_LEN <= crate::sim::command::COMMAND_RECORD_PAYLOAD_LEN);

/// One compiled-in gameplay action and its admission policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GameplayActionSpec {
    pub(crate) id: u16,
    pub(crate) schema: u16,
    pub(crate) min_amount: u32,
    pub(crate) max_amount: u32,
    /// Match-wide cumulative cap, keyed by resolved owner House index.
    pub(crate) per_source_cap: u32,
    pub(crate) allowed_namespaces: &'static [u64],
}

/// The whole compiled whitelist. Adding an action is an ADR/code change, never
/// a record- or pack-supplied callback.
pub(crate) const GAMEPLAY_ACTIONS: &[GameplayActionSpec] = &[GameplayActionSpec {
    id: UI_ACTION_GRANT_CREDITS,
    schema: UI_COMMAND_SCHEMA_VERSION,
    min_amount: GRANT_CREDITS_MIN_AMOUNT as u32,
    max_amount: GRANT_CREDITS_MAX_AMOUNT as u32,
    per_source_cap: GRANT_CREDITS_PER_SOURCE_MATCH_CAP,
    allowed_namespaces: &[UI_GRANT_DEMO_NAMESPACE_ID],
}];

/// Look up one whitelisted action by its wire id.
pub(crate) fn action_spec(action_id: u16) -> Option<&'static GameplayActionSpec> {
    GAMEPLAY_ACTIONS.iter().find(|spec| spec.id == action_id)
}

/// The decoded 24-byte UI command body plus the header fields it owns.
///
/// `house_id` and `frame` are copied from the native 7-byte header; the body
/// carries no House or frame of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UiCommandRecord {
    pub(crate) house_id: i8,
    pub(crate) frame: i32,
    pub(crate) schema_version: u16,
    pub(crate) action_id: u16,
    pub(crate) amount: u16,
    pub(crate) flags: u16,
    pub(crate) sequence: u32,
    pub(crate) namespace_id: u64,
}

impl UiCommandRecord {
    /// A `GrantCredits` record for the demo namespace, before validation.
    #[allow(dead_code, reason = "Gate 2 submission and Gate 1 tests build records here")]
    pub(crate) fn grant_credits(house_id: i8, frame: i32, sequence: u32, amount: u16) -> Self {
        Self {
            house_id,
            frame,
            schema_version: UI_COMMAND_SCHEMA_VERSION,
            action_id: UI_ACTION_GRANT_CREDITS,
            amount,
            flags: 0,
            sequence,
            namespace_id: UI_GRANT_DEMO_NAMESPACE_ID,
        }
    }

    /// Build one native record, or `None` when this value is not a legal
    /// whitelisted command. Emitted padding and reserved words are always zero.
    #[allow(dead_code, reason = "Gate 2 submission and Gate 1 tests encode records here")]
    pub(crate) fn encode(self) -> Option<CommandRecord> {
        self.validate_detailed().ok()?;
        let mut payload = [0u8; BODY_LEN];
        payload[0..2].copy_from_slice(&self.schema_version.to_le_bytes());
        payload[2..4].copy_from_slice(&self.action_id.to_le_bytes());
        payload[4..6].copy_from_slice(&self.amount.to_le_bytes());
        payload[6..8].copy_from_slice(&self.flags.to_le_bytes());
        payload[8..12].copy_from_slice(&self.sequence.to_le_bytes());
        // payload[12..16] is reserved0 = 0.
        payload[16..24].copy_from_slice(&self.namespace_id.to_le_bytes());
        // payload[24..104] is the canonical zero tail.
        CommandRecord::encode(
            VERA_UI_COMMAND_OPCODE,
            i32::from(self.house_id),
            self.frame,
            &payload,
        )
        .ok()
    }

    /// Strict canonical decode: opcode `0x37`, non-negative header House,
    /// zero reserved word and payload tail, and a whitelisted action/schema/
    /// amount/flags/namespace/sequence. Any non-canonical byte yields `None`.
    pub(crate) fn decode(record: &CommandRecord) -> Option<Self> {
        let decoded = Self::parse(record)?;
        decoded.validate_detailed().ok()?;
        Some(decoded)
    }

    /// Canonical structural parse only: opcode, header House, zero reserved
    /// word and tail. Policy (schema/action/amount/flags/namespace/sequence) is
    /// checked separately by [`Self::validate_detailed`].
    fn parse(record: &CommandRecord) -> Option<Self> {
        if record.opcode() != VERA_UI_COMMAND_OPCODE || record.house_id() < 0 {
            return None;
        }
        if record.payload_field::<12, 4>() != [0u8; 4] {
            return None;
        }
        // `encode` always zero-fills beyond BODY_LEN; anything else is
        // non-canonical and must not reach dispatch or a checksum.
        if record.payload()[BODY_LEN..].iter().any(|&byte| byte != 0) {
            return None;
        }
        Some(Self {
            house_id: record.house_id(),
            frame: record.frame_stamp(),
            schema_version: u16::from_le_bytes(record.payload_field::<0, 2>()),
            action_id: u16::from_le_bytes(record.payload_field::<2, 2>()),
            amount: u16::from_le_bytes(record.payload_field::<4, 2>()),
            flags: u16::from_le_bytes(record.payload_field::<6, 2>()),
            sequence: u32::from_le_bytes(record.payload_field::<8, 4>()),
            namespace_id: u64::from_le_bytes(record.payload_field::<16, 8>()),
        })
    }

    /// Validate the body against the compiled whitelist, returning the action
    /// row or the typed reason the record is refused.
    fn validate_detailed(&self) -> Result<&'static GameplayActionSpec, UiCommandRefusal> {
        if self.house_id < 0 || self.flags != 0 || self.sequence == 0 {
            return Err(UiCommandRefusal::InvalidRecord);
        }
        if self.schema_version != UI_COMMAND_SCHEMA_VERSION {
            return Err(UiCommandRefusal::UnsupportedSchema {
                schema_version: self.schema_version,
            });
        }
        let Some(spec) = action_spec(self.action_id) else {
            return Err(UiCommandRefusal::UnknownAction {
                action_id: self.action_id,
            });
        };
        if spec.schema != self.schema_version {
            return Err(UiCommandRefusal::UnsupportedSchema {
                schema_version: self.schema_version,
            });
        }
        let amount = u32::from(self.amount);
        if amount < spec.min_amount || amount > spec.max_amount {
            return Err(UiCommandRefusal::InvalidAmount {
                amount: self.amount,
            });
        }
        if !spec.allowed_namespaces.contains(&self.namespace_id) {
            return Err(UiCommandRefusal::UnsupportedNamespace {
                namespace_id: self.namespace_id,
            });
        }
        Ok(spec)
    }
}

/// Why one UI gameplay command was refused. Duplicate and stale deliveries are
/// not refusals of this kind: they are consumed with no state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UiCommandRefusal {
    /// Non-canonical tail/reserved bytes, zero sequence, nonzero payload flags,
    /// negative House or a record that is not a UI command at all.
    InvalidRecord,
    UnsupportedSchema { schema_version: u16 },
    UnknownAction { action_id: u16 },
    InvalidAmount { amount: u16 },
    UnsupportedNamespace { namespace_id: u64 },
    /// The authenticated source maps to no registered House.
    MissingOwner,
    /// The owning House's registration index does not fit the serialized `i8`
    /// cap-key domain (a corrupt/oversized roster; real rosters are tiny).
    OwnerIndexOutOfRange,
    /// The owning House's cumulative committed grants would exceed the action cap.
    CapReached,
    /// `credits + amount` would overflow `i32`; no wrapping or clamping occurs.
    Overflow,
}

fn refusal_reason(refusal: UiCommandRefusal) -> &'static str {
    match refusal {
        UiCommandRefusal::InvalidRecord => "invalid_record",
        UiCommandRefusal::UnsupportedSchema { .. } => "unsupported_schema",
        UiCommandRefusal::UnknownAction { .. } => "unknown_action",
        UiCommandRefusal::InvalidAmount { .. } => "invalid_amount",
        UiCommandRefusal::UnsupportedNamespace { .. } => "unsupported_namespace",
        UiCommandRefusal::MissingOwner => "missing_owner",
        UiCommandRefusal::OwnerIndexOutOfRange => "owner_index_out_of_range",
        UiCommandRefusal::CapReached => "cap_reached",
        UiCommandRefusal::Overflow => "overflow",
    }
}

fn log_refused(
    binary_frame: u32,
    source: i8,
    opcode: u8,
    sequence: Option<u32>,
    refusal: UiCommandRefusal,
) {
    let sequence = sequence.unwrap_or(0);
    let reason = refusal_reason(refusal);
    log::warn!(
        target: "oreo_ext",
        "[UI-CMD] refused frame={binary_frame} source={source} opcode={opcode:#04x} seq={sequence} reason={reason}"
    );
}

/// Result of checking one `(source, sequence)` against its receipt window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObserveOutcome {
    /// Sequence zero: never a valid receipt; no state changes.
    Zero,
    /// First time this source's window sees the sequence; accepted once.
    Accepted,
    /// Already seen within the window; no state changes.
    Duplicate,
    /// Older than the 64-sequence window; no state changes.
    Stale,
}

/// One source's receipt window: `window` bit `i` says sequence
/// `highest - i` was already accepted. A zero `highest` means nothing seen.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct SeenSequences {
    highest: u32,
    window: u64,
}

/// Per-match UI gameplay command state, owned by `Simulation` and serialized
/// with it. Fresh matches start empty; saves round-trip issuance, receipts and
/// committed grant totals.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExtensionCommandState {
    /// `source -> next sequence to assign`; absent or 1 means the first one.
    /// Zero is the exhausted sentinel after `u32::MAX` was issued/observed.
    next_issue: BTreeMap<i8, u32>,
    /// `source -> sliding receipt window` for at-most-once execution.
    seen: BTreeMap<i8, SeenSequences>,
    /// `resolved owner House index (as i8) -> cumulative GrantCredits committed
    /// this match`. The map stays keyed by `i8` so the serialized shape and
    /// snapshot layout digest are unchanged; the key is the House's stable
    /// registration index (`Houses::index_of`), not the wire source byte.
    granted: BTreeMap<i8, u32>,
    /// C8 / GP-B08 generic player-command state: per-source issuance cursor,
    /// per-source sliding dedupe window and per-owner executed-command counts.
    /// Empty for stock and D21-only worlds and serde-default for older saves.
    #[serde(default)]
    pub(crate) player: crate::sim::player_commands::PlayerCommandState,
}

impl ExtensionCommandState {
    /// Next sequence the engine should reserve for `source`, or `None` when the
    /// source has exhausted the `u32` sequence space. Gate 2's submit path uses
    /// this read-only accessor and commits with [`Self::note_issued`] only after
    /// OutList admission succeeds, so a refused submit does not burn a number.
    #[allow(dead_code, reason = "Gate 2 deferred-drain submission reserves this cursor")]
    pub(crate) fn next_issue(&self, source: i8) -> Option<u32> {
        match self.next_issue.get(&source) {
            None => Some(1),
            Some(&0) => None,
            Some(&next) => Some(next),
        }
    }

    /// Record that `sequence` was issued/admitted for `source`, advancing the
    /// next-issue cursor to at least `sequence + 1`. A nil `sequence` or an
    /// already exhausted cursor is refused. Lower/retransmitted sequences never
    /// move the cursor backwards.
    #[allow(dead_code, reason = "Gate 2 deferred-drain submission commits this cursor")]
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

    /// Cumulative credits committed to the owning House at `owner_key`
    /// (`grant_cap_owner_key(houses, owner)`) this match.
    pub(crate) fn granted_to(&self, owner_key: i8) -> u32 {
        self.granted.get(&owner_key).copied().unwrap_or(0)
    }

    /// Sliding-window receipt check. `true` means this delivery is the first
    /// observation of `(source, sequence)` inside the window and the caller may
    /// apply it once; `false` means zero, duplicate or stale and changes nothing.
    #[allow(dead_code, reason = "Gate 1 tests and Gate 2 status inspect the receipt window")]
    pub(crate) fn observe_sequence(&mut self, source: i8, sequence: u32) -> bool {
        self.observe_sequence_detail(source, sequence)
            == ObserveOutcome::Accepted
    }

    fn observe_sequence_detail(&mut self, source: i8, sequence: u32) -> ObserveOutcome {
        if sequence == 0 {
            return ObserveOutcome::Zero;
        }
        let entry = self.seen.entry(source).or_default();
        let outcome = if entry.highest == 0 {
            // First accepted receipt for this source.
            entry.highest = sequence;
            entry.window = 1;
            ObserveOutcome::Accepted
        } else if sequence > entry.highest {
            // Advance the window. Every accepted bit moves up by `advance`;
            // bits older than 63 fall out. Gaps are allowed: a record skipped
            // as late by DoList never reaches this handler, and a missing
            // sequence must not wedge later ones.
            let advance = sequence - entry.highest;
            entry.highest = sequence;
            entry.window = if advance >= 64 {
                1
            } else {
                (entry.window << advance) | 1
            };
            ObserveOutcome::Accepted
        } else {
            let age = entry.highest - sequence;
            if age >= 64 {
                ObserveOutcome::Stale
            } else {
                let bit = 1u64 << age;
                if entry.window & bit != 0 {
                    ObserveOutcome::Duplicate
                } else {
                    entry.window |= bit;
                    ObserveOutcome::Accepted
                }
            }
        };
        if outcome == ObserveOutcome::Accepted {
            self.note_observed(source, sequence);
        }
        outcome
    }

    /// Keep the issuance cursor ahead of anything already seen for this source.
    /// This makes a later local issue after restore or a control change unable
    /// to reuse a sequence the window would reject as a duplicate. An exhausted
    /// cursor stays exhausted.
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

    fn commit_granted(&mut self, owner_key: i8, total: u32) {
        self.granted.insert(owner_key, total);
    }
}

/// The cap-accounting key for an owning House: its stable native registration
/// index (`Houses::index_of`), if that index fits the serialized `i8` map key.
///
/// House registration order is fixed for a match and serialized with the
/// Houses, so the same owning House maps to the same key on every peer and
/// across save/restore. Under shared control/custom grants several wire
/// sources can resolve to one owner and therefore share this one key. The
/// source-keyed `seen`/`next_issue` maps are deliberately not changed.
pub(crate) fn grant_cap_owner_key(houses: &Houses, owner: InternedId) -> Option<i8> {
    let index = houses.index_of(owner)?;
    i8::try_from(index).ok()
}

/// Execute one decoded synchronized UI gameplay record inside deterministic
/// DoList dispatch.
///
/// `owner` is the registered House the engine resolved from the authenticated
/// record header via `command_sender_owner`; `source` is that same header byte.
/// The handler never reads a target House from the body, never draws RNG, and
/// never invokes a pack callback. Checks run in a fixed order: decode policy,
/// receipt window, owner existence/key, owner-keyed cumulative cap, checked
/// credit addition.
/// Committed credits and a seen sequence are never rolled back by a later
/// refusal; duplicate/stale deliveries return `Ok(())` with no state change.
pub(crate) fn apply_synchronized_command(
    state: &mut ExtensionCommandState,
    houses: &mut Houses,
    owner: InternedId,
    record: &CommandRecord,
    binary_frame: u32,
) -> Result<(), UiCommandRefusal> {
    let source = record.house_id();
    let opcode = record.opcode();
    let Some(decoded) = UiCommandRecord::parse(record) else {
        log_refused(
            binary_frame,
            source,
            opcode,
            None,
            UiCommandRefusal::InvalidRecord,
        );
        return Err(UiCommandRefusal::InvalidRecord);
    };
    let spec = match decoded.validate_detailed() {
        Ok(spec) => spec,
        Err(refusal) => {
            log_refused(
                binary_frame,
                source,
                opcode,
                Some(decoded.sequence),
                refusal,
            );
            return Err(refusal);
        }
    };
    let outcome = state.observe_sequence_detail(source, decoded.sequence);
    // Local-only Gate 2 in-flight ledger: this source/sequence has reached its
    // deterministic resolution (applied, refused, duplicate or stale), so it
    // stops counting against the owner's tentative cap precheck. No-op when no
    // local intent was issued (stock/core tests and remote records).
    crate::sim::ext_native::retire_ui_command_inflight(source, decoded.sequence);
    match outcome {
        ObserveOutcome::Zero => {
            // `validate_detailed` already rejects zero; keep this defensive arm
            // from consulting the cap or touching credits.
            return Err(UiCommandRefusal::InvalidRecord);
        }
        ObserveOutcome::Duplicate => {
            log::info!(
                target: "oreo_ext",
                "[UI-CMD] duplicate frame={binary_frame} source={source} seq={} amount={}",
                decoded.sequence,
                decoded.amount
            );
            return Ok(());
        }
        ObserveOutcome::Stale => {
            log::info!(
                target: "oreo_ext",
                "[UI-CMD] stale frame={binary_frame} source={source} seq={} amount={}",
                decoded.sequence,
                decoded.amount
            );
            return Ok(());
        }
        ObserveOutcome::Accepted => {}
    }
    debug_assert_eq!(spec.id, UI_ACTION_GRANT_CREDITS);
    if spec.id != UI_ACTION_GRANT_CREDITS {
        return Err(UiCommandRefusal::UnknownAction {
            action_id: decoded.action_id,
        });
    }
    let Some(house) = houses.get(&owner) else {
        log_refused(
            binary_frame,
            source,
            opcode,
            Some(decoded.sequence),
            UiCommandRefusal::MissingOwner,
        );
        return Err(UiCommandRefusal::MissingOwner);
    };
    let Some(owner_index) = houses.index_of(owner) else {
        log_refused(
            binary_frame,
            source,
            opcode,
            Some(decoded.sequence),
            UiCommandRefusal::MissingOwner,
        );
        return Err(UiCommandRefusal::MissingOwner);
    };
    let Ok(owner_key) = i8::try_from(owner_index) else {
        log_refused(
            binary_frame,
            source,
            opcode,
            Some(decoded.sequence),
            UiCommandRefusal::OwnerIndexOutOfRange,
        );
        return Err(UiCommandRefusal::OwnerIndexOutOfRange);
    };
    let credits_before = house.economy().credits();
    let amount = u32::from(decoded.amount);
    let granted = state.granted_to(owner_key);
    // The owner-keyed cumulative cap is checked in u32 before any wallet
    // write. A corrupted total that cannot add is refused like exceeding it.
    let next_granted = match granted.checked_add(amount) {
        Some(next) if next <= spec.per_source_cap => next,
        _ => {
            log_refused(
                binary_frame,
                source,
                opcode,
                Some(decoded.sequence),
                UiCommandRefusal::CapReached,
            );
            return Err(UiCommandRefusal::CapReached);
        }
    };
    let amount_i32 = i32::from(decoded.amount);
    // VERA deviation from native `Economy::add_credits` wrapping: grant only
    // when the signed wallet cannot overflow. Refuse otherwise, never clamp.
    let Some(credits_after) = credits_before.checked_add(amount_i32) else {
        log_refused(
            binary_frame,
            source,
            opcode,
            Some(decoded.sequence),
            UiCommandRefusal::Overflow,
        );
        return Err(UiCommandRefusal::Overflow);
    };
    // One wallet owner: existing credit-income helper, whose Economy::add_credits
    // adds exactly `amount` now that overflow has been excluded. It writes only
    // the balance (no score/spent/scenario credits).
    crate::sim::credit_income::add_credits(houses, owner, amount_i32);
    state.commit_granted(owner_key, next_granted);
    log::info!(
        target: "oreo_ext",
        "[UI-CMD] applied frame={binary_frame} source={source} owner_index={owner_index} seq={} amount={} credits_before={credits_before} credits_after={credits_after}",
        decoded.sequence,
        decoded.amount
    );
    Ok(())
}

#[cfg(all(test, tests_sim_c_g))]
mod tests {
    use super::*;

    use crate::net::event_packet::{
        DecodeFailureKind, EncodeBlock, EventPacketCodec, NATIVE_EVENT_PACKET_CAPACITY,
    };
    use crate::sim::command::{
        COMMAND_RECORD_LEN, Command, CommandEnvelope, CommandRecord, event_body_len,
    };
    use crate::sim::command_queue::{
        FrameInfo, NETWORK_CONTROL_RESERVE, NETWORK_SOURCE_COMMAND_CAPACITY,
    };
    use crate::sim::house_state::HouseState;
    use crate::sim::intern::{InternedId, StringInterner};
    use crate::sim::replay::{NATIVE_REPLAY_VERSION, REPLAY_VERSION, ReplayLog};
    use crate::sim::scenario_session::ScenarioGameMode;
    use crate::sim::world::FrameEffects;
    use crate::sim::world::Simulation;
    use crate::util::fnv::{FNV1A64_OFFSET_BASIS, fnv1a64_fold_bytes};

    fn grant(source: i8, frame: i32, sequence: u32, amount: u16) -> UiCommandRecord {
        UiCommandRecord::grant_credits(source, frame, sequence, amount)
    }

    fn valid_record(source: i8, frame: i32, sequence: u32, amount: u16) -> CommandRecord {
        grant(source, frame, sequence, amount)
            .encode()
            .expect("valid demo GrantCredits record")
    }

    fn houses_fixture() -> (Houses, InternedId, InternedId) {
        let mut interner = StringInterner::new();
        let americans = interner.intern("Americans");
        let british = interner.intern("British");
        let mut houses = Houses::default();
        houses.register(HouseState::new(americans, 0, None, true, 10_000, 10));
        houses.register(HouseState::new(british, 1, None, true, 5_000, 10));
        (houses, americans, british)
    }

    fn credits(houses: &Houses, owner: InternedId) -> i32 {
        houses
            .get(&owner)
            .expect("registered House")
            .economy()
            .credits()
    }

    fn world(mode: ScenarioGameMode) -> Simulation {
        let mut sim = Simulation::new();
        sim.session.set_game_mode(mode);
        let americans = sim.interner.intern("Americans");
        let british = sim.interner.intern("British");
        sim.houses
            .register(HouseState::new(americans, 0, None, true, 10_000, 10));
        sim.houses
            .register(HouseState::new(british, 1, None, true, 5_000, 10));
        sim
    }

    fn world_credits(sim: &Simulation, name: &str) -> i32 {
        let owner = sim.interner.get(name).expect("interned House name");
        credits(&sim.houses, owner)
    }

    fn queue_record(sim: &mut Simulation, record: CommandRecord) {
        let tick = sim.session.tick();
        sim.queue_command(CommandEnvelope::synchronized(record, tick));
    }

    fn dispatch_due(sim: &mut Simulation, execute_tick: u64) -> (usize, bool) {
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        let mut effects = FrameEffects::default();
        sim.apply_due_commands(&[], rules, execute_tick, &mut effects)
    }

    fn edited(record: &CommandRecord, at: usize, bytes: &[u8]) -> CommandRecord {
        let mut raw = record.clone();
        raw.payload_mut()[at..at + bytes.len()].copy_from_slice(bytes);
        raw
    }

    // --- 1. canonical 24-byte body, opcode and length table -----------------

    #[test]
    fn record_round_trip_is_canonical_24_byte_body() {
        let record = valid_record(2, 40, 7, 100);
        assert_eq!(COMMAND_RECORD_LEN, 111);
        assert_eq!(record.as_bytes().len(), 111);
        assert_eq!(record.opcode(), 0x37);
        assert_eq!(record.flags(), 0);
        assert_eq!(record.house_id(), 2);
        assert_eq!(record.frame_stamp(), 40);
        let payload = record.payload();
        assert_eq!(payload.len(), 104);
        let mut expected_body = [0u8; 24];
        expected_body[0..2].copy_from_slice(&1u16.to_le_bytes());
        expected_body[2..4].copy_from_slice(&1u16.to_le_bytes());
        expected_body[4..6].copy_from_slice(&100u16.to_le_bytes());
        expected_body[8..12].copy_from_slice(&7u32.to_le_bytes());
        expected_body[16..24].copy_from_slice(&UI_GRANT_DEMO_NAMESPACE_ID.to_le_bytes());
        assert_eq!(&payload[..24], &expected_body);
        assert!(payload[24..].iter().all(|&byte| byte == 0));
        assert_eq!(UiCommandRecord::decode(&record), Some(grant(2, 40, 7, 100)));

        // Wire/body length is sized by the one native table both codecs read.
        assert_eq!(event_body_len(0x37), Some(24));
        assert_eq!(event_body_len(0x37), Some(VERA_UI_COMMAND_PAYLOAD_LEN));
        // Neighbouring/unknown opcodes keep their previous answers.
        assert_eq!(event_body_len(0x35), None);
        assert_eq!(event_body_len(0x36), Some(12));
        assert_eq!(event_body_len(0x38), None);
        assert_eq!(event_body_len(0xff), None);
        // 0x37 is not an economic target-house envelope.
        assert_eq!(
            crate::sim::command::TargetHouseRecord::encode(1, &record),
            None
        );

        // The namespace id is exactly FNV-1a 64 of the generated runtime id.
        assert_eq!(
            fnv1a64_fold_bytes(FNV1A64_OFFSET_BASIS, UI_GRANT_DEMO_RUNTIME_ID.as_bytes()),
            UI_GRANT_DEMO_NAMESPACE_ID
        );
        assert_eq!(UI_GRANT_DEMO_NAMESPACE_ID, 0xAAA5_ED42_820C_CAC9);

        // Constructing an illegal value never emits a record.
        assert!(grant(-1, 0, 1, 100).encode().is_none());
        assert!(grant(0, 0, 0, 100).encode().is_none());
        assert!(grant(0, 0, 1, 0).encode().is_none());
        assert!(grant(0, 0, 1, 501).encode().is_none());
        assert!(UiCommandRecord {
            schema_version: 2,
            ..grant(0, 0, 1, 100)
        }
        .encode()
        .is_none());
        assert!(UiCommandRecord {
            action_id: 2,
            ..grant(0, 0, 1, 100)
        }
        .encode()
        .is_none());
        assert!(UiCommandRecord {
            flags: 1,
            ..grant(0, 0, 1, 100)
        }
        .encode()
        .is_none());
        assert!(UiCommandRecord {
            namespace_id: 0x8CCB_665A_EEE1_C212,
            ..grant(0, 0, 1, 100)
        }
        .encode()
        .is_none());
    }

    // --- 2/3. legal amounts and invalid canonical records ------------------

    #[test]
    fn legal_grants_apply_minimum_maximum_and_exact_credits() {
        let (mut houses, americans, british) = houses_fixture();
        let mut state = ExtensionCommandState::default();

        assert_eq!(
            apply_synchronized_command(
                &mut state,
                &mut houses,
                americans,
                &valid_record(0, 0, 1, 1),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&houses, americans), 10_001);
        assert_eq!(state.granted_to(0), 1);
        assert_eq!(state.next_issue(0), Some(2));

        assert_eq!(
            apply_synchronized_command(
                &mut state,
                &mut houses,
                americans,
                &valid_record(0, 0, 2, GRANT_CREDITS_MAX_AMOUNT),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&houses, americans), 10_501);
        assert_eq!(state.granted_to(0), 501);
        // The other House's wallet is untouched by an issuer-only grant.
        assert_eq!(credits(&houses, british), 5_000);
        assert_eq!(state.granted_to(1), 0);
    }

    #[test]
    fn invalid_records_are_rejected_without_credits_or_state_change() {
        let base = valid_record(0, 0, 1, 100);
        let cases: Vec<(&str, CommandRecord, UiCommandRefusal)> = vec![
            (
                "schema 0",
                edited(&base, 0, &0u16.to_le_bytes()),
                UiCommandRefusal::UnsupportedSchema { schema_version: 0 },
            ),
            (
                "schema 2",
                edited(&base, 0, &2u16.to_le_bytes()),
                UiCommandRefusal::UnsupportedSchema { schema_version: 2 },
            ),
            (
                "action 0",
                edited(&base, 2, &0u16.to_le_bytes()),
                UiCommandRefusal::UnknownAction { action_id: 0 },
            ),
            (
                "action 2",
                edited(&base, 2, &2u16.to_le_bytes()),
                UiCommandRefusal::UnknownAction { action_id: 2 },
            ),
            (
                "amount 0",
                edited(&base, 4, &0u16.to_le_bytes()),
                UiCommandRefusal::InvalidAmount { amount: 0 },
            ),
            (
                "amount max+1",
                edited(&base, 4, &501u16.to_le_bytes()),
                UiCommandRefusal::InvalidAmount { amount: 501 },
            ),
            (
                "flags nonzero",
                edited(&base, 6, &1u16.to_le_bytes()),
                UiCommandRefusal::InvalidRecord,
            ),
            (
                "reserved0 nonzero",
                edited(&base, 12, &1u32.to_le_bytes()),
                UiCommandRefusal::InvalidRecord,
            ),
            (
                "tail first byte nonzero",
                edited(&base, 24, &[1]),
                UiCommandRefusal::InvalidRecord,
            ),
            (
                "tail last byte nonzero",
                edited(&base, 103, &[0x80]),
                UiCommandRefusal::InvalidRecord,
            ),
            (
                "sequence zero",
                edited(&base, 8, &0u32.to_le_bytes()),
                UiCommandRefusal::InvalidRecord,
            ),
            (
                "unknown namespace",
                edited(&base, 16, &0x8CCB_665A_EEE1_C212u64.to_le_bytes()),
                UiCommandRefusal::UnsupportedNamespace {
                    namespace_id: 0x8CCB_665A_EEE1_C212,
                },
            ),
        ];
        for (name, raw, refusal) in cases {
            assert_eq!(UiCommandRecord::decode(&raw), None, "{name}: strict decode");
            let (mut houses, americans, _) = houses_fixture();
            let mut state = ExtensionCommandState::default();
            assert_eq!(
                apply_synchronized_command(&mut state, &mut houses, americans, &raw, 0),
                Err(refusal),
                "{name}: typed refusal"
            );
            assert_eq!(credits(&houses, americans), 10_000, "{name}: no credits");
            assert_eq!(state, ExtensionCommandState::default(), "{name}: no state");
        }

        // A valid record with a non-UI opcode or negative House is not decoded.
        let other = CommandRecord::encode(0x34, 0, 0, &[]).unwrap();
        assert_eq!(UiCommandRecord::decode(&other), None);
        let mut negative = base.clone();
        negative.set_issue_header(0x37, -1, 0);
        assert_eq!(negative.opcode(), 0);
        assert_eq!(UiCommandRecord::decode(&negative), None);
    }

    // --- 4/9. issuer-only authority and independent per-source wallets ------

    #[test]
    fn header_owner_is_paid_even_when_semantic_receiver_names_another_house() {
        let mut sim = world(ScenarioGameMode::Lan);
        let record = valid_record(1, 0, 1, 100); // header source 1 = British
        let envelope = sim
            .decode_native_command_record(&record, 0)
            .expect("0x37 decodes as a raw synchronized carrier");
        let british = sim.interner.get("British").expect("interned British");
        assert_eq!(envelope.owner, british);
        assert!(matches!(
            &envelope.payload,
            Command::SynchronizedRecord { .. }
        ));
        assert_eq!(
            crate::sim::world::decode_native_command_record(
                &sim.substrate.entities,
                &sim.session,
                &sim.houses,
                &record,
                0,
            )
            .map(|envelope| envelope.owner),
            Some(british)
        );

        // The receiver argument is a semantic owner only; the UI handler always
        // resolves the authenticated header owner again.
        let rules = crate::rules::ruleset::RuleSet::empty_for_test();
        assert!(sim.apply_command(
            "Americans",
            &Command::SynchronizedRecord { record },
            Some(rules),
        ));
        assert_eq!(world_credits(&sim, "Americans"), 10_000);
        assert_eq!(world_credits(&sim, "British"), 5_100);
        assert_eq!(sim.ext_commands.granted_to(1), 100);
        assert_eq!(sim.ext_commands.granted_to(0), 0);
    }

    #[test]
    fn two_sources_credit_their_own_houses_in_sender_order() {
        let mut sim = world(ScenarioGameMode::Lan);
        queue_record(&mut sim, valid_record(0, 0, 1, 300));
        queue_record(&mut sim, valid_record(1, 0, 1, 500));
        let (executed, _) = dispatch_due(&mut sim, 0);
        assert_eq!(executed, 2);
        assert_eq!(world_credits(&sim, "Americans"), 10_300);
        assert_eq!(world_credits(&sim, "British"), 5_500);
        assert_eq!(sim.ext_commands.granted_to(0), 300);
        assert_eq!(sim.ext_commands.granted_to(1), 500);

        // A source with an unregistered House index is refused, not clamped.
        let mut ghost = valid_record(9, 0, 1, 100);
        ghost.set_house_id(9);
        sim.queue_command(CommandEnvelope::synchronized(ghost, 0));
        // DoList never dispatches an unregistered sender; nothing changes.
        let (executed, _) = dispatch_due(&mut sim, 0);
        assert_eq!(executed, 0);
        assert_eq!(world_credits(&sim, "Americans"), 10_300);
        assert_eq!(world_credits(&sim, "British"), 5_500);
    }

    // --- 5. namespace policy -------------------------------------------------

    #[test]
    fn only_the_demo_namespace_is_allowed_for_grant_credits() {
        let base = valid_record(0, 0, 1, 100);
        for namespace_id in [
            0u64,
            1,
            0x8CCB_665A_EEE1_C212, // oreo-pack:OreoPack.UiOverlayDemo
            0xA6F8_2EEC_B572_77F4, // demo.d21.ui-credits (not the pack id)
        ] {
            let raw = edited(&base, 16, &namespace_id.to_le_bytes());
            assert_eq!(UiCommandRecord::decode(&raw), None, "{namespace_id:#x}");
        }
        // Only the compiled action row exists; namespace is never looked up
        // independently of its action.
        assert_eq!(GAMEPLAY_ACTIONS.len(), 1);
        let spec = action_spec(UI_ACTION_GRANT_CREDITS).expect("GrantCredits row");
        assert_eq!(spec.schema, 1);
        assert_eq!((spec.min_amount, spec.max_amount), (1, 500));
        assert_eq!(spec.per_source_cap, 1_000);
        assert_eq!(spec.allowed_namespaces, &[UI_GRANT_DEMO_NAMESPACE_ID]);
        assert_eq!(action_spec(0), None);
        assert_eq!(action_spec(2), None);
    }

    // --- 6. receipt window, dedupe, out-of-order, stale ---------------------

    #[test]
    fn observe_sequence_window_accepts_gaps_out_of_order_and_refuses_replays() {
        let mut state = ExtensionCommandState::default();
        assert!(!state.observe_sequence(0, 0));
        assert!(state.observe_sequence(0, 5));
        assert!(!state.observe_sequence(0, 5), "duplicate highest");
        assert!(state.observe_sequence(0, 3), "out-of-order inside window");
        assert!(!state.observe_sequence(0, 3), "duplicate out-of-order");
        assert!(state.observe_sequence(0, 4));
        assert!(state.observe_sequence(0, 8), "gap accepted");
        assert!(state.observe_sequence(0, 6));
        assert_eq!(state.seen.get(&0).map(|seen| seen.highest), Some(8));
        // Jump to 71: 63 advances, so old highest 8 sits at age 63 (still a
        // duplicate); 7 is at age 64 and stale; older skipped bits fell out.
        assert!(state.observe_sequence(0, 71));
        assert!(!state.observe_sequence(0, 8), "duplicate at window edge");
        assert!(!state.observe_sequence(0, 7), "stale at age 64");
        assert!(!state.observe_sequence(0, 6), "stale after shift-out");
        assert!(!state.observe_sequence(0, 71));
        // Receipt state is independent per source.
        assert!(state.observe_sequence(1, 1));
        assert!(!state.observe_sequence(1, 1));
        assert_eq!(state.seen.get(&0).map(|seen| seen.highest), Some(71));
        assert_eq!(state.granted_to(0), 0);
        // next_issue follows the highest observed sequence, never backwards.
        assert_eq!(state.next_issue(0), Some(72));
        assert_eq!(state.next_issue(1), Some(2));
        assert_eq!(state.next_issue(2), Some(1));
    }

    #[test]
    fn next_issue_reservation_never_moves_backwards_and_exhausts_cleanly() {
        let mut state = ExtensionCommandState::default();
        assert_eq!(state.next_issue(0), Some(1));
        assert!(state.note_issued(0, 1));
        assert_eq!(state.next_issue(0), Some(2));
        assert!(state.note_issued(0, 1), "stale note does not regress");
        assert_eq!(state.next_issue(0), Some(2));
        assert!(state.note_issued(0, 3));
        assert_eq!(state.next_issue(0), Some(4));
        assert!(!state.note_issued(1, 0));
        assert_eq!(state.next_issue(1), Some(1));
        // A received max sequence exhausts the cursor rather than wrapping to 0.
        assert!(state.observe_sequence(2, u32::MAX));
        assert_eq!(state.next_issue(2), None);
        assert!(!state.note_issued(2, 2));
        assert_eq!(state.next_issue(2), None);
        assert!(state.note_issued(0, u32::MAX));
        assert_eq!(state.next_issue(0), None);
    }

    #[test]
    fn duplicate_and_stale_deliveries_are_consumed_without_credit_twice() {
        let (mut houses, americans, _) = houses_fixture();
        let mut state = ExtensionCommandState::default();
        let send = |state: &mut ExtensionCommandState,
                    houses: &mut Houses,
                    sequence: u32,
                    amount: u16,
                    frame: u32| {
            apply_synchronized_command(
                state,
                houses,
                americans,
                &valid_record(0, 0, sequence, amount),
                frame,
            )
        };

        assert_eq!(send(&mut state, &mut houses, 1, 100, 10), Ok(()));
        assert_eq!(credits(&houses, americans), 10_100);
        // Duplicate in the same frame / later frame: consumed, no credit.
        assert_eq!(send(&mut state, &mut houses, 1, 100, 10), Ok(()));
        assert_eq!(send(&mut state, &mut houses, 1, 100, 11), Ok(()));
        assert_eq!(credits(&houses, americans), 10_100);
        assert_eq!(state.granted_to(0), 100);

        assert_eq!(send(&mut state, &mut houses, 2, 100, 11), Ok(()));
        assert_eq!(credits(&houses, americans), 10_200);
        assert_eq!(state.granted_to(0), 200);
        assert_eq!(send(&mut state, &mut houses, 1, 100, 12), Ok(()));
        assert_eq!(credits(&houses, americans), 10_200);

        // Jump over a gap: records 3..69 were never observed. Sequence 70 is
        // accepted; 69 is still inside the 64-wide window; 68 and older stale.
        assert_eq!(send(&mut state, &mut houses, 70, 100, 12), Ok(()));
        assert_eq!(credits(&houses, americans), 10_300);
        assert_eq!(state.granted_to(0), 300);
        assert_eq!(send(&mut state, &mut houses, 2, 50, 13), Ok(()));
        assert_eq!(credits(&houses, americans), 10_300, "stale seq 2");
        assert_eq!(send(&mut state, &mut houses, 6, 100, 13), Ok(()));
        assert_eq!(credits(&houses, americans), 10_300, "stale seq 6");
        // 69 is age 1 and was never seen: out-of-order delivery applies once.
        assert_eq!(send(&mut state, &mut houses, 69, 100, 13), Ok(()));
        assert_eq!(credits(&houses, americans), 10_400);
        assert_eq!(state.granted_to(0), 400);
        assert_eq!(send(&mut state, &mut houses, 69, 100, 14), Ok(()));
        assert_eq!(send(&mut state, &mut houses, 70, 100, 14), Ok(()));
        assert_eq!(credits(&houses, americans), 10_400);
        assert_eq!(state.granted_to(0), 400);
        // Age 63 still applies once; a later duplicate is refused.
        assert_eq!(send(&mut state, &mut houses, 7, 100, 15), Ok(()));
        assert_eq!(credits(&houses, americans), 10_500);
        assert_eq!(send(&mut state, &mut houses, 7, 100, 16), Ok(()));
        assert_eq!(credits(&houses, americans), 10_500);
        assert_eq!(state.granted_to(0), 500);
    }

    // --- 7. cumulative per-source cap ----------------------------------------

    #[test]
    fn cumulative_cap_refuses_third_grant_and_keeps_sequence_seen() {
        let (mut houses, americans, british) = houses_fixture();
        let mut state = ExtensionCommandState::default();
        let send = |state: &mut ExtensionCommandState,
                    houses: &mut Houses,
                    owner: InternedId,
                    source: i8,
                    sequence: u32,
                    amount: u16| {
            apply_synchronized_command(
                state,
                houses,
                owner,
                &valid_record(source, 0, sequence, amount),
                0,
            )
        };

        assert_eq!(send(&mut state, &mut houses, americans, 0, 1, 500), Ok(()));
        assert_eq!(send(&mut state, &mut houses, americans, 0, 2, 500), Ok(()));
        assert_eq!(credits(&houses, americans), 11_000);
        assert_eq!(state.granted_to(0), 1_000);

        // Third grant at the cap: refused, no credit change, sequence still seen.
        assert_eq!(
            send(&mut state, &mut houses, americans, 0, 3, 1),
            Err(UiCommandRefusal::CapReached)
        );
        assert_eq!(credits(&houses, americans), 11_000);
        assert_eq!(state.granted_to(0), 1_000);
        assert_eq!(state.seen.get(&0).map(|seen| seen.highest), Some(3));
        // Retransmitting the refused valid sequence is deduped (Ok, no effect),
        // not applied and not counted as a second cap write.
        assert_eq!(send(&mut state, &mut houses, americans, 0, 3, 1), Ok(()));
        // Retransmitting an earlier committed sequence is also a no-op.
        assert_eq!(send(&mut state, &mut houses, americans, 0, 2, 500), Ok(()));
        assert_eq!(credits(&houses, americans), 11_000);
        assert_eq!(state.granted_to(0), 1_000);

        // The cap is per source: British's own budget is untouched.
        assert_eq!(send(&mut state, &mut houses, british, 1, 1, 500), Ok(()));
        assert_eq!(send(&mut state, &mut houses, british, 1, 2, 500), Ok(()));
        assert_eq!(credits(&houses, british), 6_000);
        assert_eq!(
            send(&mut state, &mut houses, british, 1, 3, 1),
            Err(UiCommandRefusal::CapReached)
        );
        assert_eq!(credits(&houses, british), 6_000);
        assert_eq!(state.granted_to(1), 1_000);
        assert_eq!(credits(&houses, americans), 11_000);
    }

    #[test]
    fn two_sources_controlling_one_house_share_the_owner_cap() {
        let (mut houses, americans, british) = houses_fixture();
        let mut state = ExtensionCommandState::default();
        let send = |state: &mut ExtensionCommandState,
                    houses: &mut Houses,
                    source: i8,
                    owner: InternedId,
                    sequence: u32,
                    amount: u16| {
            apply_synchronized_command(
                state,
                houses,
                owner,
                &valid_record(source, 0, sequence, amount),
                0,
            )
        };

        // Source 0 and source 1 both control Americans (owner index 0) under
        // shared control/custom grants. Each may use its own sequence 1, and
        // together they reach the one House cap of 1000.
        assert_eq!(send(&mut state, &mut houses, 0, americans, 1, 500), Ok(()));
        assert_eq!(send(&mut state, &mut houses, 1, americans, 1, 500), Ok(()));
        assert_eq!(credits(&houses, americans), 11_000);
        assert_eq!(credits(&houses, british), 5_000);
        assert_eq!(state.granted_to(0), 1_000, "owner key 0 holds both sources");
        assert_eq!(state.granted_to(1), 0);
        assert_eq!(state.granted.len(), 1);
        // Dedupe/sequence counters remain source-keyed: both sources accepted
        // their own sequence 1 and have independent windows.
        assert_eq!(state.seen.get(&0).map(|seen| seen.highest), Some(1));
        assert_eq!(state.seen.get(&1).map(|seen| seen.highest), Some(1));
        assert_eq!(state.next_issue(0), Some(2));
        assert_eq!(state.next_issue(1), Some(2));

        // Either source's next grant to the same House is refused: the cap is
        // shared, not 1000 per source.
        assert_eq!(
            send(&mut state, &mut houses, 0, americans, 2, 1),
            Err(UiCommandRefusal::CapReached)
        );
        assert_eq!(
            send(&mut state, &mut houses, 1, americans, 2, 1),
            Err(UiCommandRefusal::CapReached)
        );
        assert_eq!(credits(&houses, americans), 11_000);
        assert_eq!(state.granted_to(0), 1_000);
        // Retransmitting either source's already accepted sequence is deduped
        // without credit or cap changes.
        assert_eq!(send(&mut state, &mut houses, 0, americans, 1, 500), Ok(()));
        assert_eq!(send(&mut state, &mut houses, 1, americans, 1, 500), Ok(()));
        assert_eq!(credits(&houses, americans), 11_000);
        assert_eq!(state.granted_to(0), 1_000);

        // A different owning House keeps its own budget.
        assert_eq!(send(&mut state, &mut houses, 0, british, 3, 500), Ok(()));
        assert_eq!(credits(&houses, british), 5_500);
        assert_eq!(state.granted_to(1), 500);
        assert_eq!(state.granted_to(0), 1_000);
    }

    #[test]
    fn granted_totals_are_keyed_by_owner_house_index_not_wire_source() {
        let (mut houses, americans, british) = houses_fixture();
        let mut state = ExtensionCommandState::default();
        let send = |state: &mut ExtensionCommandState,
                    houses: &mut Houses,
                    source: i8,
                    owner: InternedId,
                    sequence: u32,
                    amount: u16| {
            apply_synchronized_command(
                state,
                houses,
                owner,
                &valid_record(source, 0, sequence, amount),
                0,
            )
        };
        assert_eq!(grant_cap_owner_key(&houses, americans), Some(0));
        assert_eq!(grant_cap_owner_key(&houses, british), Some(1));

        // Source 0 controls British (owner index 1): the total is keyed by
        // owner key 1, not by the source byte 0.
        assert_eq!(send(&mut state, &mut houses, 0, british, 1, 300), Ok(()));
        assert_eq!(credits(&houses, british), 5_300);
        assert_eq!(state.granted_to(1), 300);
        assert_eq!(state.granted_to(0), 0);
        // Source 1 controlling the same British House shares owner key 1 and
        // may independently use its own sequence 1.
        assert_eq!(send(&mut state, &mut houses, 1, british, 1, 500), Ok(()));
        assert_eq!(credits(&houses, british), 5_800);
        assert_eq!(state.granted_to(1), 800);
        assert_eq!(state.granted_to(0), 0);
        // Source 0 tops the shared owner total up to the 1000 cap.
        assert_eq!(send(&mut state, &mut houses, 0, british, 2, 200), Ok(()));
        assert_eq!(credits(&houses, british), 6_000);
        assert_eq!(state.granted_to(1), 1_000);
        assert_eq!(
            send(&mut state, &mut houses, 0, british, 3, 1),
            Err(UiCommandRefusal::CapReached)
        );
        assert_eq!(
            send(&mut state, &mut houses, 1, british, 2, 1),
            Err(UiCommandRefusal::CapReached)
        );
        assert_eq!(credits(&houses, british), 6_000);

        // Americans (owner key 0) is untouched and keeps its own budget. Source
        // 0's seq 3 was consumed by the refused British attempt, so use seq 4.
        assert_eq!(send(&mut state, &mut houses, 0, americans, 4, 500), Ok(()));
        assert_eq!(credits(&houses, americans), 10_500);
        assert_eq!(state.granted_to(0), 500);
        assert_eq!(state.granted_to(1), 1_000);
    }

    #[test]
    fn owner_index_beyond_i8_is_refused_without_credits() {
        let mut interner = StringInterner::new();
        let mut houses = Houses::default();
        for index in 0..129usize {
            let name = interner.intern(&format!("House{index}"));
            houses.register(HouseState::new(
                name,
                i32::try_from(index).unwrap(),
                None,
                true,
                1_000,
                10,
            ));
        }
        let in_range = *houses.order().get(127).unwrap();
        let out_of_range = *houses.order().get(128).unwrap();
        assert_eq!(grant_cap_owner_key(&houses, in_range), Some(127));
        assert_eq!(grant_cap_owner_key(&houses, out_of_range), None);
        let before = credits(&houses, out_of_range);
        let mut state = ExtensionCommandState::default();
        assert_eq!(
            apply_synchronized_command(
                &mut state,
                &mut houses,
                out_of_range,
                &valid_record(0, 0, 1, 100),
                0,
            ),
            Err(UiCommandRefusal::OwnerIndexOutOfRange)
        );
        assert_eq!(credits(&houses, out_of_range), before);
        assert!(state.granted.is_empty());
        assert_eq!(state.granted_to(0), 0);
        assert_eq!(state.granted_to(127), 0);
        // The receipt is consumed before owner-key resolution, exactly like a
        // missing owner: the same sequence is deduped rather than retried.
        assert_eq!(state.seen.get(&0).map(|seen| seen.highest), Some(1));
        assert_eq!(
            apply_synchronized_command(
                &mut state,
                &mut houses,
                out_of_range,
                &valid_record(0, 0, 1, 100),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&houses, out_of_range), before);
    }

    // --- 8. checked i32 overflow ---------------------------------------------

    #[test]
    fn wallet_overflow_is_refused_without_wrap_or_partial_grant() {
        let (mut houses, americans, _) = houses_fixture();
        houses
            .get_mut(&americans)
            .expect("Americans")
            .economy_mut()
            .set_credits_for_test(i32::MAX - 10);
        let mut state = ExtensionCommandState::default();
        let send = |state: &mut ExtensionCommandState,
                    houses: &mut Houses,
                    sequence: u32,
                    amount: u16| {
            apply_synchronized_command(
                state,
                houses,
                americans,
                &valid_record(0, 0, sequence, amount),
                0,
            )
        };
        assert_eq!(
            send(&mut state, &mut houses, 1, 500),
            Err(UiCommandRefusal::Overflow)
        );
        assert_eq!(credits(&houses, americans), i32::MAX - 10);
        assert_eq!(state.granted_to(0), 0, "refused grant is not committed");
        assert_eq!(
            state.seen.get(&0).map(|seen| seen.highest),
            Some(1),
            "overflow sequence remains seen"
        );
        // A checked addition that fits succeeds exactly to i32::MAX.
        assert_eq!(send(&mut state, &mut houses, 2, 10), Ok(()));
        assert_eq!(credits(&houses, americans), i32::MAX);
        assert_eq!(state.granted_to(0), 10);
        // One more credit at i32::MAX is refused, never negative.
        assert_eq!(
            send(&mut state, &mut houses, 3, 1),
            Err(UiCommandRefusal::Overflow)
        );
        assert_eq!(credits(&houses, americans), i32::MAX);
        assert_eq!(state.granted_to(0), 10);
    }

    // --- 10. state serialization and diagnostic replay version --------------

    #[test]
    fn extension_state_round_trips_json_and_bincode() {
        let (mut houses, americans, _) = houses_fixture();
        let mut state = ExtensionCommandState::default();
        // seq 1 commits 100; seq 3 commits 250 (gap 2 never seen).
        for (sequence, amount) in [(1u32, 100u16), (3, 250)] {
            assert_eq!(
                apply_synchronized_command(
                    &mut state,
                    &mut houses,
                    americans,
                    &valid_record(0, 0, sequence, amount),
                    0,
                ),
                Ok(())
            );
        }
        // Leave a second source with a note-issued cursor only.
        assert!(state.note_issued(1, 7));
        assert_eq!(state.next_issue(0), Some(4));
        assert_eq!(state.granted_to(0), 350);
        assert_eq!(state.seen.get(&0).map(|seen| seen.highest), Some(3));

        let json = serde_json::to_string(&state).expect("state serializes to JSON");
        let from_json: ExtensionCommandState =
            serde_json::from_str(&json).expect("state deserializes from JSON");
        assert_eq!(from_json, state);
        assert_eq!(from_json.next_issue(0), Some(4));
        assert_eq!(from_json.next_issue(1), Some(8));
        assert_eq!(from_json.granted_to(0), 350);
        assert_eq!(from_json.seen.get(&0).map(|seen| seen.highest), Some(3));

        let bytes = crate::util::save_codec::serialize(&state).expect("state serializes");
        let from_bin: ExtensionCommandState =
            crate::util::save_codec::deserialize(&bytes).expect("state deserializes");
        assert_eq!(from_bin, state);

        // A restored state keeps its dedupe/cap memory: replaying seq 1 or a
        // duplicate seq 3 changes nothing; seq 4 starts from the restored cap.
        let mut restored = from_bin;
        let restored_before = credits(&houses, americans);
        assert_eq!(
            apply_synchronized_command(
                &mut restored,
                &mut houses,
                americans,
                &valid_record(0, 0, 1, 100),
                0,
            ),
            Ok(())
        );
        assert_eq!(
            apply_synchronized_command(
                &mut restored,
                &mut houses,
                americans,
                &valid_record(0, 0, 3, 250),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&houses, americans), restored_before);
        assert_eq!(restored.granted_to(0), 350);
        assert_eq!(
            apply_synchronized_command(
                &mut restored,
                &mut houses,
                americans,
                &valid_record(0, 0, 4, 500),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&houses, americans), restored_before + 500);
        assert_eq!(restored.granted_to(0), 850);
    }

    #[test]
    fn game_snapshot_round_trips_extension_command_state() {
        let mut sim = world(ScenarioGameMode::Lan);
        let americans = sim.interner.get("Americans").expect("interned Americans");
        for (sequence, amount) in [(1u32, 100u16), (3, 250)] {
            assert_eq!(
                apply_synchronized_command(
                    &mut sim.ext_commands,
                    &mut sim.houses,
                    americans,
                    &valid_record(0, 0, sequence, amount),
                    0,
                ),
                Ok(())
            );
        }
        // Leave a second source with a reservation cursor only.
        assert!(sim.ext_commands.note_issued(1, 7));
        let before = sim.ext_commands.clone();
        assert_ne!(before, ExtensionCommandState::default());
        assert_eq!(before.granted_to(0), 350);
        assert_eq!(before.next_issue(0), Some(4));
        assert_eq!(before.next_issue(1), Some(8));
        assert_eq!(before.seen.get(&0).map(|seen| seen.highest), Some(3));

        let bytes = crate::sim::snapshot::GameSnapshot::save_validated(
            &sim,
            0x1234,
            0x5678,
            "d21 ui state",
            0,
        );
        let snapshot: crate::sim::snapshot::GameSnapshot =
            crate::util::save_codec::deserialize(&bytes).expect("snapshot deserializes");
        assert_eq!(snapshot.sim.ext_commands, before);
        assert_eq!(credits(&snapshot.sim.houses, americans), 10_350);
        assert_eq!(snapshot.sim.ext_commands.granted_to(0), 350);
        assert_eq!(snapshot.sim.ext_commands.next_issue(0), Some(4));
        assert_eq!(snapshot.sim.ext_commands.next_issue(1), Some(8));
        assert_eq!(
            snapshot
                .sim
                .ext_commands
                .seen
                .get(&0)
                .map(|seen| seen.highest),
            Some(3)
        );

        // Restored cap/receipt memory still refuses replays; the next sequence
        // continues from the saved cursor.
        let mut restored = snapshot.sim;
        assert_eq!(
            apply_synchronized_command(
                &mut restored.ext_commands,
                &mut restored.houses,
                americans,
                &valid_record(0, 0, 3, 250),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&restored.houses, americans), 10_350);
        assert_eq!(restored.ext_commands.granted_to(0), 350);
        assert_eq!(
            apply_synchronized_command(
                &mut restored.ext_commands,
                &mut restored.houses,
                americans,
                &valid_record(0, 0, 4, 500),
                0,
            ),
            Ok(())
        );
        assert_eq!(credits(&restored.houses, americans), 10_850);
        assert_eq!(restored.ext_commands.granted_to(0), 850);
    }

    #[test]
    fn diagnostic_replay_version_is_7_and_version_6_is_rejected() {
        assert_eq!(REPLAY_VERSION, 7);
        // Native retail recording version is tooling-only and stays 10.
        assert_eq!(NATIVE_REPLAY_VERSION, 10);

        let old_log = br#"{"header":{"version":6},"ticks":[]}"#;
        let error = ReplayLog::decode_json(old_log).unwrap_err().to_string();
        assert!(
            error.contains("incompatible diagnostic replay version 6; expected 7"),
            "{error}"
        );

        let old_startup = br#"{"header":{"version":7},"startup":{"version":6},"ticks":[]}"#;
        let error = ReplayLog::decode_json(old_startup)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("incompatible replay startup version 6; expected 7"),
            "{error}"
        );
    }

    // --- 11. local OutList capacity keeps whole-batch behavior ---------------

    #[test]
    fn full_local_outlist_refuses_the_whole_batch_without_consuming_a_sequence() {
        let mut sim = world(ScenarioGameMode::Lan);
        let limit = NETWORK_SOURCE_COMMAND_CAPACITY - NETWORK_CONTROL_RESERVE;
        let tick = sim.session.tick();
        let batch: Vec<CommandEnvelope> = (0..limit)
            .map(|index| {
                CommandEnvelope::synchronized(
                    valid_record(0, 0, u32::try_from(index + 1).unwrap(), 1),
                    tick,
                )
            })
            .collect();
        assert!(sim.issue_local_commands(batch), "the exact budget fits");
        assert_eq!(sim.pending_local_command_count(), limit);
        assert_eq!(sim.available_local_command_slots(), 0);

        let before = sim.pending_local_command_count();
        let next_before = sim.ext_commands.next_issue(0);
        assert!(
            !sim.issue_local_commands([CommandEnvelope::synchronized(
                valid_record(0, 0, 1, 100),
                tick,
            )]),
            "no OutList slot remains for the UI command"
        );
        assert_eq!(sim.pending_local_command_count(), before, "no partial batch");
        assert_eq!(sim.ext_commands.next_issue(0), next_before);
        assert_eq!(
            sim.ext_commands,
            ExtensionCommandState::default(),
            "a capacity refusal neither executes nor reserves sequence state"
        );
        assert_eq!(world_credits(&sim, "Americans"), 10_000);
    }

    // --- 12. late native policy in network vs offline modes ------------------

    #[test]
    fn network_mode_skips_a_late_ui_record_and_later_sequence_still_applies() {
        let mut sim = world(ScenarioGameMode::Lan);
        sim.session.set_binary_frame_for_test(5);
        sim.queue_command(CommandEnvelope::synchronized(valid_record(0, 4, 7, 100), 0));
        let (executed, _) = dispatch_due(&mut sim, 5);
        assert_eq!(executed, 0, "late record is consumed without execution");
        assert_eq!(world_credits(&sim, "Americans"), 10_000);
        assert_eq!(sim.ext_commands.granted_to(0), 0);
        assert_eq!(sim.ext_commands.seen.get(&0), None, "late seq never seen");

        // The skipped sequence 7 did not wedge the next record.
        sim.queue_command(CommandEnvelope::synchronized(valid_record(0, 5, 8, 100), 0));
        let (executed, _) = dispatch_due(&mut sim, 5);
        assert_eq!(executed, 1);
        assert_eq!(world_credits(&sim, "Americans"), 10_100);
        assert_eq!(sim.ext_commands.granted_to(0), 100);
        assert_eq!(sim.ext_commands.next_issue(0), Some(9));
    }

    #[test]
    fn single_player_dispatches_a_late_ui_record_like_other_native_records() {
        let mut sim = world(ScenarioGameMode::Skirmish);
        sim.session.set_binary_frame_for_test(5);
        sim.queue_command(CommandEnvelope::synchronized(valid_record(0, 4, 1, 100), 0));
        let (executed, _) = dispatch_due(&mut sim, 5);
        assert_eq!(executed, 1);
        assert_eq!(world_credits(&sim, "Americans"), 10_100);
        assert_eq!(sim.ext_commands.granted_to(0), 100);
    }

    // --- 13. Event packet codec, mirror equality, unknown/truncated inputs ---

    fn frame_info(source: i8, event_frame: i32) -> FrameInfo {
        FrameInfo {
            house_id: source,
            event_frame,
            checksum: 0,
            timing_word: 0,
            delay: 0,
        }
    }

    #[test]
    fn event_packet_carries_25_wire_bytes_and_mirror_matches_decoded_record() {
        let source = valid_record(1, 42, 3, 250);
        let header = frame_info(1, 45);
        let mut sender = EventPacketCodec::default();
        let encoded = sender
            .encode_packet(
                &[&source],
                header,
                45,
                NATIVE_EVENT_PACKET_CAPACITY,
            )
            .expect("0x37 encodes into the native event packet");
        assert_eq!(encoded.blocked, None);
        assert_eq!(encoded.consumed_records(), 1);
        assert_eq!(encoded.mirrors.len(), 1);
        // 14-byte FRAMEINFO header + opcode byte + 24-byte body = 39 bytes.
        assert_eq!(encoded.bytes.len(), 14 + 1 + BODY_LEN);
        assert_eq!(encoded.bytes[14], 0x37);
        assert_eq!(&encoded.bytes[15..], &source.payload()[..BODY_LEN]);

        let mirror = &encoded.mirrors[0];
        assert_eq!(mirror.opcode(), 0x37);
        assert_eq!(mirror.flags(), 0);
        assert_eq!(mirror.house_id(), 1);
        assert_eq!(mirror.frame_stamp(), 45, "transport stamps execute frame");
        assert_eq!(mirror.payload(), source.payload());
        assert_eq!(
            UiCommandRecord::decode(mirror),
            Some(grant(1, 45, 3, 250))
        );

        let mut admitted = Vec::new();
        let mut receiver = EventPacketCodec::default();
        let report = receiver
            .decode_packet(&encoded.bytes, |record| {
                admitted.push(record);
                true
            })
            .expect("packet decodes");
        // FRAMEINFO is counted/admitted as the packet header; the UI command
        // is the packet's one command record.
        assert_eq!(report.admitted_records, 2);
        assert_eq!(report.command_count(&encoded.bytes), 1);
        assert_eq!(admitted.len(), 2);
        assert_eq!(admitted[0].opcode(), crate::sim::command_queue::FRAMEINFO_EVENT_OPCODE);
        let remote = &admitted[1];
        assert_eq!(remote, mirror, "wire-decoded record is the local mirror");
        assert_eq!(UiCommandRecord::decode(remote), Some(grant(1, 45, 3, 250)));

        // Unknown neighbour still blocks hard on encode and decode.
        let unknown = CommandRecord::encode(0x35, 1, 45, &[]).unwrap();
        let mut encoder = EventPacketCodec::default();
        let blocked = encoder
            .encode_packet(&[&unknown], header, 45, NATIVE_EVENT_PACKET_CAPACITY)
            .expect("unknown opcode is reported, not encoded");
        assert_eq!(blocked.blocked, Some(EncodeBlock::UnsupportedOpcode(0x35)));
        assert_eq!(blocked.mirrors.len(), 0);
        assert!(blocked.bytes.len() <= 14);
        let mut decoder = EventPacketCodec::default();
        let mut unknown_packet = [0u8; 15];
        unknown_packet[0] = 0x35;
        let error = decoder
            .decode_packet(&unknown_packet, |_| true)
            .expect_err("unknown opcode hard-fails");
        assert_eq!(error.kind, DecodeFailureKind::UnsupportedOpcode(0x35));
    }

    #[test]
    fn truncated_ui_command_packet_is_not_admitted() {
        let source = valid_record(1, 42, 3, 250);
        let header = frame_info(1, 45);
        let encoded = EventPacketCodec::default()
            .encode_packet(&[&source], header, 45, NATIVE_EVENT_PACKET_CAPACITY)
            .unwrap();
        let truncated = &encoded.bytes[..encoded.bytes.len() - 1];
        let mut admitted = Vec::new();
        let report = EventPacketCodec::default()
            .decode_packet(truncated, |record| {
                admitted.push(record);
                true
            })
            .expect("a short fixed tail ends the accepted prefix");
        assert_eq!(report.admitted_records, 1, "only the leading FRAMEINFO");
        assert!(
            admitted
                .iter()
                .all(|record| record.opcode() != VERA_UI_COMMAND_OPCODE),
            "the truncated 0x37 body is not admitted"
        );
        assert_eq!(report.consumed_bytes, 14);

        // A packet that starts directly with a truncated UI body admits nothing.
        let bare = &encoded.bytes[14..encoded.bytes.len() - 1];
        let mut no_header = EventPacketCodec::default();
        let report = no_header
            .decode_packet(bare, |_| panic!("a truncated UI body must not admit"))
            .expect("short leading record is an empty accepted prefix");
        assert_eq!(report.admitted_records, 0);
        assert_eq!(report.consumed_bytes, 0);
    }

    // --- 2/6/9/13 in-process dual-world LAN transport ------------------------

    #[test]
    fn in_process_lan_packet_applies_once_on_both_worlds_with_equal_state() {
        let mut sender = world(ScenarioGameMode::Lan);
        let mut receiver = world(ScenarioGameMode::Lan);
        let record = valid_record(0, 0, 1, 100);
        let tick = sender.session.tick();
        assert!(sender.issue_local_commands([CommandEnvelope::synchronized(record, tick)]));

        let local_records: Vec<CommandRecord> = sender
            .network_command_queues()
            .local_records()
            .expect("local OutList encodes")
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(local_records, vec![valid_record(0, 0, 1, 100)]);
        let refs: Vec<&CommandRecord> = local_records.iter().collect();
        let encoded = EventPacketCodec::default()
            .encode_packet(
                &refs,
                frame_info(0, 0),
                0,
                NATIVE_EVENT_PACKET_CAPACITY,
            )
            .expect("LAN packet encodes");
        sender
            .network_command_queues()
            .commit_local_mirrors(&encoded.mirrors)
            .expect("local mirrors fit reserved DoList slots");
        assert_eq!(sender.pending_local_command_count(), 0);

        // The receiver decodes the same wire packet. The harness has no live
        // checksum owner, so its FRAMEINFO header is counted but not queued;
        // the UI command is admitted exactly as CommandExchange::receive does.
        let mut received = Vec::new();
        let mut decoder = EventPacketCodec::default();
        let report = decoder
            .decode_packet(&encoded.bytes, |record| {
                if record.opcode() == VERA_UI_COMMAND_OPCODE {
                    received.push(record.clone());
                    receiver.admit_native_command_record(record)
                } else {
                    true
                }
            })
            .expect("receiver decodes packet");
        assert_eq!(report.command_count(&encoded.bytes), 1);
        assert_eq!(received.len(), 1);

        // Both peers execute in the same deterministic dispatch tail.
        let (executed_a, _) = dispatch_due(&mut sender, 0);
        let (executed_b, _) = dispatch_due(&mut receiver, 0);
        assert_eq!((executed_a, executed_b), (1, 1));
        assert_eq!(world_credits(&sender, "Americans"), 10_100);
        assert_eq!(world_credits(&receiver, "Americans"), 10_100);
        assert_eq!(world_credits(&receiver, "British"), 5_000);
        assert_eq!(sender.ext_commands, receiver.ext_commands);
        assert_eq!(receiver.ext_commands.granted_to(0), 100);
        assert_eq!(receiver.ext_commands.next_issue(0), Some(2));
        assert!(sender.pending_command_snapshot().is_empty());
        assert!(receiver.pending_command_snapshot().is_empty());

        // Redelivery of the same packet/mirror is a duplicate: no second credit.
        let mut duplicate_state = receiver.ext_commands.clone();
        let receiver_owner = receiver.interner.get("Americans").unwrap();
        assert_eq!(
            apply_synchronized_command(
                &mut duplicate_state,
                &mut receiver.houses,
                receiver_owner,
                &encoded.mirrors[0],
                0,
            ),
            Ok(())
        );
        assert_eq!(world_credits(&receiver, "Americans"), 10_100);
        assert_eq!(duplicate_state.granted_to(0), 100);
        assert_eq!(duplicate_state, receiver.ext_commands);
    }
}

//! Generic local per-object presentation contributions for managed extensions (C5).
//!
//! Managed packs call the append-only Host API callback
//! `LocalPresentationApply` (and read their own accepted set back through
//! `LocalPresentationRead`) synchronously on the hook thread. Those callbacks
//! only touch this bounded, thread-safe mailbox. Nothing here reads or writes
//! the simulation, its hash, saves, replays or the network: a contribution is
//! viewer-local presentation state, exactly like a WASM client module's
//! `Decoration` look.
//!
//! The app's main-thread pump (`app::local_presentation::sync`) runs once per
//! render pass: it publishes the active local battlefield scope, prunes
//! contributions whose subject is dead or despawned, and merges the remaining
//! contributions into the same client-only `LocalLooks` path consumed by
//! `custom_tint` and the body-hidden checks. `LocalLook.tint` is composed by
//! ORing RGB words and adding intensities in thousandths, as
//! `lighting::with_module_tint` already does for WASM decorations, so a
//! managed contribution and a WASM decoration on the same object coexist.
//!
//! Every effective change (apply, clear, dead-subject prune, runtime unload,
//! scenario teardown) advances the monotonic redraw `generation`. The app
//! exposes it as `Some(generation)` in `StillFrame::Battlefield` only while
//! at least one effective contribution is active, and `None` otherwise, so a
//! pulse that changes only local presentation forces a bounded redraw while
//! the simulation stands still and an empty stock battlefield stays keyless.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Receipt status codes (schema `OreoLocalPresentation.Status*`).
pub const STATUS_ACCEPTED: u32 = 0;
pub const STATUS_REFUSED: u32 = 2;

/// Receipt/refusal reason codes (schema `OreoLocalPresentation.Reason*`).
pub const REASON_NONE: u32 = 0;
pub const REASON_INVALID_ARGUMENT: u32 = 1;
pub const REASON_NOT_AUTHORIZED: u32 = 2;
pub const REASON_INACTIVE: u32 = 3;
pub const REASON_LIMIT: u32 = 4;

/// Entry flag bits (schema `OreoLocalPresentation.Flag*`).
/// The object's body is not drawn; it remains selected and clickable.
pub const FLAG_HIDDEN: u32 = 1;
/// Info flag bit: the local active battlefield scope is live.
pub const INFO_FLAG_ACTIVE: u32 = 1;

/// Maximum subjects in one accepted contribution set.
pub const LOCAL_PRESENTATION_MAX_SUBJECTS: u32 = 4096;
/// Largest accepted absolute intensity in thousandths (`10.0` full units).
pub const LOCAL_PRESENTATION_MAX_INTENSITY_MILLI: i32 = 10_000;
/// `tint_rgb` carries `0x00RRGGBB`; the high byte is reserved and must be zero.
pub const LOCAL_PRESENTATION_RGB_MASK: u32 = 0x00FF_FFFF;

/// One bounded per-subject local contribution as accepted over the ABI.
///
/// * `tint_rgb` is `0x00RRGGBB`. Its RGB565 word is ORed into the custom tint
///   word (black adds no colour).
/// * `intensity_milli` is a signed additive intensity in thousandths: `1000`
///   adds one full unit to the custom tint intensity, `-250` dims by a quarter.
/// * `hidden` suppresses the body draw on this screen only.
///
/// A contribution with no colour, zero intensity and `hidden == false` is
/// neutral and is not retained: it changes neither the picture nor the redraw
/// key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalPresentationEntry {
    pub subject: u64,
    pub tint_rgb: u32,
    pub intensity_milli: i32,
    pub hidden: bool,
}

impl LocalPresentationEntry {
    /// True when the entry cannot change any pixel.
    pub fn is_neutral(&self) -> bool {
        !self.hidden && self.tint_rgb == 0 && self.intensity_milli == 0
    }
}

/// C ABI mirror of `OreoLocalPresentationReceipt` (24 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalPresentationReceipt {
    pub status: u32,
    pub reason: u32,
    pub generation: u64,
    pub epoch: u64,
}

/// C ABI mirror of `OreoLocalPresentationInfo` (24 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalPresentationInfo {
    pub generation: u64,
    pub epoch: u64,
    pub count: u32,
    pub flags: u32,
}

/// One effective (merged across runtimes) subject contribution.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EffectivePresentationEntry {
    pub subject: u64,
    pub tint_rgb: u32,
    pub intensity_milli: i32,
    pub hidden: bool,
}

/// One read of the effective presentation state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectivePresentation {
    pub generation: u64,
    pub epoch: u64,
    pub active: bool,
    /// Effective entries in ascending subject order.
    pub entries: Vec<EffectivePresentationEntry>,
}

struct Inner {
    /// Runtime tokens whose Host API callbacks may use this mailbox.
    allowed: Vec<u64>,
    /// Per-runtime accepted contributions, normalised (no neutral entries,
    /// sorted by subject). A runtime's `Apply` replaces its own table only.
    tables: BTreeMap<u64, Vec<LocalPresentationEntry>>,
    generation: u64,
    epoch: u64,
    active: bool,
    source_epoch: u64,
}

impl Inner {
    fn new() -> Self {
        Self {
            allowed: Vec::new(),
            tables: BTreeMap::new(),
            generation: 0,
            epoch: 0,
            active: false,
            source_epoch: 0,
        }
    }

    fn is_allowed(&self, token: u64) -> bool {
        token != 0 && self.allowed.contains(&token)
    }

    fn bump_generation(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
    }

    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
        }
    }

    fn effective_entries(&self) -> Vec<EffectivePresentationEntry> {
        // subject -> (tint_rgb OR, intensity sum, hidden OR)
        let mut merged: BTreeMap<u64, (u32, i64, bool)> = BTreeMap::new();
        for table in self.tables.values() {
            for entry in table {
                let slot = merged.entry(entry.subject).or_insert((0, 0, false));
                slot.0 |= entry.tint_rgb;
                slot.1 += i64::from(entry.intensity_milli);
                slot.2 |= entry.hidden;
            }
        }
        merged
            .into_iter()
            .filter_map(|(subject, (tint_rgb, intensity, hidden))| {
                let intensity = intensity.clamp(
                    i64::from(-LOCAL_PRESENTATION_MAX_INTENSITY_MILLI),
                    i64::from(LOCAL_PRESENTATION_MAX_INTENSITY_MILLI),
                ) as i32;
                let entry = EffectivePresentationEntry {
                    subject,
                    tint_rgb,
                    intensity_milli: intensity,
                    hidden,
                };
                (!(tint_rgb == 0 && intensity == 0 && !hidden)).then_some(entry)
            })
            .collect()
    }

    fn refusal(&self, reason: u32) -> LocalPresentationReceipt {
        LocalPresentationReceipt {
            status: STATUS_REFUSED,
            reason,
            generation: self.generation,
            epoch: self.epoch,
        }
    }
}

/// The process-wide generic local-presentation mailbox.
pub struct LocalPresentationMailbox {
    inner: Mutex<Inner>,
}

impl Default for LocalPresentationMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalPresentationMailbox {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // No code under this lock panics by design; recover a poisoned guard
        // rather than turning a prior fault into a second panic.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers one loaded runtime's opaque `Ctx` token. Idempotent; token 0
    /// is reserved as "no token" and ignored.
    pub fn register_runtime(&self, token: u64) {
        if token == 0 {
            return;
        }
        let mut inner = self.lock();
        if !inner.allowed.contains(&token) {
            inner.allowed.push(token);
        }
    }

    /// Forgets a runtime token whose initialization failed or that was
    /// unloaded. Its accepted contributions are dropped immediately and, when
    /// that changes the effective picture, the redraw generation advances.
    pub fn unregister_runtime(&self, token: u64) {
        let mut inner = self.lock();
        inner.allowed.retain(|allowed| *allowed != token);
        if inner.tables.contains_key(&token) {
            let before = inner.effective_entries();
            inner.tables.remove(&token);
            if before != inner.effective_entries() {
                // The runtime's pixels left the local picture: one redraw.
                inner.bump_generation();
            }
        }
    }

    /// True when `token` is a currently registered runtime token.
    pub fn is_registered(&self, token: u64) -> bool {
        self.lock().is_allowed(token)
    }

    /// Publishes the app's current local active battlefield scope and scenario
    /// epoch. Scope changes bump `epoch` (and the redraw generation when stale
    /// contributions are dropped by a scenario epoch change). Unchanged
    /// publications do nothing.
    pub fn publish_scope(&self, active: bool, source_epoch: u64) {
        let mut inner = self.lock();
        let was_active = inner.active;
        let epoch_changed = active && source_epoch != inner.source_epoch;
        let scope_changed = active != was_active || epoch_changed;
        let mut dropped = false;
        if epoch_changed && !inner.tables.is_empty() {
            inner.tables.clear();
            dropped = true;
        }
        if scope_changed {
            inner.bump_epoch();
        }
        inner.active = active;
        inner.source_epoch = source_epoch;
        if dropped {
            inner.bump_generation();
        }
    }

    /// `LocalPresentationApply`: replaces the calling runtime's contribution
    /// set with `entries` (an empty list clears it). A clear is always
    /// accepted for an authorized runtime, even while the surface is
    /// inactive, so a component can retire its own contribution. A non-empty
    /// set is accepted only on the live local battlefield scope.
    ///
    /// Validation order: authorization, structural arguments, bounds,
    /// scope. Refusals leave the previous contribution set untouched and never
    /// advance the generation. Neutral entries are accepted but not retained.
    pub fn apply(&self, token: u64, entries: &[LocalPresentationEntry]) -> LocalPresentationReceipt {
        let mut inner = self.lock();
        if !inner.is_allowed(token) {
            return inner.refusal(REASON_NOT_AUTHORIZED);
        }
        if entries.len() > LOCAL_PRESENTATION_MAX_SUBJECTS as usize {
            return inner.refusal(REASON_LIMIT);
        }
        // Sorted-by-subject check also rejects duplicates without an extra set.
        let mut sorted = Vec::with_capacity(entries.len());
        let mut previous: Option<u64> = None;
        for entry in entries {
            if entry.subject == 0
                || entry.tint_rgb & !LOCAL_PRESENTATION_RGB_MASK != 0
                || entry.intensity_milli.unsigned_abs()
                    > LOCAL_PRESENTATION_MAX_INTENSITY_MILLI as u32
            {
                return inner.refusal(REASON_INVALID_ARGUMENT);
            }
            if previous.is_some_and(|previous| entry.subject <= previous) {
                return inner.refusal(REASON_INVALID_ARGUMENT);
            }
            previous = Some(entry.subject);
            if !entry.is_neutral() {
                sorted.push(*entry);
            }
        }
        if !sorted.is_empty() && !inner.active {
            return inner.refusal(REASON_INACTIVE);
        }
        let before = inner.effective_entries();
        if sorted.is_empty() {
            inner.tables.remove(&token);
        } else {
            inner.tables.insert(token, sorted);
        }
        let after = inner.effective_entries();
        if before != after {
            inner.bump_generation();
        }
        LocalPresentationReceipt {
            status: STATUS_ACCEPTED,
            reason: REASON_NONE,
            generation: inner.generation,
            epoch: inner.epoch,
        }
    }

    /// Prunes contributions whose subject is no longer alive on the local
    /// world (object death, despawn, limbo removal). Returns how many entries
    /// were dropped. Effective content changes advance the generation.
    pub fn retain_alive(&self, alive: impl Fn(u64) -> bool) -> usize {
        let mut inner = self.lock();
        let before = inner.effective_entries();
        let mut dropped = 0usize;
        for table in inner.tables.values_mut() {
            let length = table.len();
            table.retain(|entry| alive(entry.subject));
            dropped += length - table.len();
        }
        inner.tables.retain(|_, table| !table.is_empty());
        if dropped > 0 {
            let after = inner.effective_entries();
            if before != after {
                inner.bump_generation();
            }
        }
        dropped
    }

    /// Match retirement / world replacement / extension unload: drops every
    /// accepted contribution, marks the surface inactive and advances the
    /// epoch; the redraw generation advances when the picture may have
    /// changed. Runtime registrations are kept (they belong to the loaded
    /// extension, not to the match).
    pub fn teardown(&self) {
        let mut inner = self.lock();
        let had_content = inner.effective_entries().len() > 0;
        let was_active = inner.active;
        inner.tables.clear();
        inner.active = false;
        if had_content {
            inner.bump_generation();
        }
        if had_content || was_active {
            inner.bump_epoch();
        }
    }

    /// True when no runtime registered or contributed and the surface is
    /// inactive; the app pump can then skip scope work for stock runs.
    pub fn is_idle(&self) -> bool {
        let inner = self.lock();
        inner.allowed.is_empty() && inner.tables.is_empty() && !inner.active
    }

    /// The effective merged contribution view and its redraw generation.
    pub fn effective(&self) -> EffectivePresentation {
        let inner = self.lock();
        EffectivePresentation {
            generation: inner.generation,
            epoch: inner.epoch,
            active: inner.active,
            entries: inner.effective_entries(),
        }
    }

    /// `LocalPresentationRead`: the runtime's own accepted entries and the
    /// mailbox info header. `None` for an unknown/zero runtime token.
    pub fn read_runtime(&self, token: u64) -> Option<(LocalPresentationInfo, Vec<LocalPresentationEntry>)> {
        let inner = self.lock();
        if !inner.is_allowed(token) {
            return None;
        }
        let entries = inner.tables.get(&token).cloned().unwrap_or_default();
        let info = LocalPresentationInfo {
            generation: inner.generation,
            epoch: inner.epoch,
            count: entries.len() as u32,
            flags: if inner.active { INFO_FLAG_ACTIVE } else { 0 },
        };
        Some((info, entries))
    }

    /// Test-only direct read of an effective subject's merged entry.
    #[cfg(test)]
    pub fn effective_of(&self, subject: u64) -> Option<EffectivePresentationEntry> {
        self.effective()
            .entries
            .into_iter()
            .find(|entry| entry.subject == subject)
    }
}

/// The process-wide local-presentation mailbox shared by `sim::ext_native` and
/// `app::local_presentation`.
pub fn mailbox() -> &'static LocalPresentationMailbox {
    static MAILBOX: OnceLock<LocalPresentationMailbox> = OnceLock::new();
    MAILBOX.get_or_init(LocalPresentationMailbox::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: u64 = 0xA11CE;

    fn entry(subject: u64, rgb: u32, milli: i32, hidden: bool) -> LocalPresentationEntry {
        LocalPresentationEntry {
            subject,
            tint_rgb: rgb,
            intensity_milli: milli,
            hidden,
        }
    }

    fn active_mailbox() -> LocalPresentationMailbox {
        let mailbox = LocalPresentationMailbox::new();
        mailbox.register_runtime(TOKEN);
        mailbox.publish_scope(true, 1);
        mailbox
    }

    #[test]
    fn apply_merges_tint_intensity_and_hidden_per_subject() {
        let mailbox = active_mailbox();
        assert_eq!(mailbox.effective().generation, 0, "empty mailbox starts keyless");
        let receipt = mailbox.apply(
            TOKEN,
            &[entry(7, 0x00FF_8000, 250, true), entry(9, 0, 500, false)],
        );
        assert_eq!((receipt.status, receipt.reason), (STATUS_ACCEPTED, REASON_NONE));
        assert_eq!(receipt.generation, 1, "first content change advances the redraw generation");
        assert_eq!(receipt.epoch, 1);
        let effective = mailbox.effective();
        assert_eq!(effective.generation, 1);
        assert_eq!(effective.entries.len(), 2);
        assert_eq!(
            effective.entries[0],
            EffectivePresentationEntry {
                subject: 7,
                tint_rgb: 0x00FF_8000,
                intensity_milli: 250,
                hidden: true,
            }
        );
        assert_eq!(
            effective.entries[1],
            EffectivePresentationEntry {
                subject: 9,
                tint_rgb: 0,
                intensity_milli: 500,
                hidden: false,
            }
        );

        // Re-applying identical content is idempotent: no redraw is owed.
        let same = mailbox.apply(
            TOKEN,
            &[entry(7, 0x00FF_8000, 250, true), entry(9, 0, 500, false)],
        );
        assert_eq!(same.generation, 1);

        // A pulse that changes only intensity advances the generation.
        let pulsed = mailbox.apply(
            TOKEN,
            &[entry(7, 0x00FF_8000, 250, true), entry(9, 0, 750, false)],
        );
        assert_eq!(pulsed.generation, 2);
        assert_eq!(mailbox.effective_of(9).unwrap().intensity_milli, 750);

        // Clearing removes the contribution and advances the generation;
        // the effective set is empty again, so the redraw token goes keyless.
        let cleared = mailbox.apply(TOKEN, &[]);
        assert_eq!((cleared.status, cleared.generation), (STATUS_ACCEPTED, 3));
        assert!(mailbox.effective().entries.is_empty());
    }

    #[test]
    fn neutral_entries_do_not_hold_a_redraw_key() {
        let mailbox = active_mailbox();
        let receipt = mailbox.apply(TOKEN, &[entry(5, 0, 0, false)]);
        assert_eq!((receipt.status, receipt.generation), (STATUS_ACCEPTED, 0));
        assert!(mailbox.effective().entries.is_empty());
        let info = mailbox.read_runtime(TOKEN).unwrap().0;
        assert_eq!((info.count, info.flags), (0, INFO_FLAG_ACTIVE));
    }

    #[test]
    fn runtimes_compose_by_or_adding_intensity_and_clamping_the_sum() {
        let mailbox = active_mailbox();
        mailbox.register_runtime(0xB0B);
        // Two runtimes contribute to subject 4: RGB words OR, intensities add.
        mailbox.apply(TOKEN, &[entry(4, 0x00FF_0000, 400, false)]);
        let second = mailbox.apply(0xB0B, &[entry(4, 0x0000_FF00, 900, true)]);
        assert_eq!(second.status, STATUS_ACCEPTED);
        let merged = mailbox.effective_of(4).unwrap();
        assert_eq!(merged.tint_rgb, 0x00FF_FF00);
        assert_eq!(merged.intensity_milli, 1300);
        assert!(merged.hidden);

        // Removing one runtime keeps the other's contribution; its unregister
        // drops its pixels and advances the generation.
        let generation = mailbox.effective().generation;
        mailbox.unregister_runtime(0xB0B);
        let after = mailbox.effective_of(4).unwrap();
        assert_eq!((after.tint_rgb, after.intensity_milli, after.hidden), (0x00FF_0000, 400, false));
        assert_eq!(mailbox.effective().generation, generation + 1);
        assert!(!mailbox.is_registered(0xB0B));

        // Opposite intensities that cancel with no colour leave no effective
        // entry and no redraw key.
        mailbox.apply(TOKEN, &[entry(8, 0, 500, false)]);
        mailbox.register_runtime(0xB0B);
        mailbox.apply(0xB0B, &[entry(8, 0, -500, false)]);
        assert_eq!(mailbox.effective_of(8), None);

        // Each runtime's summed contribution is bounded to +/- 10 full units.
        mailbox.apply(TOKEN, &[entry(12, 0, LOCAL_PRESENTATION_MAX_INTENSITY_MILLI, false)]);
        mailbox.apply(0xB0B, &[entry(12, 0, LOCAL_PRESENTATION_MAX_INTENSITY_MILLI, false)]);
        assert_eq!(
            mailbox.effective_of(12).unwrap().intensity_milli,
            LOCAL_PRESENTATION_MAX_INTENSITY_MILLI
        );
    }

    #[test]
    fn apply_validates_arguments_scope_and_authorization() {
        let mailbox = LocalPresentationMailbox::new();
        // Unknown token is refused without a mutation.
        let unauthorized = mailbox.apply(0x9999, &[entry(1, 0x00FF_0000, 100, false)]);
        assert_eq!((unauthorized.status, unauthorized.reason), (STATUS_REFUSED, REASON_NOT_AUTHORIZED));
        mailbox.register_runtime(TOKEN);
        // Registered but inactive: non-empty sets are refused; a clear is
        // accepted so a retiring component can always drop its own entries.
        let inactive = mailbox.apply(TOKEN, &[entry(1, 0x00FF_0000, 100, false)]);
        assert_eq!((inactive.status, inactive.reason), (STATUS_REFUSED, REASON_INACTIVE));
        let clear = mailbox.apply(TOKEN, &[]);
        assert_eq!((clear.status, clear.reason), (STATUS_ACCEPTED, REASON_NONE));
        mailbox.publish_scope(true, 1);
        assert_eq!(mailbox.read_runtime(TOKEN).unwrap().0.flags, INFO_FLAG_ACTIVE);

        // Zero subject, reserved RGB high byte, out-of-range intensity,
        // duplicate subjects and the batch bound are invalid arguments.
        for bad in [
            entry(0, 0x00FF_0000, 100, false),
            entry(1, 0x01FF_0000, 0, false),
            entry(1, 0, LOCAL_PRESENTATION_MAX_INTENSITY_MILLI + 1, false),
            entry(1, 0, -LOCAL_PRESENTATION_MAX_INTENSITY_MILLI - 1, false),
        ] {
            let refused = mailbox.apply(TOKEN, &[bad]);
            assert_eq!((refused.status, refused.reason), (STATUS_REFUSED, REASON_INVALID_ARGUMENT), "{bad:?}");
        }
        let duplicate = mailbox.apply(TOKEN, &[entry(1, 0, 100, false), entry(1, 0, 0, true)]);
        assert_eq!((duplicate.status, duplicate.reason), (STATUS_REFUSED, REASON_INVALID_ARGUMENT));
        // Subjects must arrive in strictly ascending order; the typed SDK sorts
        // the author's list before it reaches this raw contract.
        let unsorted = mailbox.apply(TOKEN, &[entry(2, 0xFF, 1, false), entry(1, 0xFF, 1, false)]);
        assert_eq!((unsorted.status, unsorted.reason), (STATUS_REFUSED, REASON_INVALID_ARGUMENT));
        let oversized: Vec<_> = (1..=LOCAL_PRESENTATION_MAX_SUBJECTS as u64 + 1)
            .map(|id| entry(id, 0, 1, false))
            .collect();
        let limited = mailbox.apply(TOKEN, &oversized);
        assert_eq!((limited.status, limited.reason), (STATUS_REFUSED, REASON_LIMIT));
        // None of the refusals touched the effective set or generation.
        assert!(mailbox.effective().entries.is_empty());
        assert_eq!(mailbox.effective().generation, 0);

        // A refused replacement leaves the previous set intact.
        mailbox.apply(TOKEN, &[entry(3, 0x0000_00FF, 100, false)]);
        let generation = mailbox.effective().generation;
        let refused = mailbox.apply(TOKEN, &[entry(3, 0, 100, false), entry(3, 0, 200, false)]);
        assert_eq!(refused.reason, REASON_INVALID_ARGUMENT);
        assert_eq!(refused.generation, generation);
        assert_eq!(mailbox.effective_of(3).unwrap().tint_rgb, 0x0000_00FF);

        // Read reports only this runtime's accepted entries.
        mailbox.register_runtime(0xB0B);
        mailbox.apply(0xB0B, &[entry(4, 0, 50, false)]);
        let (info, own) = mailbox.read_runtime(TOKEN).unwrap();
        assert_eq!((info.count, own.len()), (1, 1));
        assert_eq!(own[0].subject, 3);
        assert!(mailbox.read_runtime(0x9999).is_none());
    }

    #[test]
    fn dead_or_despawned_subjects_are_pruned_and_advance_the_generation() {
        let mailbox = active_mailbox();
        mailbox.apply(
            TOKEN,
            &[entry(1, 0x00FF_0000, 100, false), entry(2, 0x0000_FF00, 200, true), entry(3, 0, 300, false)],
        );
        let generation = mailbox.effective().generation;
        // Subjects 1 and 3 are gone (dead or despawned); 2 is still alive.
        let dropped = mailbox.retain_alive(|subject| subject == 2);
        assert_eq!(dropped, 2);
        let effective = mailbox.effective();
        assert_eq!(effective.entries.len(), 1);
        assert_eq!(effective.entries[0].subject, 2);
        assert_eq!(effective.generation, generation + 1);

        // Nothing left to prune: generation stays, and once the last subject
        // dies the effective set (and redraw key) is empty.
        assert_eq!(mailbox.retain_alive(|_| true), 0);
        assert_eq!(mailbox.effective().generation, generation + 1);
        assert_eq!(mailbox.retain_alive(|_| false), 1);
        assert!(mailbox.effective().entries.is_empty());
        assert_eq!(mailbox.effective().generation, generation + 2);
    }

    #[test]
    fn teardown_and_scenario_epoch_clear_contributions_and_advance_generation() {
        let mailbox = active_mailbox();
        mailbox.apply(TOKEN, &[entry(10, 0x00FF_FF00, 500, false)]);
        let before = mailbox.effective();
        assert_eq!(before.generation, 1);
        mailbox.teardown();
        let torn = mailbox.effective();
        assert!(torn.entries.is_empty());
        assert_eq!(torn.generation, 2, "teardown clears the picture and forces one redraw");
        assert_eq!(torn.epoch, before.epoch + 1);
        assert!(!torn.active);
        // Idempotent teardown does not keep bumping the redraw pipe.
        mailbox.teardown();
        assert_eq!(mailbox.effective().generation, 2);

        // A new scenario epoch (same runtime registration) starts empty: stale
        // contributions never leak onto a new world's objects.
        mailbox.publish_scope(true, 2);
        mailbox.apply(TOKEN, &[entry(10, 0x00FF_FF00, 500, false)]);
        assert!(mailbox.effective_of(10).is_some());
        let generation = mailbox.effective().generation;
        mailbox.publish_scope(true, 3);
        assert!(mailbox.effective().entries.is_empty());
        assert_eq!(mailbox.effective().generation, generation + 1);

        // Leaving and returning to the same scenario keeps a static tint
        // (pause/menu does not destroy it); a new Apply is refused meanwhile.
        mailbox.apply(TOKEN, &[entry(10, 0, 250, false)]);
        let generation = mailbox.effective().generation;
        mailbox.publish_scope(false, 3);
        assert_eq!(mailbox.effective().generation, generation);
        assert_eq!(mailbox.apply(TOKEN, &[entry(10, 0, 500, false)]).reason, REASON_INACTIVE);
        mailbox.publish_scope(true, 3);
        assert_eq!(mailbox.effective_of(10).unwrap().intensity_milli, 250);

        // Unload drops the last runtime's pixels and loses authorization.
        mailbox.unregister_runtime(TOKEN);
        assert!(mailbox.effective().entries.is_empty());
        assert!(mailbox.effective().generation > generation);
        assert_eq!(mailbox.apply(TOKEN, &[]).reason, REASON_NOT_AUTHORIZED);
    }

    #[test]
    fn idle_mailbox_reports_no_scope_or_content() {
        let mailbox = LocalPresentationMailbox::new();
        assert!(mailbox.is_idle(), "fresh mailbox has nothing to do");
        mailbox.register_runtime(TOKEN);
        assert!(!mailbox.is_idle(), "a loaded runtime needs its scope published");
        mailbox.publish_scope(true, 1);
        assert!(!mailbox.is_idle());
        mailbox.teardown();
        mailbox.unregister_runtime(TOKEN);
        assert!(mailbox.is_idle());
    }
}

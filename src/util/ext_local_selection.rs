//! Generic local-selection mailbox for managed extensions (C2/C3).
//!
//! Managed packs call the two append-only Host API callbacks
//! (`LocalSelectionRead`, `LocalSelectionApply`) synchronously on the hook
//! thread. The callbacks only touch this bounded, thread-safe mailbox: they
//! never read or write `MatchInputState`, simulation bits or render state.
//! The app's main-thread pump (`app::local_selection::sync`) publishes the
//! ordered local selection ledger each frame and applies queued mutation
//! requests through the existing stock selection path
//! (`apply_selection_mutation` / `queue_selection_snapshot_command`).
//!
//! Semantics:
//! - The snapshot lists local selected subject stable IDs in the engine's
//!   native order (`selected_in_order` / `selected_stable_ids_in_order`).
//!   `revision` changes only when the published content (active, pending,
//!   committed or the ID list) changes. `epoch` changes on activation,
//!   deactivation, a world/scenario replacement while active, or teardown.
//! - The service is active only on the local active battlefield (the same
//!   surface gate as the managed overlay). Replay playback, watcher/observer
//!   sessions, pause/menu/modal/load/outcome/shell surfaces are inactive and
//!   publish an empty inactive snapshot.
//! - `LocalSelectionApply` is authorized by the runtime's opaque per-host
//!   token (`OreoHostApi.Ctx`), registered by `sim::ext_native` on load.
//!   Accepted requests receive a monotonic sequence and are queued FIFO;
//!   the pump later records one terminal outcome (`Applied` with `None` or
//!   `NoChange`, or `Refused` with the precise reason) for every accepted
//!   request. Nothing is sent over the network: the existing local
//!   `Command::Select` frame-ingress path remains the only writer.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// `OreoLocalSelection` operation codes (schema `OreoLocalSelection.Op*`).
pub const OP_REPLACE: u32 = 0;
pub const OP_ADD: u32 = 1;
pub const OP_REMOVE: u32 = 2;
pub const OP_CLEAR: u32 = 3;

/// Snapshot flag bits (schema `OreoLocalSelection.Flag*`).
pub const FLAG_ACTIVE: u32 = 1;
pub const FLAG_PENDING: u32 = 2;
pub const FLAG_COMMITTED: u32 = 4;

/// Receipt status codes (schema `OreoLocalSelection.Status*`).
pub const STATUS_ACCEPTED: u32 = 0;
pub const STATUS_APPLIED: u32 = 1;
pub const STATUS_REFUSED: u32 = 2;

/// Receipt/refusal reason codes (schema `OreoLocalSelection.Reason*`).
pub const REASON_NONE: u32 = 0;
pub const REASON_INVALID_ARGUMENT: u32 = 1;
pub const REASON_NOT_AUTHORIZED: u32 = 2;
pub const REASON_INACTIVE: u32 = 3;
pub const REASON_REPLAY: u32 = 4;
pub const REASON_WATCHER: u32 = 5;
pub const REASON_INPUT_LOCKED: u32 = 6;
pub const REASON_NO_LOCAL_PLAYER: u32 = 7;
pub const REASON_QUEUE_LIMIT: u32 = 8;
pub const REASON_NO_CHANGE: u32 = 9;
pub const REASON_LIMIT: u32 = 10;
pub const REASON_UNAVAILABLE: u32 = 11;

/// Maximum subjects in one accepted mutation request.
pub const LOCAL_SELECTION_MAX_SUBJECTS: u32 = 4096;
/// Maximum subjects in one published snapshot / read.
pub const LOCAL_SELECTION_MAX_SNAPSHOT_SUBJECTS: usize = 65536;
/// Maximum accepted-but-not-yet-applied mutation requests.
pub const LOCAL_SELECTION_MAX_PENDING_REQUESTS: usize = 32;
/// Maximum subjects across all accepted-but-not-yet-applied requests.
pub const LOCAL_SELECTION_MAX_PENDING_SUBJECTS: usize = 16384;
/// Number of terminal outcomes retained for polling hosts.
pub const LOCAL_SELECTION_MAX_OUTCOMES: usize = 128;

/// The app's view of the local selection service for one publication.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalSelectionView {
    /// Local active battlefield (same gate as the managed overlay).
    pub active: bool,
    /// The input ledger holds newest local state not yet committed by the sim.
    pub pending: bool,
    /// The ledger is reconciled with the simulation's committed selected bits.
    pub committed: bool,
    /// Replay playback (local replay or frontend replay player).
    pub replay: bool,
    /// Watcher/observer session.
    pub watcher: bool,
    /// The local simulation session has input locked.
    pub input_locked: bool,
    /// A local player/command owner exists in the live world.
    pub has_local_player: bool,
    /// Scenario epoch the publication belongs to.
    pub source_epoch: u64,
    /// Ordered stable subject IDs (ignored when inactive).
    pub ids: Vec<u64>,
}

impl LocalSelectionView {
    /// Why a mutation cannot be authorized against this published scope, or
    /// `REASON_NONE` when the local selection surface is live.
    pub fn refusal_reason(&self) -> u32 {
        if self.replay {
            REASON_REPLAY
        } else if self.watcher {
            REASON_WATCHER
        } else if !self.active {
            REASON_INACTIVE
        } else if self.input_locked {
            REASON_INPUT_LOCKED
        } else if !self.has_local_player {
            REASON_NO_LOCAL_PLAYER
        } else {
            REASON_NONE
        }
    }
}

/// One read of the published snapshot (`LocalSelectionRead`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishedSelection {
    pub revision: u64,
    pub epoch: u64,
    pub flags: u32,
    pub ids: Vec<u64>,
}

/// C ABI mirror of `OreoLocalSelectionReceipt` (32 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalSelectionReceipt {
    pub status: u32,
    pub reason: u32,
    pub sequence: u64,
    pub epoch: u64,
    pub revision: u64,
}

/// One accepted mutation request awaiting main-thread application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalSelectionRequest {
    pub sequence: u64,
    pub token: u64,
    pub operation: u32,
    pub ids: Vec<u64>,
}

struct Inner {
    /// Runtime tokens whose Host API callbacks may use this mailbox.
    allowed: Vec<u64>,
    revision: u64,
    epoch: u64,
    source_epoch: u64,
    active: bool,
    pending: bool,
    committed: bool,
    replay: bool,
    watcher: bool,
    input_locked: bool,
    has_local_player: bool,
    ids: Vec<u64>,
    next_sequence: u64,
    requests: VecDeque<LocalSelectionRequest>,
    pending_subjects: usize,
    outcomes: VecDeque<LocalSelectionReceipt>,
}

impl Inner {
    fn new() -> Self {
        Self {
            allowed: Vec::new(),
            revision: 0,
            epoch: 0,
            source_epoch: 0,
            active: false,
            pending: false,
            committed: false,
            replay: false,
            watcher: false,
            input_locked: false,
            has_local_player: false,
            ids: Vec::new(),
            next_sequence: 1,
            requests: VecDeque::new(),
            pending_subjects: 0,
            outcomes: VecDeque::new(),
        }
    }

    fn is_allowed(&self, token: u64) -> bool {
        token != 0 && self.allowed.contains(&token)
    }

    fn bump_epoch(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.epoch = 1;
        }
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        if self.revision == 0 {
            self.revision = 1;
        }
    }

    fn push_outcome(&mut self, receipt: LocalSelectionReceipt) {
        while self.outcomes.len() >= LOCAL_SELECTION_MAX_OUTCOMES {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(receipt);
    }

    fn refusal_receipt(&self, reason: u32) -> LocalSelectionReceipt {
        LocalSelectionReceipt {
            status: STATUS_REFUSED,
            reason,
            sequence: 0,
            epoch: self.epoch,
            revision: self.revision,
        }
    }
}

/// The process-wide generic local-selection mailbox.
pub struct LocalSelectionMailbox {
    inner: Mutex<Inner>,
}

impl Default for LocalSelectionMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalSelectionMailbox {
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
    /// unloaded. Requests already queued by the runtime stay in the FIFO
    /// (they were authorized when queued); its future callbacks are refused.
    pub fn unregister_runtime(&self, token: u64) {
        let mut inner = self.lock();
        inner.allowed.retain(|allowed| *allowed != token);
    }

    /// Publishes the app's current view. Unchanged publications do not bump
    /// `revision`; a scope transition bumps `epoch` and `revision`.
    pub fn publish(&self, view: LocalSelectionView) {
        let mut inner = self.lock();
        let was_active = inner.active;
        let scope_changed = view.active != was_active
            || (view.active && view.source_epoch != inner.source_epoch);
        if scope_changed {
            inner.bump_epoch();
        }
        inner.source_epoch = view.source_epoch;
        // Scope diagnostics are retained even while inactive so a refused
        // Apply can report replay/watcher/input-locked precisely.
        inner.replay = view.replay;
        inner.watcher = view.watcher;
        inner.input_locked = view.input_locked;
        inner.has_local_player = view.has_local_player;
        let active = view.active;
        let pending = view.active && view.pending;
        let committed = view.active && view.committed && !view.pending;
        let ids = if view.active { view.ids } else { Vec::new() };
        let changed = scope_changed
            || inner.active != active
            || inner.pending != pending
            || inner.committed != committed
            || inner.ids != ids;
        inner.active = active;
        inner.pending = pending;
        inner.committed = committed;
        inner.ids = ids;
        if changed {
            inner.bump_revision();
        }
    }

    /// True when `token` is a currently registered runtime token.
    pub fn is_registered(&self, token: u64) -> bool {
        self.lock().is_allowed(token)
    }

    /// `LocalSelectionRead`: the latest published snapshot.
    pub fn snapshot(&self) -> PublishedSelection {
        let inner = self.lock();
        let mut flags = 0u32;
        if inner.active {
            flags |= FLAG_ACTIVE;
        }
        if inner.active && inner.pending {
            flags |= FLAG_PENDING;
        }
        if inner.active && inner.committed {
            flags |= FLAG_COMMITTED;
        }
        PublishedSelection {
            revision: inner.revision,
            epoch: inner.epoch,
            flags,
            ids: inner.ids.clone(),
        }
    }

    /// `LocalSelectionApply`: validates one mutation request against the
    /// runtime token and the last published local scope. A non-refused
    /// receipt is `Accepted` (queued FIFO) and carries the request sequence;
    /// the terminal outcome is reported later by [`Self::outcomes_after`].
    pub fn apply(&self, token: u64, operation: u32, ids: &[u64]) -> LocalSelectionReceipt {
        let mut inner = self.lock();
        if !inner.is_allowed(token) {
            return inner.refusal_receipt(REASON_NOT_AUTHORIZED);
        }
        match operation {
            OP_REPLACE | OP_ADD | OP_REMOVE => {
                if ids.len() > LOCAL_SELECTION_MAX_SUBJECTS as usize {
                    return inner.refusal_receipt(REASON_LIMIT);
                }
                if ids.contains(&0) {
                    return inner.refusal_receipt(REASON_INVALID_ARGUMENT);
                }
            }
            OP_CLEAR => {
                if !ids.is_empty() {
                    return inner.refusal_receipt(REASON_INVALID_ARGUMENT);
                }
            }
            _ => return inner.refusal_receipt(REASON_INVALID_ARGUMENT),
        }
        let view = LocalSelectionView {
            active: inner.active,
            pending: inner.pending,
            committed: inner.committed,
            replay: inner.replay,
            watcher: inner.watcher,
            input_locked: inner.input_locked,
            has_local_player: inner.has_local_player,
            source_epoch: inner.source_epoch,
            ids: Vec::new(),
        };
        let scope_reason = view.refusal_reason();
        if scope_reason != REASON_NONE {
            return inner.refusal_receipt(scope_reason);
        }
        if inner.requests.len() >= LOCAL_SELECTION_MAX_PENDING_REQUESTS
            || inner
                .pending_subjects
                .saturating_add(ids.len())
                > LOCAL_SELECTION_MAX_PENDING_SUBJECTS
        {
            return inner.refusal_receipt(REASON_QUEUE_LIMIT);
        }
        let sequence = inner.next_sequence;
        inner.next_sequence = inner.next_sequence.wrapping_add(1);
        if inner.next_sequence == 0 {
            inner.next_sequence = 1;
        }
        inner.pending_subjects += ids.len();
        inner.requests.push_back(LocalSelectionRequest {
            sequence,
            token,
            operation,
            ids: ids.to_vec(),
        });
        LocalSelectionReceipt {
            status: STATUS_ACCEPTED,
            reason: REASON_NONE,
            sequence,
            epoch: inner.epoch,
            revision: inner.revision,
        }
    }

    /// Takes every queued mutation request in FIFO order for the app pump.
    pub fn take_requests(&self) -> Vec<LocalSelectionRequest> {
        let mut inner = self.lock();
        inner.pending_subjects = 0;
        inner.requests.drain(..).collect()
    }

    /// Records one terminal outcome for an accepted request.
    pub fn record_outcome(&self, outcome: LocalSelectionReceipt) {
        let mut inner = self.lock();
        inner.push_outcome(outcome);
    }

    /// Terminal outcomes with `sequence > after_sequence`, oldest first.
    pub fn outcomes_after(&self, after_sequence: u64) -> Vec<LocalSelectionReceipt> {
        let inner = self.lock();
        inner
            .outcomes
            .iter()
            .copied()
            .filter(|outcome| outcome.sequence > after_sequence)
            .collect()
    }

    /// Match retirement / world replacement: clears the published snapshot
    /// and bumps the epoch/revision when it was live, and refuses every
    /// accepted-but-unapplied request (`Inactive`).
    pub fn teardown(&self) {
        let mut inner = self.lock();
        let dropped: Vec<LocalSelectionRequest> = inner.requests.drain(..).collect();
        inner.pending_subjects = 0;
        let changed = inner.active
            || inner.pending
            || inner.committed
            || !inner.ids.is_empty()
            || !dropped.is_empty();
        inner.active = false;
        inner.pending = false;
        inner.committed = false;
        inner.ids.clear();
        inner.replay = false;
        inner.watcher = false;
        inner.input_locked = false;
        inner.has_local_player = false;
        if changed {
            inner.bump_epoch();
            inner.bump_revision();
        }
        let (epoch, revision) = (inner.epoch, inner.revision);
        for request in dropped {
            inner.push_outcome(LocalSelectionReceipt {
                status: STATUS_REFUSED,
                reason: REASON_INACTIVE,
                sequence: request.sequence,
                epoch,
                revision,
            });
        }
    }
}

/// The process-wide local-selection mailbox shared by `sim::ext_native` and
/// `app::local_selection`.
pub fn mailbox() -> &'static LocalSelectionMailbox {
    static MAILBOX: OnceLock<LocalSelectionMailbox> = OnceLock::new();
    MAILBOX.get_or_init(LocalSelectionMailbox::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_view(ids: &[u64], pending: bool) -> LocalSelectionView {
        LocalSelectionView {
            active: true,
            pending,
            committed: !pending,
            has_local_player: true,
            source_epoch: 7,
            ids: ids.to_vec(),
            ..LocalSelectionView::default()
        }
    }

    #[test]
    fn publication_tracks_revision_epoch_and_pending_flag() {
        let mailbox = LocalSelectionMailbox::new();
        let initial = mailbox.snapshot();
        assert_eq!((initial.revision, initial.epoch, initial.flags), (0, 0, 0));
        assert!(initial.ids.is_empty());

        mailbox.publish(active_view(&[11, 7], false));
        let committed = mailbox.snapshot();
        assert_eq!(committed.ids, vec![11, 7]);
        assert_eq!(committed.flags, FLAG_ACTIVE | FLAG_COMMITTED);
        assert_eq!((committed.epoch, committed.revision), (1, 1));

        // An unchanged publication is coalesced.
        mailbox.publish(active_view(&[11, 7], false));
        assert_eq!(mailbox.snapshot().revision, 1);

        mailbox.publish(active_view(&[11, 7], true));
        let pending = mailbox.snapshot();
        assert_eq!(pending.flags, FLAG_ACTIVE | FLAG_PENDING);
        assert_eq!((pending.epoch, pending.revision), (1, 2));

        // Order change is a new revision; inactive is empty and bumps epoch.
        mailbox.publish(active_view(&[7, 11], true));
        assert_eq!(mailbox.snapshot().revision, 3);
        let mut inactive = LocalSelectionView::default();
        inactive.source_epoch = 7;
        mailbox.publish(inactive.clone());
        let gone = mailbox.snapshot();
        assert_eq!(gone.flags, 0);
        assert!(gone.ids.is_empty());
        assert_eq!((gone.epoch, gone.revision), (2, 4));
        mailbox.publish(inactive);
        assert_eq!(mailbox.snapshot().revision, 4);

        // A new scenario while still active bumps the epoch too.
        mailbox.publish(active_view(&[11], false));
        let epoch_two = mailbox.snapshot().epoch;
        let mut next_scenario = active_view(&[11], false);
        next_scenario.source_epoch = 8;
        mailbox.publish(next_scenario);
        assert_eq!(mailbox.snapshot().epoch, epoch_two + 1);
    }

    #[test]
    fn apply_authorizes_scopes_requests_and_reports_outcomes() {
        let mailbox = LocalSelectionMailbox::new();
        // Unknown tokens are refused as unauthorized; a registered runtime
        // with no active local selection surface is refused as inactive.
        let refused = mailbox.apply(0x9999, OP_REPLACE, &[5]);
        assert_eq!((refused.status, refused.reason), (STATUS_REFUSED, REASON_NOT_AUTHORIZED));
        mailbox.register_runtime(0x5555);
        assert_eq!(
            mailbox.apply(0x5555, OP_REPLACE, &[5]).reason,
            REASON_INACTIVE
        );

        // Invalid arguments never consume a sequence.
        assert_eq!(
            mailbox.apply(0x5555, 9, &[5]).reason,
            REASON_INVALID_ARGUMENT
        );
        assert_eq!(
            mailbox.apply(0x5555, OP_CLEAR, &[5]).reason,
            REASON_INVALID_ARGUMENT
        );
        assert_eq!(
            mailbox.apply(0x5555, OP_REPLACE, &[5, 0]).reason,
            REASON_INVALID_ARGUMENT
        );

        // Replay / watcher / inactive / input-locked / no-owner reasons.
        let mut view = active_view(&[], false);
        view.replay = true;
        view.active = false;
        mailbox.publish(view.clone());
        assert_eq!(mailbox.apply(0x5555, OP_REPLACE, &[5]).reason, REASON_REPLAY);
        view.replay = false;
        view.watcher = true;
        mailbox.publish(view.clone());
        assert_eq!(mailbox.apply(0x5555, OP_REPLACE, &[5]).reason, REASON_WATCHER);
        view.watcher = false;
        mailbox.publish(view.clone());
        assert_eq!(mailbox.apply(0x5555, OP_REPLACE, &[5]).reason, REASON_INACTIVE);
        view.active = true;
        view.input_locked = true;
        mailbox.publish(view.clone());
        assert_eq!(mailbox.apply(0x5555, OP_REPLACE, &[5]).reason, REASON_INPUT_LOCKED);
        view.input_locked = false;
        view.has_local_player = false;
        mailbox.publish(view);
        assert_eq!(mailbox.apply(0x5555, OP_REPLACE, &[5]).reason, REASON_NO_LOCAL_PLAYER);

        // Live scope: accepted requests queue FIFO with increasing sequences.
        mailbox.publish(active_view(&[1], false));
        let first = mailbox.apply(0x5555, OP_REPLACE, &[5, 3]);
        assert_eq!((first.status, first.reason), (STATUS_ACCEPTED, REASON_NONE));
        let second = mailbox.apply(0x5555, OP_ADD, &[9]);
        assert!(second.sequence > first.sequence);
        let third = mailbox.apply(0x5555, OP_CLEAR, &[]);
        assert!(third.sequence > second.sequence);
        let queued = mailbox.take_requests();
        assert_eq!(queued.len(), 3);
        assert_eq!((queued[0].operation, queued[0].ids.as_slice()), (OP_REPLACE, &[5u64, 3][..]));
        assert_eq!(queued[1].operation, OP_ADD);
        assert_eq!(queued[2].operation, OP_CLEAR);
        assert!(queued[2].ids.is_empty());
        assert!(mailbox.take_requests().is_empty());

        // Terminal outcomes are bounded and filtered by sequence.
        mailbox.record_outcome(LocalSelectionReceipt {
            status: STATUS_APPLIED,
            reason: REASON_NONE,
            sequence: first.sequence,
            epoch: first.epoch,
            revision: first.revision,
        });
        mailbox.record_outcome(LocalSelectionReceipt {
            status: STATUS_APPLIED,
            reason: REASON_NO_CHANGE,
            sequence: second.sequence,
            epoch: second.epoch,
            revision: second.revision,
        });
        assert_eq!(mailbox.outcomes_after(0).len(), 2);
        assert_eq!(mailbox.outcomes_after(first.sequence).len(), 1);
        assert_eq!(mailbox.outcomes_after(second.sequence).len(), 0);
    }

    #[test]
    fn pending_queue_is_bounded_and_teardown_refuses_unapplied_requests() {
        let mailbox = LocalSelectionMailbox::new();
        mailbox.register_runtime(1);
        mailbox.publish(active_view(&[], false));
        let large: Vec<u64> = (0..LOCAL_SELECTION_MAX_SUBJECTS as u64).map(|id| id + 1).collect();
        let mut accepted = Vec::new();
        for _ in 0..LOCAL_SELECTION_MAX_PENDING_REQUESTS {
            accepted.push(mailbox.apply(1, OP_ADD, &large[..1]));
        }
        assert!(accepted.iter().all(|receipt| receipt.status == STATUS_ACCEPTED));
        let overflow = mailbox.apply(1, OP_ADD, &[1]);
        assert_eq!((overflow.status, overflow.reason), (STATUS_REFUSED, REASON_QUEUE_LIMIT));

        // Too many ids in one request is a Limit refusal.
        let oversized = mailbox.apply(1, OP_REPLACE, &vec![1; LOCAL_SELECTION_MAX_SUBJECTS as usize + 1]);
        assert_eq!((oversized.status, oversized.reason), (STATUS_REFUSED, REASON_LIMIT));

        mailbox.teardown();
        let after_teardown = mailbox.snapshot();
        assert_eq!(after_teardown.flags, 0);
        assert!(mailbox.take_requests().is_empty());
        let outcomes = mailbox.outcomes_after(0);
        assert_eq!(outcomes.len(), LOCAL_SELECTION_MAX_PENDING_REQUESTS);
        assert!(outcomes.iter().all(|outcome| outcome.status == STATUS_REFUSED
            && outcome.reason == REASON_INACTIVE
            && outcome.epoch == after_teardown.epoch));
        // After unregister the token is no longer authorized.
        mailbox.unregister_runtime(1);
        mailbox.publish(active_view(&[], false));
        assert_eq!(mailbox.apply(1, OP_CLEAR, &[]).reason, REASON_NOT_AUTHORIZED);
    }
}

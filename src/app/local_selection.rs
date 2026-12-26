//! Main-thread pump for the generic managed local-selection service (C2/C3).
//!
//! `sim::ext_native`'s append-only `LocalSelectionRead` / `LocalSelectionApply`
//! / `LocalSelectionOutcomes` callbacks are thin wrappers over
//! `util::ext_local_selection::mailbox()`. This module is the app side of that
//! mailbox, called once per render pass beside `ext_ui::render_frame`:
//!
//! 1. Publish the current local selection view: the ordered stable subject IDs
//!    from [`selected_in_order`] (which reuses `selected_stable_ids_in_order`
//!    over the existing `MatchInputState` ledger), the pending-or-committed
//!    state of that ledger, the scenario epoch and the local active
//!    battlefield scope ([`crate::app::ext_ui::overlay_active`]). Replay,
//!    watcher/observer, pause/menu/modal/load/outcome/shell surfaces publish an
//!    empty inactive snapshot. Unchanged frames do not bump the revision.
//! 2. Drain accepted mutation requests FIFO. Each is re-checked against the
//!    live scope (replay/watcher/input-locked/no-local-owner/inactive are
//!    refused with a precise reason) and then applied through the engine's
//!    existing stock selection path, [`apply_local_selection_mutation`],
//!    which wraps `apply_selection_mutation` / `queue_selection_snapshot_command`.
//!    The receipt is terminal: `Applied` with `None` when membership changed,
//!    `Applied` with `NoChange` when stock admission left the membership as it
//!    was, or `Refused` with the scope reason.
//! 3. Publish the updated view (pending ledger + revision) after applying.
//!
//! Selection remains local-only: the stock path schedules the local
//! `Command::Select` frame-ingress command; no network packet is produced and
//! no private memory is touched. [`teardown`] clears the published snapshot,
//! bumps epoch/revision and refuses unapplied requests at match retirement or
//! world replacement alongside `ext_ui::teardown`.

use crate::app::AppState;
use crate::app::input::dispatch::{
    apply_local_selection_mutation, selected_in_order,
};
use crate::app::input::entity_pick::SelectionMutation;
use crate::util::ext_local_selection::{
    self as selection, LocalSelectionReceipt, LocalSelectionRequest, LocalSelectionView,
    OP_ADD, OP_CLEAR, OP_REMOVE, OP_REPLACE, REASON_INACTIVE, REASON_NO_CHANGE, REASON_NONE,
    STATUS_APPLIED, STATUS_REFUSED,
};

/// Builds the current view. Returns `None` while the live simulation is lent
/// to a tick (the published snapshot stays as it was until the world is home
/// again; a teardown still clears it explicitly).
fn observe(state: &AppState) -> Option<LocalSelectionView> {
    let match_state = &state.match_state;
    // A lent tick owns the live world; publishing its presentation snapshot
    // would transiently show an empty selection.
    state.match_state.sim_runtime.home_runtime()?;
    let rules_source = crate::app::shell_rules::RulesSource::of(
        state.frontend.shell_route,
        &state.frontend.screen,
    );
    let rules = crate::app::shell_rules::active_rules(
        rules_source,
        &state.shell_rules,
        &state.match_state.sim_runtime,
    );
    let active = crate::app::ext_ui::overlay_active(state);
    let replay = match_state.match_diagnostics.is_replay_playback()
        || state.frontend.replays.playing();
    let watcher = crate::app::match_runtime::watching::active(match_state);
    let input_locked = state
        .match_state
        .sim_runtime
        .home_runtime()
        .is_some_and(|runtime| runtime.simulation.session().input_locked());
    let has_local_player = state.match_state.local_player_owner().is_some();
    let ids = if active {
        selected_in_order(&state.match_state, rules)
    } else {
        Vec::new()
    };
    let pending = state.match_state.input.selection_order_pending;
    Some(LocalSelectionView {
        active,
        pending,
        committed: active && !pending,
        replay,
        watcher,
        input_locked,
        has_local_player,
        source_epoch: crate::sim::ext_native::current_scenario_epoch(),
        ids,
    })
}

/// Applies one accepted request through the stock mutation path and returns
/// its terminal receipt.
fn apply_request(state: &mut AppState, request: LocalSelectionRequest) -> LocalSelectionReceipt {
    let mailbox = selection::mailbox();
    let Some(view) = observe(state) else {
        // The caller only drains while the world is home, so this is
        // unreachable; refuse conservatively rather than leaving it dangling.
        return LocalSelectionReceipt {
            status: STATUS_REFUSED,
            reason: REASON_INACTIVE,
            sequence: request.sequence,
            epoch: mailbox.snapshot().epoch,
            revision: mailbox.snapshot().revision,
        };
    };
    let scope_reason = view.refusal_reason();
    if scope_reason != REASON_NONE {
        let snapshot = mailbox.snapshot();
        return LocalSelectionReceipt {
            status: STATUS_REFUSED,
            reason: scope_reason,
            sequence: request.sequence,
            epoch: snapshot.epoch,
            revision: snapshot.revision,
        };
    }

    let rules_source = crate::app::shell_rules::RulesSource::of(
        state.frontend.shell_route,
        &state.frontend.screen,
    );
    let rules = crate::app::shell_rules::active_rules(
        rules_source,
        &state.shell_rules,
        &state.match_state.sim_runtime,
    );
    let before = selected_in_order(&state.match_state, rules);

    let mutation = match request.operation {
        OP_REPLACE => SelectionMutation {
            clear: true,
            select: request.ids.clone(),
            deselect: Vec::new(),
        },
        OP_ADD => SelectionMutation {
            clear: false,
            select: request.ids.clone(),
            deselect: Vec::new(),
        },
        OP_REMOVE => SelectionMutation {
            clear: false,
            select: Vec::new(),
            deselect: request.ids.clone(),
        },
        OP_CLEAR => SelectionMutation {
            clear: true,
            select: Vec::new(),
            deselect: Vec::new(),
        },
        _ => {
            let snapshot = mailbox.snapshot();
            return LocalSelectionReceipt {
                status: STATUS_REFUSED,
                reason: selection::REASON_INVALID_ARGUMENT,
                sequence: request.sequence,
                epoch: snapshot.epoch,
                revision: snapshot.revision,
            };
        }
    };
    let applied = apply_local_selection_mutation(state, mutation);
    let rules = crate::app::shell_rules::active_rules(
        rules_source,
        &state.shell_rules,
        &state.match_state.sim_runtime,
    );
    let after = selected_in_order(&state.match_state, rules);
    let snapshot = mailbox.snapshot();
    // The request was processed by the stock path. `NoChange` means the
    // ledger's ordered membership stayed exactly as it was (for example an Add
    // whose subjects stock admission refused, or Remove of non-selected IDs).
    let reason = if applied && after != before {
        REASON_NONE
    } else {
        REASON_NO_CHANGE
    };
    LocalSelectionReceipt {
        status: STATUS_APPLIED,
        reason,
        sequence: request.sequence,
        epoch: snapshot.epoch,
        revision: snapshot.revision,
    }
}

/// Once-per-render-pass app pump (called from `App::render_frame` beside
/// `ext_ui::render_frame`). Publishes the snapshot, applies accepted requests
/// in FIFO order, records their terminal outcomes and republishes.
pub(crate) fn sync(state: &mut AppState) {
    // Stock runs without a loaded native extension pay nothing: no published
    // snapshot and no per-frame scope computation.
    if !crate::sim::ext_native::has_loaded_runtime() {
        return;
    }
    let Some(view) = observe(state) else {
        return;
    };
    let mailbox = selection::mailbox();
    mailbox.publish(view);
    let requests = mailbox.take_requests();
    if requests.is_empty() {
        return;
    }
    for request in requests {
        let mut outcome = apply_request(state, request);
        // Publish the state the request produced before recording its terminal
        // outcome, so the receipt's epoch/revision name that published state.
        if let Some(view) = observe(state) {
            mailbox.publish(view);
        }
        let snapshot = mailbox.snapshot();
        outcome.epoch = snapshot.epoch;
        outcome.revision = snapshot.revision;
        mailbox.record_outcome(outcome);
    }
    if let Some(view) = observe(state) {
        mailbox.publish(view);
    }
}

/// Clears the published snapshot and refuses unapplied requests at match
/// retirement or world replacement. Called beside `ext_ui::teardown`.
pub(crate) fn teardown() {
    selection::mailbox().teardown();
}

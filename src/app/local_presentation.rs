//! Main-thread pump for the generic managed local-presentation service (C5).
//!
//! `sim::ext_native`'s append-only `LocalPresentationApply` /
//! `LocalPresentationRead` callbacks are thin wrappers over
//! `util::ext_local_presentation::mailbox()`. This module is the app side of
//! that mailbox, called once per render pass beside `local_selection::sync`
//! and before the redraw gate:
//!
//! 1. Publish the local active battlefield scope (the same gate as the managed
//!    overlay) and the process scenario epoch. A scenario epoch change or
//!    [`teardown_for_match`] drops stale contributions.
//! 2. Prune contributions whose subject is no longer a live object on the
//!    home world: object death, despawn or limbo removal drops the entry and
//!    advances the redraw generation. A lent tick keeps the last published
//!    set until the world is home again.
//! 3. Convert every remaining effective contribution (already merged across
//!    loaded runtimes) into one [`LocalLook`] per subject and hand both the
//!    map and the redraw key (`Some(generation)` while any contribution is
//!    active, `None` otherwise) to `SimHost::set_managed_local_looks`. Frames
//!    fold that map into the WASM client modules' looks at capture.
//!
//! Presentation stays local-only: nothing here writes the simulation, its
//! hash, saves, replays or the network, and nothing is retained past the
//! match: [`teardown_for_match`] clears the mailbox and the host's managed
//! looks at match retirement or world replacement.

use crate::app::match_runtime::state::MatchState;
use crate::app::presentation::frame::{LocalLook, LocalLooks, managed_tint_intensity};
use crate::app::AppState;
use crate::util::ext_local_presentation as presentation;

/// Converts the effective merged contributions into the client-only
/// [`LocalLooks`] the presentation frames read. Tint intensity is carried in
/// thousandths; [`managed_tint_intensity`] restores the full-unit value that
/// `with_module_tint` adds back exactly.
pub(crate) fn managed_looks(effective: &[presentation::EffectivePresentationEntry]) -> LocalLooks {
    let mut looks = LocalLooks::new();
    for entry in effective {
        let mut look = LocalLook::default();
        if entry.tint_rgb != 0 || entry.intensity_milli != 0 {
            look.tint = Some((
                [
                    ((entry.tint_rgb >> 16) & 0xFF) as u8,
                    ((entry.tint_rgb >> 8) & 0xFF) as u8,
                    (entry.tint_rgb & 0xFF) as u8,
                ],
                managed_tint_intensity(entry.intensity_milli),
            ));
        }
        look.hidden = entry.hidden;
        looks.insert(entry.subject, look);
    }
    looks
}

/// Once-per-render-pass app pump (called from `App::render_frame` beside
/// `local_selection::sync`, before the redraw gate and draw).
pub(crate) fn sync(state: &mut AppState) {
    let mailbox = presentation::mailbox();
    let active = crate::app::ext_ui::overlay_active(state);
    let source_epoch = crate::sim::ext_native::current_scenario_epoch();
    mailbox.publish_scope(active, source_epoch);
    match state.match_state.sim_runtime.home_runtime() {
        Some(runtime) => {
            // Object death, despawn or limbo removal: a live body on the
            // local home world is the only subject worth a look.
            let simulation = &runtime.simulation;
            mailbox.retain_alive(|subject| {
                simulation
                    .entities()
                    .get(subject)
                    .is_some_and(|entity| entity.is_alive())
            });
        }
        None if !active => {
            // No local world at all (shell, match retired): drop anything a
            // surviving registration still held rather than resume it later.
            if !mailbox.is_idle() {
                mailbox.retain_alive(|_| false);
            }
        }
        // Active but lent: a tick owns the live world; keep the last set
        // until it comes home (the lent frame has already been captured).
        None => {}
    }
    let effective = mailbox.effective();
    let looks = managed_looks(&effective.entries);
    let key = (!looks.is_empty()).then_some(effective.generation);
    state
        .match_state
        .sim_runtime
        .set_managed_local_looks(looks, key);
}

/// Match retirement / world replacement / extension unload: clears every
/// accepted contribution and the host's managed looks and redraw key at once.
/// Called beside `ext_ui::teardown` / `local_selection::teardown`.
pub(crate) fn teardown_for_match(match_state: &mut MatchState) {
    presentation::mailbox().teardown();
    match_state
        .sim_runtime
        .set_managed_local_looks(LocalLooks::new(), None);
}

#[cfg(all(test, tests_app_match))]
mod tests {
    use super::*;
    use crate::util::ext_local_presentation::{LocalPresentationEntry, LocalPresentationMailbox};

    #[test]
    fn effective_entries_become_local_looks_with_exact_thousandths() {
        let entries: Vec<_> = [7u64, 8, 9, 10]
            .into_iter()
            .enumerate()
            .map(|(index, subject)| presentation::EffectivePresentationEntry {
                subject,
                tint_rgb: [0x00FF_8000, 0, 0x0012_3456, 0][index],
                intensity_milli: [250, 500, -750, 1000][index],
                hidden: index == 1,
            })
            .collect();
        let looks = managed_looks(&entries);
        assert_eq!(looks.len(), 4);
        let tinted = looks[&7];
        assert_eq!(tinted.tint, Some(([0xFF, 0x80, 0x00], managed_tint_intensity(250))));
        assert!(!tinted.hidden);
        // Intensity-only contribution: black colour, positive intensity.
        let bright = looks[&8];
        assert_eq!(bright.tint.unwrap().0, [0, 0, 0]);
        assert!(bright.hidden);
        // Negative intensity still round-trips through the exact truncating
        // conversion `with_module_tint` performs.
        let dim = looks[&9];
        assert_eq!(dim.tint.unwrap().0, [0x12, 0x34, 0x56]);
        assert_eq!((dim.tint.unwrap().1 * 1000.0) as i32, -750);
        // Every accepted milli value is recovered exactly.
        for milli in (-presentation::LOCAL_PRESENTATION_MAX_INTENSITY_MILLI
            ..=presentation::LOCAL_PRESENTATION_MAX_INTENSITY_MILLI)
        {
            let value = managed_tint_intensity(milli);
            assert_eq!((value * 1000.0) as i32, milli, "milli {milli}");
        }
    }

    #[test]
    fn mailbox_effective_entries_keep_redraw_key_only_while_content_exists() {
        let mailbox = LocalPresentationMailbox::new();
        mailbox.register_runtime(0x5151);
        mailbox.publish_scope(true, 1);
        let receipt = mailbox.apply(
            0x5151,
            &[LocalPresentationEntry {
                subject: 42,
                tint_rgb: 0x0000_FFFF,
                intensity_milli: 600,
                hidden: false,
            }],
        );
        assert_eq!(receipt.status, presentation::STATUS_ACCEPTED);
        let effective = mailbox.effective();
        let looks = managed_looks(&effective.entries);
        assert_eq!(looks.len(), 1);
        assert_eq!(
            (!looks.is_empty()).then_some(effective.generation),
            Some(receipt.generation)
        );
        // Death of the only subject leaves nothing to draw and no redraw key.
        assert_eq!(mailbox.retain_alive(|_| false), 1);
        let effective = mailbox.effective();
        let looks = managed_looks(&effective.entries);
        assert!(looks.is_empty());
        assert_eq!((!looks.is_empty()).then_some(effective.generation), None);
    }
}

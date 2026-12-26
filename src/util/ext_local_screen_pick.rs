//! Generic local screen-pick snapshot mailbox for managed extensions (C9).
//!
//! `LocalScreenPick` is an append-only read-only Host API callback: the app's
//! main-thread pump (`app::local_screen_pick::sync`) publishes, once per render
//! pass, the current local battlefield's screen-space selection candidates and
//! their frame-pixel anchor positions. The callback only touches this bounded,
//! thread-safe mailbox; it never reads the live simulation, input state, render
//! state or network; no mutation request exists.
//!
//! Semantics:
//! - Entries are the objects the stock tactical band box would be allowed to
//!   select on this frame (own/authorized, alive, on the map, selectable,
//!   matching the band candidate gates). Buildings use the bulk live-building
//!   registration path. `flags & ENTRY_OWNED` is set when the local player's
//!   command projection can order the object.
//! - `screen_x`/`screen_y` are the object's drawn anchor in frame pixels
//!   `(projected_world - camera) * zoom`, rounded to nearest integer; the same
//!   coordinate space as `LocalGestureEvent.X/Y` and the band rectangle.
//! - `entries` are in the band preflight encounter (draw) order. The list is
//!   capped at `MAX_ENTRIES`; when capped, `INFO_TRUNCATED` is set in `flags`
//!   and the retained prefix is still valid. The published `count` is always
//!   the number of returned entries.
//! - `revision` changes only when the active flag, truncation flag or the
//!   returned entry list changes. `epoch` changes on activation, deactivation,
//!   a world/scenario replacement while active, or teardown.
//! - The service is active only on the local active battlefield (same gate as
//!   the managed overlay). Replay, watcher, pause/menu/modal/load/outcome/shell
//!   publish an empty inactive snapshot. While the world is lent to a tick the
//!   last published list stays valid for that tick's read-only copies.

use std::sync::{Mutex, MutexGuard, OnceLock};

pub const INFO_ACTIVE: u32 = 1;
pub const INFO_TRUNCATED: u32 = 2;
pub const ENTRY_OWNED: u32 = 1;
pub const MAX_ENTRIES: usize = 2048;

/// One screen-space candidate entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenPickEntry {
    pub subject: u64,
    pub screen_x: i32,
    pub screen_y: i32,
    pub flags: u32,
}

/// One published snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScreenPickView {
    pub active: bool,
    pub source_epoch: u64,
    pub entries: Vec<ScreenPickEntry>,
    pub truncated: bool,
}

/// One read of the published snapshot (`LocalScreenPick`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PublishedScreenPick {
    pub revision: u64,
    pub epoch: u64,
    pub flags: u32,
    pub entries: Vec<ScreenPickEntry>,
}

struct Inner {
    allowed: Vec<u64>,
    revision: u64,
    epoch: u64,
    source_epoch: u64,
    active: bool,
    truncated: bool,
    entries: Vec<ScreenPickEntry>,
}

impl Inner {
    fn new() -> Self {
        Self {
            allowed: Vec::new(),
            revision: 0,
            epoch: 0,
            source_epoch: 0,
            active: false,
            truncated: false,
            entries: Vec::new(),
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
}

/// The process-wide local screen-pick mailbox.
pub struct LocalScreenPickMailbox {
    inner: Mutex<Inner>,
}

impl Default for LocalScreenPickMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalScreenPickMailbox {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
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

    /// Forgets a runtime token whose initialization failed or that was unloaded.
    pub fn unregister_runtime(&self, token: u64) {
        let mut inner = self.lock();
        inner.allowed.retain(|allowed| *allowed != token);
    }

    /// Publishes the app's current view. Unchanged publications do not bump
    /// `revision`; a scope transition bumps `epoch` and `revision`.
    pub fn publish(&self, view: ScreenPickView) {
        let mut inner = self.lock();
        let was_active = inner.active;
        let scope_changed = view.active != was_active
            || (view.active && view.source_epoch != inner.source_epoch);
        if scope_changed {
            inner.bump_epoch();
        }
        inner.source_epoch = view.source_epoch;
        let active = view.active;
        let truncated = active && view.truncated;
        let entries = if active { view.entries } else { Vec::new() };
        let changed = scope_changed
            || inner.active != active
            || inner.truncated != truncated
            || inner.entries != entries;
        inner.active = active;
        inner.truncated = truncated;
        inner.entries = entries;
        if changed {
            inner.bump_revision();
        }
    }

    /// True when `token` is a currently registered runtime token.
    pub fn is_registered(&self, token: u64) -> bool {
        self.lock().is_allowed(token)
    }

    /// The latest published snapshot.
    pub fn snapshot(&self) -> PublishedScreenPick {
        let inner = self.lock();
        let mut flags = 0u32;
        if inner.active {
            flags |= INFO_ACTIVE;
        }
        if inner.active && inner.truncated {
            flags |= INFO_TRUNCATED;
        }
        PublishedScreenPick {
            revision: inner.revision,
            epoch: inner.epoch,
            flags,
            entries: inner.entries.clone(),
        }
    }

    /// Match retirement / world replacement / extension unload: clears the
    /// published list and bumps epoch/revision when the service was live.
    pub fn teardown(&self) {
        let mut inner = self.lock();
        let changed = inner.active || inner.truncated || !inner.entries.is_empty();
        inner.active = false;
        inner.truncated = false;
        inner.entries.clear();
        if changed {
            inner.bump_epoch();
            inner.bump_revision();
        }
    }
}

/// The process-wide local screen-pick mailbox shared by `sim::ext_native` and
/// `app::local_screen_pick`.
pub fn mailbox() -> &'static LocalScreenPickMailbox {
    static MAILBOX: OnceLock<LocalScreenPickMailbox> = OnceLock::new();
    MAILBOX.get_or_init(LocalScreenPickMailbox::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(subject: u64, x: i32, y: i32, flags: u32) -> ScreenPickEntry {
        ScreenPickEntry { subject, screen_x: x, screen_y: y, flags }
    }

    #[test]
    fn publish_bumps_revision_only_on_content_change_and_epoch_on_scope() {
        let mailbox = LocalScreenPickMailbox::new();
        mailbox.publish(ScreenPickView { active: true, source_epoch: 7, entries: vec![entry(1, 10, 20, ENTRY_OWNED)], truncated: false });
        let first = mailbox.snapshot();
        assert_eq!(first.flags, INFO_ACTIVE);
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.revision, 1);
        assert_eq!(first.epoch, 1);
        // Identical publish: neither revision nor epoch changes.
        mailbox.publish(ScreenPickView { active: true, source_epoch: 7, entries: vec![entry(1, 10, 20, ENTRY_OWNED)], truncated: false });
        assert_eq!(mailbox.snapshot(), first);
        // Position change: revision only.
        mailbox.publish(ScreenPickView { active: true, source_epoch: 7, entries: vec![entry(1, 11, 20, ENTRY_OWNED)], truncated: false });
        let moved = mailbox.snapshot();
        assert_eq!(moved.revision, first.revision + 1);
        assert_eq!(moved.epoch, first.epoch);
        assert_eq!(moved.entries[0].screen_x, 11);
        // Truncation flag change bumps revision.
        mailbox.publish(ScreenPickView { active: true, source_epoch: 7, entries: vec![entry(1, 11, 20, ENTRY_OWNED)], truncated: true });
        let truncated = mailbox.snapshot();
        assert_eq!(truncated.revision, moved.revision + 1);
        assert_eq!(truncated.flags, INFO_ACTIVE | INFO_TRUNCATED);
        // Deactivation clears entries and bumps epoch+revision.
        mailbox.publish(ScreenPickView { active: false, source_epoch: 7, entries: vec![entry(2, 0, 0, 0)], truncated: true });
        let off = mailbox.snapshot();
        assert_eq!(off.flags, 0);
        assert!(off.entries.is_empty());
        assert_eq!(off.epoch, truncated.epoch + 1);
        assert_eq!(off.revision, truncated.revision + 1);
    }

    #[test]
    fn inactive_snapshot_is_empty_and_teardown_bumps_once() {
        let mailbox = LocalScreenPickMailbox::new();
        assert_eq!(mailbox.snapshot(), PublishedScreenPick::default());
        mailbox.publish(ScreenPickView { active: true, source_epoch: 3, entries: vec![entry(5, 100, 200, ENTRY_OWNED)], truncated: false });
        mailbox.teardown();
        let gone = mailbox.snapshot();
        assert_eq!(gone.flags, 0);
        assert!(gone.entries.is_empty());
        assert_eq!(gone.epoch, 2);
        assert_eq!(gone.revision, 2);
        // Teardown when already inactive is a no-op.
        mailbox.teardown();
        assert_eq!(mailbox.snapshot(), gone);
    }

    #[test]
    fn token_registration_is_required_and_zero_is_reserved() {
        let mailbox = LocalScreenPickMailbox::new();
        assert!(!mailbox.is_registered(0));
        mailbox.register_runtime(0);
        assert!(!mailbox.is_registered(0));
        mailbox.register_runtime(9);
        mailbox.register_runtime(9);
        assert!(mailbox.is_registered(9));
        mailbox.unregister_runtime(9);
        assert!(!mailbox.is_registered(9));
    }
}

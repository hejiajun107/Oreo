//! Bounded, thread-safe mailbox between extension Host API callbacks
//! (`sim::ext_native`) and the match's extension UI host (`app::ext_ui`).
//!
//! Managed packs call the four synchronous Host API callbacks on the hook
//! thread. They only touch this mailbox and the pure VUI1 codec: no `Gui`,
//! renderer or app state, and no callbacks into managed code while the app
//! thread renders. The app thread moves owned requests out and releases the
//! lock before touching any `Gui`.
//!
//! Everything is bounded (DESIGN Phase B1 §3.2):
//! - one owner token at a time (first valid non-empty Submit claims it);
//! - pending requests <= 256 frames and <= 4 MiB of Submit bytes;
//! - one Submit frame <= 64 KiB;
//! - queued events <= 256; one poll returns at most 64 events;
//! - exceeding a bound clears pending work, bumps the generation, logs once
//!   at target `oreo_ext_ui` and quarantines the UI until the owner resets.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, OnceLock};

use super::ext_ui_wire::{
    UI_EVENT_RECORD_SIZE, UI_FRAME_HEADER_SIZE, UI_MAX_SUBMIT_FRAME_BYTES, UiClientEvent,
    UiWireError, decode_submit_frame, encode_events_frame,
};

/// `ui_submit` status: accepted into the pending queue.
pub const UI_STATUS_OK: i32 = 0;
/// Malformed wire (syntax/length/encoding).
pub const UI_STATUS_INVALID_ARGUMENT: i32 = 1;
/// Not the UI owner, unknown runtime token, or host closing/inactive.
pub const UI_STATUS_REFUSED: i32 = 4;
/// Queue/byte/frame budget exceeded (a rejected oversized frame, or the
/// submit that overflowed a queue and quarantined the UI).
pub const UI_STATUS_LIMIT: i32 = 6;
/// Unsupported VUI1 protocol version.
pub const UI_STATUS_VERSION_MISMATCH: i32 = 7;
/// UI is quarantined after an overflow/apply failure; the owner must reset.
pub const UI_STATUS_DISABLED: i32 = 9;

/// At most this many requests (Submit frames plus pending Reset markers).
pub const EXT_UI_MAX_PENDING_FRAMES: usize = 256;
/// At most this many pending Submit bytes across the queue.
pub const EXT_UI_MAX_PENDING_BYTES: usize = 4 * 1024 * 1024;
/// At most this many host → extension events queued between polls.
pub const EXT_UI_MAX_QUEUED_EVENTS: usize = 256;
/// At most this many events returned by one `ui_poll_input`.
pub const EXT_UI_POLL_BATCH_EVENTS: usize = 64;

/// One app-bound request, applied in order at the next render boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiRequest {
    /// Remove the owner's overlay, clear its interaction state and bump the
    /// generation.
    Reset,
    /// One complete, wire-validated VUI1 Submit frame.
    Submit(Vec<u8>),
}

/// What `ui_screen_info` reports for one caller token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct UiScreenSnapshot {
    pub width: u32,
    pub height: u32,
    pub generation: u32,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, Default)]
struct ScreenState {
    width: u32,
    height: u32,
    active: bool,
}

struct Inner {
    /// Runtime tokens whose Host API callbacks may use this mailbox.
    allowed: Vec<u64>,
    /// The one runtime that claimed the overlay with a valid non-empty Submit.
    owner: Option<u64>,
    generation: u32,
    screen: ScreenState,
    outbox: VecDeque<UiRequest>,
    pending_frames: usize,
    pending_bytes: usize,
    events: VecDeque<UiClientEvent>,
    quarantined: bool,
    next_event_frame: i64,
}

impl Inner {
    fn new() -> Self {
        Self {
            allowed: Vec::new(),
            owner: None,
            generation: 0,
            screen: ScreenState::default(),
            outbox: VecDeque::new(),
            pending_frames: 0,
            pending_bytes: 0,
            events: VecDeque::new(),
            quarantined: false,
            next_event_frame: 0,
        }
    }

    fn is_allowed(&self, token: u64) -> bool {
        token != 0 && self.allowed.contains(&token)
    }

    fn bump_generation(&mut self) -> u32 {
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        self.generation
    }

    fn clear_pending(&mut self) {
        self.outbox.clear();
        self.pending_frames = 0;
        self.pending_bytes = 0;
    }

    /// Quarantines the UI once: bumps generation, drops pending requests and
    /// events, logs once at `oreo_ext_ui`. Returns false when already
    /// quarantined (no second log, no second generation bump).
    fn quarantine(&mut self, reason: &str) -> bool {
        if self.quarantined {
            return false;
        }
        self.quarantined = true;
        self.clear_pending();
        self.events.clear();
        self.bump_generation();
        log::error!(target: "oreo_ext_ui", "quarantine: {reason}");
        true
    }
}

/// The bounded extension UI mailbox (see module docs).
pub struct ExtUiMailbox {
    inner: Mutex<Inner>,
}

impl Default for ExtUiMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtUiMailbox {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // No code under this lock panics by design; recover a poisoned guard
        // rather than turning a prior fault into a second panic.
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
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

    /// Forgets a runtime token whose initialization failed. If it was the
    /// owner, its pending work is dropped and any other registered runtime
    /// may claim the UI again.
    pub fn unregister_runtime(&self, token: u64) {
        let mut inner = self.lock();
        inner.allowed.retain(|allowed| *allowed != token);
        if inner.owner == Some(token) {
            inner.owner = None;
            inner.clear_pending();
            inner.events.clear();
            // A quarantined UI whose owner is gone can never be reset; clear
            // the quarantine so a newly loaded runtime can claim it.
            inner.quarantined = false;
        }
    }

    /// `ui_submit(ctx, frame, len)`: validates one VUI1 Submit frame and
    /// queues a copy. The managed buffer is never retained. Returns a
    /// non-negative [`UI_STATUS_*`].
    pub fn ui_submit(&self, token: u64, payload: &[u8]) -> i32 {
        let mut inner = self.lock();
        if !inner.is_allowed(token) {
            return UI_STATUS_REFUSED;
        }
        if inner.quarantined {
            return UI_STATUS_DISABLED;
        }
        if inner.owner.is_some_and(|owner| owner != token) {
            return UI_STATUS_REFUSED;
        }
        if payload.len() > UI_MAX_SUBMIT_FRAME_BYTES {
            return UI_STATUS_LIMIT;
        }
        let frame = match decode_submit_frame(payload) {
            Ok(frame) => frame,
            Err(UiWireError::UnsupportedVersion(_)) => return UI_STATUS_VERSION_MISMATCH,
            Err(UiWireError::FrameTooLarge(_)) => return UI_STATUS_LIMIT,
            Err(_) => return UI_STATUS_INVALID_ARGUMENT,
        };
        if frame.ops.is_empty() {
            // A well-formed empty synchronization is a no-op and does not
            // claim ownership of the overlay.
            return UI_STATUS_OK;
        }
        if inner.owner.is_none() {
            inner.owner = Some(token);
        }
        let next_bytes = inner.pending_bytes.saturating_add(payload.len());
        if inner.pending_frames >= EXT_UI_MAX_PENDING_FRAMES
            || next_bytes > EXT_UI_MAX_PENDING_BYTES
        {
            let reason = format!(
                "submit queue overflow: frames={} (+1), bytes={next_bytes} (limit {EXT_UI_MAX_PENDING_FRAMES} frames / {EXT_UI_MAX_PENDING_BYTES} bytes)",
                inner.pending_frames
            );
            let _ = inner.quarantine(&reason);
            return UI_STATUS_LIMIT;
        }
        inner
            .outbox
            .push_back(UiRequest::Submit(payload.to_vec()));
        inner.pending_frames += 1;
        inner.pending_bytes = next_bytes;
        UI_STATUS_OK
    }

    /// `ui_poll_input(ctx, out, cap)`: returns `required = 20 + 32*n` bytes
    /// for up to 64 queued events (0 when empty), or `-status` on error. If
    /// `out == NULL` or `cap < required`, copies and dequeues nothing. A
    /// successful call copies one VUI1 Events frame and dequeues exactly
    /// those events.
    ///
    /// Owner rules: a registered, unquarantined runtime may poll before any
    /// owner is claimed (the C# `ExtensionUi.Pump` polls first on a fresh
    /// active host); with no owner there can be no events, so it returns 0
    /// without claiming ownership. Once an owner exists, only that owner's
    /// token polls; any other registered token gets `-Refused`.
    ///
    /// # Safety
    /// When `out` is non-null and `cap >= required`, `out` must point to at
    /// least `required` writable bytes for the duration of this call.
    pub unsafe fn ui_poll_input(&self, token: u64, out: *mut u8, cap: u32) -> i32 {
        let mut inner = self.lock();
        if !inner.is_allowed(token) {
            return -UI_STATUS_REFUSED;
        }
        if inner.quarantined {
            return -UI_STATUS_DISABLED;
        }
        match inner.owner {
            // No owner yet: no event can have been queued (push_event needs
            // an owner), and a fresh Pump must be able to poll before its
            // first Submit claims ownership.
            None => return 0,
            Some(owner) if owner != token => return -UI_STATUS_REFUSED,
            Some(_) => {}
        }
        let count = inner.events.len().min(EXT_UI_POLL_BATCH_EVENTS);
        if count == 0 {
            return 0;
        }
        let required = UI_FRAME_HEADER_SIZE + count * UI_EVENT_RECORD_SIZE;
        if out.is_null() || (cap as usize) < required {
            return required as i32;
        }
        let batch: Vec<UiClientEvent> = inner.events.iter().take(count).copied().collect();
        let frame_number = inner.next_event_frame;
        let Ok(bytes) = encode_events_frame(frame_number, &batch) else {
            return -UI_STATUS_INVALID_ARGUMENT;
        };
        if bytes.len() != required {
            return -UI_STATUS_INVALID_ARGUMENT;
        }
        // SAFETY: checked above: `out` is non-null and `cap >= required`, so
        // the caller guarantees `required` writable bytes at `out` for this
        // synchronous call; `bytes` owns exactly `required` initialized bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, required);
        }
        for _ in 0..count {
            inner.events.pop_front();
        }
        inner.next_event_frame = inner.next_event_frame.wrapping_add(1);
        required as i32
    }

    /// `ui_reset(ctx)`: owner only. Drops pending submits and queued events,
    /// clears quarantine and queues a Reset for the next render boundary.
    pub fn ui_reset(&self, token: u64) -> i32 {
        let mut inner = self.lock();
        if !inner.is_allowed(token) || inner.owner != Some(token) {
            return UI_STATUS_REFUSED;
        }
        inner.clear_pending();
        inner.events.clear();
        inner.quarantined = false;
        inner.outbox.push_back(UiRequest::Reset);
        inner.pending_frames = 1;
        UI_STATUS_OK
    }

    /// `ui_screen_info(ctx, out)`: the caller token's view of the screen.
    /// Non-owners (and everyone before any owner is claimed) see the surface
    /// as active only when it is active and unowned; a non-owner never sees
    /// `active`. Inactive always reports `width = height = 0` and the current
    /// generation. Unknown tokens yield `Err(UI_STATUS_REFUSED)`.
    pub fn ui_screen_info(&self, token: u64) -> Result<UiScreenSnapshot, i32> {
        let inner = self.lock();
        if !inner.is_allowed(token) {
            return Err(UI_STATUS_REFUSED);
        }
        let generation = inner.generation;
        let active = inner.screen.active && (inner.owner.is_none() || inner.owner == Some(token));
        if active {
            Ok(UiScreenSnapshot {
                width: inner.screen.width,
                height: inner.screen.height,
                generation,
                active: true,
            })
        } else {
            Ok(UiScreenSnapshot {
                width: 0,
                height: 0,
                generation,
                active: false,
            })
        }
    }

    /// Current app-owned generation (never 0 once bumped).
    pub fn generation(&self) -> u32 {
        self.lock().generation
    }

    /// Increments and returns the generation (used for activation, viewport
    /// or owner change, reset, quarantine and teardown).
    pub fn bump_generation(&self) -> u32 {
        self.lock().bump_generation()
    }

    /// The current UI owner token, if a runtime has claimed the overlay.
    pub fn owner(&self) -> Option<u64> {
        self.lock().owner
    }

    pub fn is_quarantined(&self) -> bool {
        self.lock().quarantined
    }

    pub fn pending_requests(&self) -> usize {
        self.lock().outbox.len()
    }

    pub fn pending_events(&self) -> usize {
        self.lock().events.len()
    }

    /// Publishes the active surface (match frame pixels and generation).
    /// `active = false` clears owner, pending requests, queued events and
    /// quarantine (match teardown / pause / menu) and records the inactive
    /// zero-sized surface with `generation`.
    pub fn set_screen(&self, width: u32, height: u32, active: bool, generation: u32) {
        let mut inner = self.lock();
        inner.generation = generation;
        if active {
            inner.screen = ScreenState {
                width,
                height,
                active: true,
            };
        } else {
            inner.screen = ScreenState::default();
            inner.owner = None;
            inner.clear_pending();
            inner.events.clear();
            inner.quarantined = false;
        }
    }

    /// Drops pending requests and queued events without changing owner,
    /// quarantine or generation (used when the viewport changes under an
    /// active overlay before its owner is told to rebuild).
    pub fn discard_queued(&self) {
        let mut inner = self.lock();
        inner.clear_pending();
        inner.events.clear();
    }

    /// Moves all pending app-bound requests out of the mailbox (lock released
    /// before the caller touches any `Gui`). Only the current owner's queue
    /// is returned.
    pub fn take_requests(&self, owner: u64) -> Vec<UiRequest> {
        let mut inner = self.lock();
        if inner.owner != Some(owner) {
            return Vec::new();
        }
        let mut requests = Vec::with_capacity(inner.outbox.len());
        while let Some(request) = inner.outbox.pop_front() {
            requests.push(request);
        }
        inner.pending_frames = 0;
        inner.pending_bytes = 0;
        requests
    }

    /// Appends one ordered event for the owner. Returns false (and drops the
    /// event) when the caller is not the owner, the UI is quarantined, or the
    /// event queue is full — the overflow quarantines the UI, bumps the
    /// generation and logs once.
    pub fn push_event(&self, owner: u64, event: UiClientEvent) -> bool {
        let mut inner = self.lock();
        if inner.quarantined || inner.owner != Some(owner) {
            return false;
        }
        if inner.events.len() >= EXT_UI_MAX_QUEUED_EVENTS {
            let reason = format!(
                "event queue overflow: {} events queued (limit {EXT_UI_MAX_QUEUED_EVENTS})",
                inner.events.len()
            );
            let _ = inner.quarantine(&reason);
            return false;
        }
        inner.events.push_back(event);
        true
    }

    /// Quarantines the UI after an app-side apply failure or overflow: bumps
    /// the generation, drops pending requests/events and logs once at
    /// `oreo_ext_ui`. Idempotent until the owner resets.
    pub fn quarantine(&self, reason: &str) {
        let mut inner = self.lock();
        let _ = inner.quarantine(reason);
    }
}

/// The process-wide mailbox shared by `sim::ext_native` callbacks, the
/// client's extension UI host and the C# SDK's Host API calls.
pub fn mailbox() -> &'static ExtUiMailbox {
    static MAILBOX: OnceLock<ExtUiMailbox> = OnceLock::new();
    MAILBOX.get_or_init(ExtUiMailbox::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::ext_ui_wire::{
        UI_EVENT_CLICK, UI_EVENT_FOCUS_CHANGED, UI_EVENT_HOVER, decode_events_frame,
    };

    const TOGGLED: &[u8] = include_bytes!("../../../artifacts/ui-headless/ui-headless-submit-toggled.vui");

    fn valid_frame() -> Vec<u8> {
        TOGGLED.to_vec()
    }

    fn large_valid_frame() -> Vec<u8> {
        // 20 header + 2 tag + 4 serial + 2 prop + 4 length + payload = 32 + payload.
        let payload = vec![b'a'; UI_MAX_SUBMIT_FRAME_BYTES - 32];
        let mut b = Vec::with_capacity(UI_MAX_SUBMIT_FRAME_BYTES);
        b.extend_from_slice(b"VUI1");
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1i64.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&3u16.to_le_bytes());
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&11u16.to_le_bytes());
        b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        b.extend_from_slice(&payload);
        assert_eq!(b.len(), UI_MAX_SUBMIT_FRAME_BYTES);
        b
    }

    fn wrong_version_frame() -> Vec<u8> {
        let mut frame = valid_frame();
        frame[4..6].copy_from_slice(&2u16.to_le_bytes());
        frame
    }

    /// Test helper for the unsafe poll entry: every caller passes either a
    /// null pointer with zero capacity or a writable buffer of `cap` bytes.
    fn poll(mb: &ExtUiMailbox, token: u64, out: *mut u8, cap: u32) -> i32 {
        // SAFETY: test callers pass a null pointer with cap 0 for size queries
        // or a live Vec buffer whose length equals `cap` for real copies.
        unsafe { mb.ui_poll_input(token, out, cap) }
    }

    fn setup() -> ExtUiMailbox {
        ExtUiMailbox::new()
    }

    #[test]
    fn rejects_bad_tokens_malformed_and_oversized_frames_without_claiming_owner() {
        let mb = setup();
        let valid = valid_frame();
        assert_eq!(mb.ui_submit(0, &valid), UI_STATUS_REFUSED);
        assert_eq!(mb.ui_submit(7, &valid), UI_STATUS_REFUSED);
        mb.register_runtime(7);
        mb.register_runtime(7);
        mb.register_runtime(8);
        assert_eq!(mb.ui_submit(7, &[]), UI_STATUS_INVALID_ARGUMENT);
        assert_eq!(mb.ui_submit(7, &[0xFF; 7]), UI_STATUS_INVALID_ARGUMENT);
        assert_eq!(mb.ui_submit(7, &wrong_version_frame()), UI_STATUS_VERSION_MISMATCH);
        // A valid empty Submit is a no-op and does not claim ownership.
        let mut empty = valid.clone();
        empty[16..20].copy_from_slice(&0u32.to_le_bytes());
        empty.truncate(20);
        assert_eq!(mb.ui_submit(7, &empty), UI_STATUS_OK);
        assert_eq!(mb.owner(), None);
        let oversized = vec![0u8; UI_MAX_SUBMIT_FRAME_BYTES + 1];
        assert_eq!(mb.ui_submit(7, &oversized), UI_STATUS_LIMIT);
        assert_eq!(mb.owner(), None);
        assert_eq!(mb.pending_requests(), 0);
        assert_eq!(mb.generation(), 0);
        assert!(!mb.is_quarantined());
        // A valid frame claims the owner and queues exactly one request.
        assert_eq!(mb.ui_submit(7, &valid), UI_STATUS_OK);
        assert_eq!(mb.owner(), Some(7));
        assert_eq!(mb.pending_requests(), 1);
        let requests = mb.take_requests(7);
        assert_eq!(requests, vec![UiRequest::Submit(valid.clone())]);
        assert_eq!(mb.pending_requests(), 0);
        // Non-owner can neither submit, poll, reset nor see the active surface.
        assert_eq!(mb.ui_submit(8, &valid), UI_STATUS_REFUSED);
        assert_eq!(mb.ui_reset(8), UI_STATUS_REFUSED);
        assert_eq!(poll(&mb, 8, std::ptr::null_mut(), 0), -UI_STATUS_REFUSED);
        mb.set_screen(240, 120, true, 1);
        let owner_info = mb.ui_screen_info(7).unwrap();
        assert_eq!(
            owner_info,
            UiScreenSnapshot { width: 240, height: 120, generation: 1, active: true }
        );
        let other_info = mb.ui_screen_info(8).unwrap();
        assert_eq!(other_info, UiScreenSnapshot { width: 0, height: 0, generation: 1, active: false });
        assert_eq!(mb.ui_screen_info(99), Err(UI_STATUS_REFUSED));
    }

    #[test]
    fn screen_info_and_owner_claim_rules() {
        let mb = setup();
        mb.register_runtime(1);
        mb.register_runtime(2);
        // Inactive surface before any publish.
        assert_eq!(
            mb.ui_screen_info(1).unwrap(),
            UiScreenSnapshot::default()
        );
        // Fresh allowed tokens can poll before any owner is claimed (Pump
        // polls before its first Submit); an empty poll is 0, not Refused.
        assert_eq!(poll(&mb, 1, std::ptr::null_mut(), 0), 0);
        assert_eq!(poll(&mb, 2, std::ptr::null_mut(), 0), 0);
        // Active, unowned: both registered runtimes may see it and race to claim.
        mb.set_screen(640, 480, true, 3);
        assert!(mb.ui_screen_info(1).unwrap().active);
        assert!(mb.ui_screen_info(2).unwrap().active);
        assert_eq!(mb.ui_screen_info(1).unwrap().width, 640);
        assert_eq!(mb.ui_submit(1, &valid_frame()), UI_STATUS_OK);
        assert_eq!(mb.owner(), Some(1));
        // The owner token polls (empty) while the other registered token is
        // refused only now that an owner exists.
        assert_eq!(poll(&mb, 1, std::ptr::null_mut(), 0), 0);
        assert_eq!(poll(&mb, 2, std::ptr::null_mut(), 0), -UI_STATUS_REFUSED);
        assert!(mb.ui_screen_info(1).unwrap().active);
        assert!(!mb.ui_screen_info(2).unwrap().active);
        assert_eq!(mb.ui_screen_info(2).unwrap().generation, 3);
        // Deactivation clears owner and queues; a new runtime can claim next.
        mb.set_screen(0, 0, false, 4);
        assert_eq!(mb.owner(), None);
        assert_eq!(mb.pending_requests(), 0);
        // Deactivation drops ownership: both registered tokens poll empty again.
        assert_eq!(poll(&mb, 1, std::ptr::null_mut(), 0), 0);
        assert_eq!(poll(&mb, 2, std::ptr::null_mut(), 0), 0);
        assert_eq!(mb.ui_screen_info(1).unwrap(), UiScreenSnapshot { width: 0, height: 0, generation: 4, active: false });
        mb.set_screen(800, 600, true, 5);
        assert!(mb.ui_screen_info(2).unwrap().active);
        assert_eq!(mb.ui_submit(2, &valid_frame()), UI_STATUS_OK);
        assert_eq!(mb.owner(), Some(2));
    }

    #[test]
    fn pending_frame_limit_quarantines_and_owner_reset_recovers() {
        let mb = setup();
        mb.register_runtime(7);
        mb.register_runtime(8);
        mb.set_screen(240, 120, true, 1);
        let frame = valid_frame();
        for _ in 0..EXT_UI_MAX_PENDING_FRAMES {
            assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_OK);
        }
        assert_eq!(mb.pending_requests(), EXT_UI_MAX_PENDING_FRAMES);
        // The 257th frame overflows: Limit, quarantine, generation bump, queue cleared.
        assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_LIMIT);
        assert_eq!(mb.pending_requests(), 0);
        assert!(mb.is_quarantined());
        assert_eq!(mb.generation(), 2);
        // Subsequent submissions are refused as Disabled until reset.
        assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_DISABLED);
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), -UI_STATUS_DISABLED);
        // Owner reset clears quarantine and queues one Reset marker.
        assert_eq!(mb.ui_reset(8), UI_STATUS_REFUSED);
        assert_eq!(mb.ui_reset(7), UI_STATUS_OK);
        assert!(!mb.is_quarantined());
        assert_eq!(mb.take_requests(7), vec![UiRequest::Reset]);
        assert_eq!(mb.pending_requests(), 0);
        // The app boundary bumps the generation when it processes Reset; then
        // fresh frames are accepted again.
        let generation = mb.bump_generation();
        mb.set_screen(240, 120, true, generation);
        assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_OK);
        assert_eq!(mb.pending_requests(), 1);
        // Draining frees the budget.
        assert_eq!(mb.take_requests(7).len(), 1);
        for _ in 0..EXT_UI_MAX_PENDING_FRAMES {
            assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_OK);
        }
    }

    #[test]
    fn pending_byte_budget_is_bounded_at_four_mebibytes() {
        let mb = setup();
        mb.register_runtime(7);
        mb.set_screen(240, 120, true, 1);
        let frame = large_valid_frame();
        let per_frame = frame.len();
        let affordable = EXT_UI_MAX_PENDING_BYTES / per_frame;
        assert_eq!(affordable, 64);
        for i in 0..affordable {
            assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_OK, "frame {i}");
        }
        assert_eq!(mb.ui_submit(7, &frame), UI_STATUS_LIMIT);
        assert!(mb.is_quarantined());
        assert_eq!(mb.pending_requests(), 0);
        assert_eq!(mb.generation(), 2);
        assert_eq!(mb.ui_reset(7), UI_STATUS_OK);
        assert_eq!(mb.take_requests(7).len(), 1);
    }

    #[test]
    fn reset_clears_pending_submits_and_events_but_keeps_owner() {
        let mb = setup();
        mb.register_runtime(7);
        mb.set_screen(240, 120, true, 1);
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_OK);
        assert!(mb.push_event(7, UiClientEvent::hover(3, 1)));
        assert!(mb.push_event(7, UiClientEvent::click(3)));
        assert_eq!(mb.pending_events(), 2);
        assert_eq!(mb.ui_reset(7), UI_STATUS_OK);
        assert_eq!(mb.owner(), Some(7));
        assert_eq!(mb.pending_events(), 0);
        // Reset does not bump the generation inside the mailbox: the managed
        // Pump waits for the app boundary to process Reset and bump it.
        assert_eq!(mb.generation(), 1);
        assert_eq!(mb.ui_screen_info(7).unwrap().generation, 1);
        assert_eq!(mb.pending_requests(), 1, "only the Reset marker remains");
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), 0);
        assert!(mb.take_requests(7).contains(&UiRequest::Reset));
        assert_eq!(mb.take_requests(7), Vec::new());
        // App boundary: process Reset -> clear overlay, bump generation,
        // publish the new generation; the refreshed Pump now sees it.
        let generation = mb.bump_generation();
        assert_eq!(generation, 2);
        mb.set_screen(240, 120, true, generation);
        assert_eq!(mb.ui_screen_info(7).unwrap().generation, 2);
        // A submit after Reset is ordered after the Reset marker.
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_OK);
        let requests = mb.take_requests(7);
        assert_eq!(requests.len(), 1);
        assert!(matches!(requests[0], UiRequest::Submit(_)));
        assert!(mb.ui_reset(7) == UI_STATUS_OK);
        let requests = mb.take_requests(7);
        assert_eq!(requests, vec![UiRequest::Reset]);
    }

    #[test]
    fn poll_input_two_call_contract_batches_and_orders_events() {
        let mb = setup();
        mb.register_runtime(7);
        mb.register_runtime(8);
        mb.set_screen(240, 120, true, 1);
        // Fresh active host, no owner yet: every registered runtime (the C#
        // ExtensionUi.Pump polls before its first Submit) gets an empty poll
        // of 0, not Refused, and polling does not claim ownership.
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), 0);
        assert_eq!(poll(&mb, 8, std::ptr::null_mut(), 0), 0);
        assert_eq!(mb.owner(), None);
        // Unknown/unregistered tokens are still refused.
        assert_eq!(poll(&mb, 9, std::ptr::null_mut(), 0), -UI_STATUS_REFUSED);
        assert_eq!(poll(&mb, 0, std::ptr::null_mut(), 0), -UI_STATUS_REFUSED);
        // Without an owner no event can be queued.
        assert!(!mb.push_event(0, UiClientEvent::click(3)));
        assert!(!mb.push_event(7, UiClientEvent::click(3)));
        // Claim ownership first.
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_OK);
        let _ = mb.take_requests(7);
        // Once owned, the owner polls (empty) and another runtime is refused.
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), 0);
        assert_eq!(poll(&mb, 8, std::ptr::null_mut(), 0), -UI_STATUS_REFUSED);
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), 0);
        let events: Vec<UiClientEvent> = (0..70)
            .map(|i| match i % 3 {
                0 => UiClientEvent::hover(1 + i, 1),
                1 => UiClientEvent::focus_changed(Some(2 + i)),
                _ => UiClientEvent::click(3 + i),
            })
            .collect();
        for event in &events {
            assert!(mb.push_event(7, *event));
        }
        assert_eq!(mb.pending_events(), 70);
        // Query required: 20 + 32 * 64 for the capped first batch.
        let first_required = (UI_FRAME_HEADER_SIZE + 64 * UI_EVENT_RECORD_SIZE) as i32;
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), first_required);
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), u32::MAX), first_required);
        assert_eq!(mb.pending_events(), 70);
        // Short buffer copies nothing and dequeues nothing.
        let mut too_small = [0xAAu8; 16];
        assert_eq!(
            poll(&mb, 7, too_small.as_mut_ptr(), too_small.len() as u32),
            first_required
        );
        assert!(too_small.iter().all(|b| *b == 0xAA));
        assert_eq!(mb.pending_events(), 70);
        // Exact-size buffer copies one Events frame and dequeues 64 events.
        let mut first = vec![0u8; first_required as usize];
        assert_eq!(
            poll(&mb, 7, first.as_mut_ptr(), first.len() as u32),
            first_required
        );
        assert_eq!(mb.pending_events(), 6);
        let (frame_no, decoded) = decode_events_frame(&first).expect("poll output is a valid Events frame");
        assert_eq!(frame_no, 0);
        assert_eq!(decoded, events[..64]);
        // Remaining six come back in the next batch with the next frame number.
        let second_required = (UI_FRAME_HEADER_SIZE + 6 * UI_EVENT_RECORD_SIZE) as i32;
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), second_required);
        let mut second = vec![0u8; second_required as usize];
        assert_eq!(
            poll(&mb, 7, second.as_mut_ptr(), second.len() as u32),
            second_required
        );
        let (frame_no, rest) = decode_events_frame(&second).unwrap();
        assert_eq!(frame_no, 1);
        assert_eq!(rest, events[64..]);
        assert_eq!(mb.pending_events(), 0);
        assert_eq!(poll(&mb, 7, std::ptr::null_mut(), 0), 0);
    }

    #[test]
    fn event_queue_overflow_quarantines_once_and_drops_events() {
        let mb = setup();
        mb.register_runtime(7);
        mb.set_screen(240, 120, true, 1);
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_OK);
        let _ = mb.take_requests(7);
        for i in 0..EXT_UI_MAX_QUEUED_EVENTS {
            assert!(mb.push_event(7, UiClientEvent::hover(1, (i % 2) as i32)), "event {i}");
        }
        assert_eq!(mb.pending_events(), EXT_UI_MAX_QUEUED_EVENTS);
        assert!(!mb.push_event(7, UiClientEvent::click(1)));
        assert!(mb.is_quarantined());
        assert_eq!(mb.pending_events(), 0);
        assert_eq!(mb.generation(), 2);
        assert!(!mb.push_event(7, UiClientEvent::click(1)));
        assert_eq!(mb.generation(), 2);
        assert_eq!(mb.ui_reset(7), UI_STATUS_OK);
        assert!(!mb.is_quarantined());
        assert_eq!(mb.take_requests(7), vec![UiRequest::Reset]);
        assert!(mb.push_event(7, UiClientEvent::hover(1, 1)));
        assert_eq!(mb.pending_events(), 1);
    }

    #[test]
    fn discard_queued_and_viewport_change_drop_work_without_bumping_generation() {
        let mb = setup();
        mb.register_runtime(7);
        mb.set_screen(240, 120, true, 1);
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_OK);
        assert!(mb.push_event(7, UiClientEvent::hover(3, 1)));
        let generation = mb.bump_generation();
        assert_eq!(generation, 2);
        mb.discard_queued();
        assert_eq!(mb.owner(), Some(7));
        assert_eq!(mb.generation(), 2);
        assert_eq!(mb.pending_requests(), 0);
        assert_eq!(mb.pending_events(), 0);
        assert!(mb.take_requests(7).is_empty());
        // Quarantine and unregister.
        mb.quarantine("test quarantine");
        assert!(mb.is_quarantined());
        assert_eq!(mb.generation(), 3);
        assert_eq!(mb.ui_screen_info(7).unwrap().generation, 3);
        assert!(mb.ui_screen_info(7).unwrap().active);
        mb.unregister_runtime(7);
        assert_eq!(mb.owner(), None);
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_REFUSED);
        // Re-register after failed init is possible for a fresh token.
        mb.register_runtime(8);
        assert_eq!(mb.ui_submit(8, &valid_frame()), UI_STATUS_OK);
        assert_eq!(mb.owner(), Some(8));
    }

    #[test]
    fn encoded_event_kinds_match_bridge_contract() {
        let mb = setup();
        mb.register_runtime(7);
        mb.set_screen(100, 80, true, 1);
        assert_eq!(mb.ui_submit(7, &valid_frame()), UI_STATUS_OK);
        let _ = mb.take_requests(7);
        assert!(mb.push_event(7, UiClientEvent::hover(3, 1)));
        assert!(mb.push_event(7, UiClientEvent::focus_changed(Some(3))));
        assert!(mb.push_event(7, UiClientEvent::click(3)));
        assert!(mb.push_event(7, UiClientEvent::focus_changed(None)));
        let required = (UI_FRAME_HEADER_SIZE + 4 * UI_EVENT_RECORD_SIZE) as i32;
        let mut buf = vec![0u8; required as usize];
        assert_eq!(poll(&mb, 7, buf.as_mut_ptr(), buf.len() as u32), required);
        let (_, decoded) = decode_events_frame(&buf).unwrap();
        assert_eq!(decoded[0].kind, UI_EVENT_HOVER);
        assert_eq!(decoded[0].value, 1);
        assert_eq!(decoded[1].kind, UI_EVENT_FOCUS_CHANGED);
        assert_eq!(decoded[1].value, 1);
        assert_eq!(decoded[2].kind, UI_EVENT_CLICK);
        assert_eq!(decoded[2].id, -1);
        assert_eq!(decoded[2].value, -1);
        assert_eq!(decoded[3].kind, UI_EVENT_FOCUS_CHANGED);
        assert_eq!(decoded[3].reference, 0);
        assert_eq!(decoded[3].value, 0);
        assert_eq!(decoded[0].reference, 0x0005_0000_0000_0003);
        assert_eq!(decoded[1].reference, 0x0005_0000_0000_0003);
        assert_eq!(decoded[2].reference, 0x0005_0000_0000_0003);
        assert_eq!(decoded[3].reference, 0);
    }
}

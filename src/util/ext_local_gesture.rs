//! C6: generic local pointer gesture routing for managed extensions.
//!
//! This module is the bounded, input-only state machine behind the append-only
//! `LocalGesture*` callbacks at the tail of `OreoHostApi` (ABI 1.0, 192 -> 232
//! bytes, capability bit 4). It never reads or writes the simulation, its
//! hash, saves, replays or the network, and it never touches the renderer or
//! `Gui`.
//!
//! ## Observer mode by default
//!
//! A managed runtime subscribes through `LocalGestureSubscribe` and receives
//! copies of the engine's already-resolved frame-pixel pointer stream:
//! `Down`, `Move`, `Up` and terminal `Cancel`, each carrying a button
//! (left/right/middle), optional modifiers, coordinates, local monotonic
//! timestamp, simulation frame, pointer ID and the subscription token. The
//! stock input path still receives every observed event unchanged: observing
//! never consumes, delays or reorders a click, selection, band box, camera
//! pan, right-click order or chat/menu interaction.
//!
//! ## Explicit capture after observation
//!
//! After observing an active gesture (a button is down and the subscriber saw
//! its `Down`) the extension may call `LocalGestureTryCapture(token)`. Capture
//! atomically:
//!
//! * binds the gesture's pointer/button to that subscription and marks the
//!   stock pointer path suppressed from then until every held button is up;
//!   the app-side `app::local_gesture` pump cancels any pending stock gesture
//!   (band box, placement/targeting mode, minimap drag, chrome/overlay press,
//!   WASM module capture) through the existing cancel owners;
//! * routes every following pointer event only to the capturing subscription:
//!   observers never see the captured moves/releases, and stock never receives
//!   the captured release/click;
//! * terminates every other subscriber's in-flight observed gesture with a
//!   terminal `Cancel`, so no observer is left with a dangling `Down`.
//!
//! The captured button's `Up` or any `Cancel` is delivered to the capturer and
//! then ends capture automatically. `LocalGestureRelease(token)` may end it
//! early; the remainder of the held gesture stays suppressed from stock and is
//! never delivered to observers (they already received `Cancel`), until every
//! held button is released. Calling `TryCapture` while no observed gesture is
//! active is refused (`NotFound`); another subscription's capture is refused
//! (`Refused`).
//!
//! ## Bounded FIFO and coalescing
//!
//! Each subscription owns a fixed-capacity FIFO (`MAX_QUEUE_EVENTS` = 128
//! events). Events are appended in arrival order and drained from the front by
//! `LocalGesturePoll`. `Down`, `Up` and `Cancel` are never coalesced. When a
//! queue is full:
//!
//! * an incoming `Move` whose predecessor at the tail is a `Move` replaces that
//!   tail (the newest coordinates/timestamp win) so a move flood cannot evict
//!   an edge event; a `Move` behind a non-move tail is dropped and counted;
//! * an incoming `Down`/`Up`/synthetic `Cancel` evicts the oldest queued `Move`
//!   if one exists; only when the queue holds nothing but edge events does it
//!   evict the oldest edge. Terminal events are therefore always enqueued and
//!   never dropped, preserving `Down -> ... -> Up/Cancel` order among retained
//!   events.
//!
//! All calls are short, non-reentrant lock scopes. The engine invokes no
//! managed callback from here: the managed side polls on its own frame/hook
//! thread, matching `UiPollInput` / `LocalSelectionOutcomes`.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

// ---- Wire constants (schema class OreoLocalGesture) ------------------------
/// Event kind: a button went down.
pub const KIND_DOWN: u32 = 1;
/// Event kind: the pointer moved.
pub const KIND_MOVE: u32 = 2;
/// Event kind: a button came up.
pub const KIND_UP: u32 = 3;
/// Event kind: terminal cancellation of an in-flight gesture.
pub const KIND_CANCEL: u32 = 4;
/// Button: none (hover move, or a pointer-wide cancel with no held button).
pub const BUTTON_NONE: u32 = 0;
/// Button: left.
pub const BUTTON_LEFT: u32 = 1;
/// Button: right.
pub const BUTTON_RIGHT: u32 = 2;
/// Button: middle.
pub const BUTTON_MIDDLE: u32 = 3;
/// Modifier bit: Shift.
pub const MODIFIER_SHIFT: u32 = 1;
/// Modifier bit: Ctrl.
pub const MODIFIER_CTRL: u32 = 2;
/// Modifier bit: Alt.
pub const MODIFIER_ALT: u32 = 4;
/// Modifier bit: Super/Windows.
pub const MODIFIER_SUPER: u32 = 8;
/// The primary mouse pointer ID reported in `pointer_id`.
pub const POINTER_MOUSE: u32 = 1;
/// Maximum queued events per subscription.
pub const MAX_QUEUE_EVENTS: usize = 128;
/// Maximum simultaneously subscribed runtimes.
pub const MAX_SUBSCRIPTIONS: usize = 32;
/// Reserved subscribe flags value accepted by v1.
pub const SUBSCRIBE_FLAGS_V1: u32 = 0;

// ---- Host callback status codes (existing OreoStatus integers) -------------
pub const STATUS_OK: i32 = 0;
pub const STATUS_INVALID_ARGUMENT: i32 = 1;
pub const STATUS_NOT_FOUND: i32 = 2;
pub const STATUS_REFUSED: i32 = 4;
pub const STATUS_LIMIT: i32 = 6;

/// One raw pointer event as produced by the app input route, before per
/// subscription token stamping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RawGestureEvent {
    pub kind: u32,
    pub button: u32,
    pub modifiers: u32,
    pub pointer_id: u32,
    pub x: i32,
    pub y: i32,
    pub frame: u64,
    pub timestamp_us: u64,
}

impl RawGestureEvent {
    /// Primary mouse button helper; `button` is one of the `BUTTON_*` values.
    pub fn new(kind: u32, button: u32, modifiers: u32, x: i32, y: i32, frame: u64, timestamp_us: u64) -> Self {
        Self {
            kind,
            button,
            modifiers,
            pointer_id: POINTER_MOUSE,
            x,
            y,
            frame,
            timestamp_us,
        }
    }
}

/// One event stamped for a subscription (layout mirrors the 48-byte wire
/// struct `OreoLocalGestureEvent`; `ext_native` copies field by field).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocalGestureEvent {
    pub token: u64,
    pub timestamp_us: u64,
    pub frame: u64,
    pub x: i32,
    pub y: i32,
    pub kind: u32,
    pub button: u32,
    pub modifiers: u32,
    pub pointer_id: u32,
}

/// Outcome of publishing one raw pointer event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PublishOutcome {
    /// True when the stock pointer path must not see this event.
    pub consume: bool,
    /// Number of subscriptions that received the event.
    pub delivered: usize,
    /// True when this event was routed to the active capture owner.
    pub captured: bool,
}

impl PublishOutcome {
    fn ignored() -> Self {
        Self::default()
    }
}

/// Result of a capture attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureReceipt {
    pub status: i32,
    pub button: u32,
    pub pointer_id: u32,
}

impl CaptureReceipt {
    fn refused(status: i32) -> Self {
        Self {
            status,
            button: BUTTON_NONE,
            pointer_id: POINTER_MOUSE,
        }
    }

    pub fn succeeded(&self) -> bool {
        self.status == STATUS_OK
    }
}

/// Per-runtime service counters for diagnostics and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxSnapshot {
    pub subscriptions: usize,
    pub capture_token: u64,
    pub capture_button: u32,
    pub pressed_mask: u32,
    pub suppressed: bool,
    pub stock_cancel_pending: bool,
}

struct Subscription {
    /// Subscription/capture token handed to the extension (never zero).
    token: u64,
    /// Host table address (`ctx`) of the owning runtime.
    runtime_token: u64,
    queue: VecDeque<RawGestureEvent>,
    /// True between a delivered `Down` and the terminal `Up`/`Cancel`.
    gesture_active: bool,
    /// Diagnostics: events dropped/coalesced/evicted by the bounded queue.
    coalesced_moves: u64,
    dropped_moves: u64,
    evicted_edges: u64,
    delivered_events: u64,
}

impl Subscription {
    fn new(token: u64, runtime_token: u64) -> Self {
        Self {
            token,
            runtime_token,
            queue: VecDeque::new(),
            gesture_active: false,
            coalesced_moves: 0,
            dropped_moves: 0,
            evicted_edges: 0,
            delivered_events: 0,
        }
    }

    /// Append one event under the bounded-FIFO/coalescing rules.
    fn push(&mut self, raw: RawGestureEvent) {
        if self.queue.len() >= MAX_QUEUE_EVENTS {
            if raw.kind == KIND_MOVE {
                if self.queue.back().is_some_and(|tail| tail.kind == KIND_MOVE) {
                    if let Some(tail) = self.queue.back_mut() {
                        *tail = raw;
                    }
                    self.coalesced_moves += 1;
                } else {
                    self.dropped_moves += 1;
                }
                return;
            }
            // Edge event (Down/Up/Cancel): evict a queued Move first so the
            // terminal edge is never lost to a move flood.
            if let Some(index) = self.queue.iter().position(|event| event.kind == KIND_MOVE) {
                self.queue.remove(index);
            } else {
                self.queue.pop_front();
                self.evicted_edges += 1;
            }
        }
        self.queue.push_back(raw);
    }
}

struct Inner {
    registered: BTreeSet<u64>,
    subscriptions: Vec<Subscription>,
    next_token: u64,
    capture: Option<Capture>,
    /// Buttons currently held, bit 0 left, bit 1 right, bit 2 middle.
    pressed_mask: u32,
    /// Held buttons in press order (last = most recently pressed).
    pressed_order: Vec<u32>,
    /// True after a capture started until every held button is released or a
    /// cancel arrives: stock must not receive the remainder of the gesture.
    suppressed: bool,
    /// Set by a successful capture; consumed by the app pump to cancel any
    /// pending stock gesture exactly once.
    stock_cancel_pending: bool,
    /// Last raw event observed, used to stamp synthetic terminal Cancels.
    last_raw: RawGestureEvent,
}

#[derive(Clone, Copy, Debug)]
struct Capture {
    subscriber_token: u64,
    runtime_token: u64,
    button: u32,
    pointer_id: u32,
}

impl Inner {
    fn new() -> Self {
        Self {
            registered: BTreeSet::new(),
            subscriptions: Vec::new(),
            next_token: 1,
            capture: None,
            pressed_mask: 0,
            pressed_order: Vec::new(),
            suppressed: false,
            stock_cancel_pending: false,
            last_raw: RawGestureEvent {
                pointer_id: POINTER_MOUSE,
                ..RawGestureEvent::default()
            },
        }
    }

    fn sub_index_by_token(&self, token: u64) -> Option<usize> {
        if token == 0 {
            return None;
        }
        self.subscriptions.iter().position(|sub| sub.token == token)
    }

    fn sub_index_by_runtime(&self, runtime_token: u64) -> Option<usize> {
        if runtime_token == 0 {
            return None;
        }
        self.subscriptions
            .iter()
            .position(|sub| sub.runtime_token == runtime_token)
    }

    /// Synthetic terminal Cancel stamped from the last observed pointer state.
    fn cancel_event(&self, button: u32) -> RawGestureEvent {
        RawGestureEvent {
            kind: KIND_CANCEL,
            button,
            modifiers: self.last_raw.modifiers,
            pointer_id: if self.last_raw.pointer_id == 0 {
                POINTER_MOUSE
            } else {
                self.last_raw.pointer_id
            },
            x: self.last_raw.x,
            y: self.last_raw.y,
            frame: self.last_raw.frame,
            timestamp_us: monotonic_us().max(self.last_raw.timestamp_us),
        }
    }

    fn last_held_button(&self) -> u32 {
        self.pressed_order.last().copied().unwrap_or(BUTTON_NONE)
    }

    fn publish(&mut self, raw: RawGestureEvent) -> PublishOutcome {
        let kind = raw.kind;
        if !matches!(kind, KIND_DOWN | KIND_MOVE | KIND_UP) {
            return PublishOutcome::ignored();
        }
        if matches!(kind, KIND_DOWN | KIND_UP) && !matches!(raw.button, BUTTON_LEFT | BUTTON_RIGHT | BUTTON_MIDDLE) {
            return PublishOutcome::ignored();
        }
        let mut raw = raw;
        if raw.pointer_id == 0 {
            raw.pointer_id = POINTER_MOUSE;
        }
        // Track held buttons from the observed stream.
        match kind {
            KIND_DOWN => {
                if !self.pressed_order.contains(&raw.button) {
                    self.pressed_order.push(raw.button);
                }
                self.pressed_mask |= button_bit(raw.button);
            }
            KIND_UP => {
                self.pressed_order.retain(|&button| button != raw.button);
                self.pressed_mask &= !button_bit(raw.button);
            }
            _ => {}
        }
        if kind == KIND_MOVE {
            raw.button = self.last_held_button();
        }
        self.last_raw = raw;
        let suppressed_before = self.suppressed;

        if self.capture.is_some() {
            // Captured: only the capture owner receives the event; stock is
            // suppressed. The captured button's Up ends capture after delivery.
            let capture = self.capture.expect("checked above");
            let mut delivered = 0usize;
            if let Some(index) = self.sub_index_by_token(capture.subscriber_token) {
                let sub = &mut self.subscriptions[index];
                sub.push(raw);
                delivered = 1;
                let mut release_after = false;
                if kind == KIND_UP && raw.button == capture.button {
                    release_after = true;
                }
                if release_after {
                    sub.gesture_active = false;
                }
            }
            if kind == KIND_UP && raw.button == capture.button {
                self.capture = None;
                self.suppressed = self.pressed_mask != 0;
            }
            return PublishOutcome {
                consume: true,
                delivered,
                captured: true,
            };
        }

        // Observer mode. Award copies to every subscription whose gesture is
        // in flight; a fresh Down starts a gesture for every subscriber; a
        // hover move (no held buttons, not suppressed) reaches every
        // subscriber. While suppressed after an early Release, nothing is
        // delivered and nothing reaches stock until every button is up.
        let mut delivered = 0usize;
        let fresh_down = kind == KIND_DOWN;
        let hover_move = kind == KIND_MOVE && self.pressed_mask == 0 && !self.suppressed;
        for sub in &mut self.subscriptions {
            let recipient = if fresh_down {
                true
            } else if hover_move {
                true
            } else if self.suppressed {
                false
            } else {
                sub.gesture_active
            };
            if !recipient {
                continue;
            }
            sub.push(raw);
            delivered += 1;
            if fresh_down {
                sub.gesture_active = true;
            }
            if kind == KIND_UP && self.pressed_mask == 0 {
                sub.gesture_active = false;
            }
        }
        let consume = suppressed_before;
        if self.suppressed && self.pressed_mask == 0 && kind == KIND_UP {
            self.suppressed = false;
        }
        PublishOutcome {
            consume,
            delivered,
            captured: false,
        }
    }

    fn cancel_all(&mut self) {
        let capture = self.capture;
        let cancel = self.cancel_event(capture.map_or_else(|| self.last_held_button(), |c| c.button));
        for sub in &mut self.subscriptions {
            let captured_owner = capture.is_some_and(|c| c.subscriber_token == sub.token);
            if captured_owner || sub.gesture_active {
                sub.push(cancel);
                sub.gesture_active = false;
            }
        }
        self.capture = None;
        self.pressed_mask = 0;
        self.pressed_order.clear();
        self.suppressed = false;
        self.stock_cancel_pending = false;
    }
}

fn button_bit(button: u32) -> u32 {
    match button {
        BUTTON_LEFT => 1,
        BUTTON_RIGHT => 2,
        BUTTON_MIDDLE => 4,
        _ => 0,
    }
}

/// Monotonic process-local microsecond clock used for event timestamps and
/// terminal Cancels. Starts at the first gesture-service use; never wall time.
pub fn monotonic_us() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// Thread-safe bounded gesture service shared by the engine host callbacks and
/// the app input pump.
pub struct LocalGestureMailbox {
    inner: Mutex<Inner>,
}

impl Default for LocalGestureMailbox {
    fn default() -> Self {
        Self::new()
    }
}

/// The process-wide local gesture mailbox used by `sim::ext_native` and
/// `app::local_gesture`.
pub fn mailbox() -> &'static LocalGestureMailbox {
    static MAILBOX: OnceLock<LocalGestureMailbox> = OnceLock::new();
    MAILBOX.get_or_init(LocalGestureMailbox::new)
}

impl LocalGestureMailbox {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Register one runtime's opaque host-table token at load time.
    pub fn register_runtime(&self, runtime_token: u64) {
        if runtime_token != 0 {
            self.lock().registered.insert(runtime_token);
        }
    }

    /// Whether a runtime token may subscribe/capture/poll.
    pub fn is_registered(&self, runtime_token: u64) -> bool {
        runtime_token != 0 && self.lock().registered.contains(&runtime_token)
    }

    /// Drop a runtime on unload: removes its subscription(s), releases its
    /// capture (suppression of the held stock gesture remains until all
    /// buttons are up when other subscribers remain) and drops queued events.
    /// A pending stock-cancel request survives so the app still tears down a
    /// stock gesture that was cancelled by a capture taken just before unload.
    pub fn unregister_runtime(&self, runtime_token: u64) {
        if runtime_token == 0 {
            return;
        }
        let mut inner = self.lock();
        inner.registered.remove(&runtime_token);
        let before = inner.subscriptions.len();
        inner.subscriptions.retain(|sub| sub.runtime_token != runtime_token);
        if inner.subscriptions.len() == before {
            return;
        }
        let owned_capture = inner
            .capture
            .is_some_and(|capture| capture.runtime_token == runtime_token);
        if owned_capture {
            inner.capture = None;
        }
        if inner.subscriptions.is_empty() {
            inner.pressed_mask = 0;
            inner.pressed_order.clear();
            inner.suppressed = false;
            inner.capture = None;
        } else if owned_capture {
            // Observers already received their terminal Cancel when capture
            // started; keep stock suppressed until every held button is up.
            inner.suppressed = inner.pressed_mask != 0;
        }
    }

    /// `LocalGestureSubscribe(ctx, flags) -> token | -status`.
    ///
    /// Idempotent per runtime: a runtime that is already subscribed gets its
    /// existing token back (the call never creates a second queue). `flags`
    /// must be zero in v1.
    pub fn subscribe(&self, runtime_token: u64, flags: u32) -> Result<u64, i32> {
        if flags != SUBSCRIBE_FLAGS_V1 {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        let mut inner = self.lock();
        if runtime_token == 0 || !inner.registered.contains(&runtime_token) {
            return Err(STATUS_REFUSED);
        }
        if let Some(index) = inner.sub_index_by_runtime(runtime_token) {
            return Ok(inner.subscriptions[index].token);
        }
        if inner.subscriptions.len() >= MAX_SUBSCRIPTIONS {
            return Err(STATUS_LIMIT);
        }
        let token = inner.next_token;
        inner.next_token = inner.next_token.wrapping_add(1).max(1);
        inner.subscriptions.push(Subscription::new(token, runtime_token));
        Ok(token)
    }

    /// `LocalGestureUnsubscribe(ctx, token) -> status`.
    pub fn unsubscribe(&self, runtime_token: u64, token: u64) -> i32 {
        if token == 0 {
            return STATUS_INVALID_ARGUMENT;
        }
        let mut inner = self.lock();
        if runtime_token == 0 || !inner.registered.contains(&runtime_token) {
            return STATUS_REFUSED;
        }
        let Some(index) = inner.sub_index_by_token(token) else {
            return STATUS_NOT_FOUND;
        };
        if inner.subscriptions[index].runtime_token != runtime_token {
            return STATUS_REFUSED;
        }
        let owned_capture = inner
            .capture
            .is_some_and(|capture| capture.subscriber_token == token);
        inner.subscriptions.remove(index);
        if owned_capture {
            inner.capture = None;
        }
        if inner.subscriptions.is_empty() {
            inner.pressed_mask = 0;
            inner.pressed_order.clear();
            inner.suppressed = false;
            inner.capture = None;
            inner.stock_cancel_pending = false;
        } else if owned_capture {
            inner.suppressed = inner.pressed_mask != 0;
        }
        STATUS_OK
    }

    /// Publish one observed raw pointer event from the app input route.
    pub fn publish(&self, raw: RawGestureEvent) -> PublishOutcome {
        self.lock().publish(raw)
    }

    /// `LocalGestureTryCapture(ctx, token) -> status` with receipt details.
    pub fn try_capture(&self, runtime_token: u64, token: u64) -> CaptureReceipt {
        if token == 0 {
            return CaptureReceipt::refused(STATUS_INVALID_ARGUMENT);
        }
        let mut inner = self.lock();
        if runtime_token == 0 || !inner.registered.contains(&runtime_token) {
            return CaptureReceipt::refused(STATUS_REFUSED);
        }
        let Some(index) = inner.sub_index_by_token(token) else {
            return CaptureReceipt::refused(STATUS_REFUSED);
        };
        if inner.subscriptions[index].runtime_token != runtime_token {
            return CaptureReceipt::refused(STATUS_REFUSED);
        }
        if let Some(capture) = inner.capture {
            if capture.subscriber_token == token {
                return CaptureReceipt {
                    status: STATUS_OK,
                    button: capture.button,
                    pointer_id: capture.pointer_id,
                };
            }
            return CaptureReceipt::refused(STATUS_REFUSED);
        }
        if !inner.subscriptions[index].gesture_active {
            return CaptureReceipt::refused(STATUS_NOT_FOUND);
        }
        let Some(button) = inner.pressed_order.last().copied() else {
            return CaptureReceipt::refused(STATUS_NOT_FOUND);
        };
        let pointer_id = if inner.last_raw.pointer_id == 0 {
            POINTER_MOUSE
        } else {
            inner.last_raw.pointer_id
        };
        // Terminate every other in-flight observer gesture with a Cancel
        // before routing anything else to the capturer.
        let cancel = inner.cancel_event(button);
        for sub in &mut inner.subscriptions {
            if sub.token == token {
                continue;
            }
            if sub.gesture_active {
                sub.push(cancel);
                sub.gesture_active = false;
            }
        }
        inner.capture = Some(Capture {
            subscriber_token: token,
            runtime_token,
            button,
            pointer_id,
        });
        inner.suppressed = true;
        inner.stock_cancel_pending = true;
        CaptureReceipt {
            status: STATUS_OK,
            button,
            pointer_id,
        }
    }

    /// `LocalGestureRelease(ctx, token) -> status`.
    pub fn release(&self, runtime_token: u64, token: u64) -> i32 {
        if token == 0 {
            return STATUS_INVALID_ARGUMENT;
        }
        let mut inner = self.lock();
        if runtime_token == 0 || !inner.registered.contains(&runtime_token) {
            return STATUS_REFUSED;
        }
        let Some(index) = inner.sub_index_by_token(token) else {
            return STATUS_NOT_FOUND;
        };
        if inner.subscriptions[index].runtime_token != runtime_token {
            return STATUS_REFUSED;
        }
        match inner.capture {
            Some(capture) if capture.subscriber_token == token => {
                inner.capture = None;
                // Observers were terminated when capture began and stock was
                // (or will be) cancelled: swallow the held remainder until
                // every button is up. The former capturer's observed gesture
                // is over; a new Down starts a fresh one.
                if let Some(sub) = inner.subscriptions.get_mut(index) {
                    sub.gesture_active = false;
                }
                inner.suppressed = inner.pressed_mask != 0;
                STATUS_OK
            }
            Some(_) => STATUS_REFUSED,
            None => STATUS_OK,
        }
    }

    /// Drain up to `max_events` FIFO events for `token`; returns them stamped
    /// with that subscription token. `max_events == 0` dequeues nothing.
    pub fn poll(&self, runtime_token: u64, token: u64, max_events: usize) -> Result<Vec<LocalGestureEvent>, i32> {
        if token == 0 {
            return Err(STATUS_INVALID_ARGUMENT);
        }
        if max_events > MAX_QUEUE_EVENTS {
            return Err(STATUS_LIMIT);
        }
        let mut inner = self.lock();
        if runtime_token == 0 || !inner.registered.contains(&runtime_token) {
            return Err(STATUS_REFUSED);
        }
        let Some(index) = inner.sub_index_by_token(token) else {
            return Err(STATUS_NOT_FOUND);
        };
        if inner.subscriptions[index].runtime_token != runtime_token {
            return Err(STATUS_REFUSED);
        }
        let sub = &mut inner.subscriptions[index];
        let count = max_events.min(sub.queue.len());
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(raw) = sub.queue.pop_front() else {
                break;
            };
            sub.delivered_events += 1;
            out.push(LocalGestureEvent {
                token,
                timestamp_us: raw.timestamp_us,
                frame: raw.frame,
                x: raw.x,
                y: raw.y,
                kind: raw.kind,
                button: raw.button,
                modifiers: raw.modifiers,
                pointer_id: raw.pointer_id,
            });
        }
        Ok(out)
    }

    /// Deliver a terminal `Cancel` to every subscriber with an in-flight
    /// observed gesture and to the capture owner (releasing capture and
    /// suppression). Used on focus loss, pause/menu/modal, chat edit, scope
    /// end, scenario teardown and runtime unload. No-op when idle.
    pub fn cancel_all(&self) {
        let mut inner = self.lock();
        if inner.subscriptions.is_empty() {
            inner.capture = None;
            inner.pressed_mask = 0;
            inner.pressed_order.clear();
            inner.suppressed = false;
            inner.stock_cancel_pending = false;
            return;
        }
        inner.cancel_all();
    }

    /// Take (and clear) the pending "cancel stock gesture" request set by a
    /// successful capture. The app pump calls this and runs the stock cancel
    /// owners exactly once.
    pub fn take_stock_cancel(&self) -> bool {
        let mut inner = self.lock();
        std::mem::take(&mut inner.stock_cancel_pending)
    }

    /// True when no input state is in flight: no held button, no suppression,
    /// no capture and no pending stock-cancel request. Subscriptions alone do
    /// not make the service busy (they still receive hover moves and the next
    /// Down); the app route checks `has_work()` to decide whether it can take
    /// the stock fast path.
    pub fn is_idle(&self) -> bool {
        let inner = self.lock();
        !inner.stock_cancel_pending
            && inner.pressed_mask == 0
            && !inner.suppressed
            && inner.capture.is_none()
    }

    /// True when the app input route must publish events to this service:
    /// either a runtime is subscribed or transient state still has to be
    /// resolved (for example suppression that outlived an unloaded capturer).
    pub fn has_work(&self) -> bool {
        let inner = self.lock();
        !inner.subscriptions.is_empty()
            || inner.stock_cancel_pending
            || inner.pressed_mask != 0
            || inner.suppressed
            || inner.capture.is_some()
    }

    /// True while at least one runtime is subscribed.
    pub fn has_subscribers(&self) -> bool {
        !self.lock().subscriptions.is_empty()
    }

    /// Diagnostics snapshot (tests / trace only; no managed pointers).
    pub fn snapshot(&self) -> MailboxSnapshot {
        let inner = self.lock();
        MailboxSnapshot {
            subscriptions: inner.subscriptions.len(),
            capture_token: inner.capture.map_or(0, |capture| capture.subscriber_token),
            capture_button: inner.capture.map_or(BUTTON_NONE, |capture| capture.button),
            pressed_mask: inner.pressed_mask,
            suppressed: inner.suppressed,
            stock_cancel_pending: inner.stock_cancel_pending,
        }
    }

    /// Pending queue length for one subscription (tests / diagnostics).
    pub fn pending(&self, token: u64) -> usize {
        let inner = self.lock();
        inner
            .sub_index_by_token(token)
            .map_or(0, |index| inner.subscriptions[index].queue.len())
    }

    /// Subscription token currently held by a runtime, if any.
    pub fn subscription_token(&self, runtime_token: u64) -> Option<u64> {
        let inner = self.lock();
        inner
            .sub_index_by_runtime(runtime_token)
            .map(|index| inner.subscriptions[index].token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_mailbox() -> (LocalGestureMailbox, u64, u64) {
        let mailbox = LocalGestureMailbox::new();
        mailbox.register_runtime(0xA11CE);
        let token = mailbox.subscribe(0xA11CE, 0).expect("subscribe");
        (mailbox, 0xA11CE, token)
    }

    fn down(button: u32) -> RawGestureEvent {
        RawGestureEvent::new(KIND_DOWN, button, 0, 10, 20, 7, 100)
    }

    fn mv(x: i32, y: i32, button: u32) -> RawGestureEvent {
        RawGestureEvent::new(KIND_MOVE, button, MODIFIER_SHIFT, x, y, 7, 110)
    }

    fn up(button: u32) -> RawGestureEvent {
        RawGestureEvent::new(KIND_UP, button, 0, 15, 25, 8, 150)
    }

    fn kinds(events: &[LocalGestureEvent]) -> Vec<u32> {
        events.iter().map(|event| event.kind).collect()
    }

    #[test]
    fn observer_receives_ordered_down_move_up_without_consuming() {
        let (mailbox, _, token) = active_mailbox();
        let out = mailbox.publish(down(BUTTON_LEFT));
        assert!(!out.consume && !out.captured && out.delivered == 1);
        let out = mailbox.publish(mv(40, 50, BUTTON_LEFT));
        assert!(!out.consume && out.delivered == 1);
        let out = mailbox.publish(up(BUTTON_LEFT));
        assert!(!out.consume && out.delivered == 1);
        let events = mailbox.poll(0xA11CE, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_MOVE, KIND_UP]);
        assert!(events.iter().all(|event| event.token == token && event.pointer_id == POINTER_MOUSE));
        assert_eq!((events[0].button, events[0].x, events[0].y, events[0].frame, events[0].timestamp_us), (BUTTON_LEFT, 10, 20, 7, 100));
        // Move reports the held button and the modifier bitmask.
        assert_eq!((events[1].button, events[1].modifiers, events[1].x, events[1].y), (BUTTON_LEFT, MODIFIER_SHIFT, 40, 50));
        assert_eq!((events[2].button, events[2].frame, events[2].timestamp_us), (BUTTON_LEFT, 8, 150));
        assert!(mailbox.poll(0xA11CE, token, MAX_QUEUE_EVENTS).unwrap().is_empty());
        assert!(mailbox.is_idle());
    }

    #[test]
    fn observer_right_and_middle_buttons_and_hover_moves_are_reported() {
        let (mailbox, _, token) = active_mailbox();
        // Hover move with no held button: button None.
        assert!(!mailbox.publish(mv(1, 2, BUTTON_NONE)).consume);
        // Right button gesture.
        mailbox.publish(down(BUTTON_RIGHT));
        mailbox.publish(mv(3, 4, BUTTON_RIGHT));
        mailbox.publish(up(BUTTON_RIGHT));
        // Middle button gesture.
        mailbox.publish(down(BUTTON_MIDDLE));
        mailbox.publish(up(BUTTON_MIDDLE));
        let events = mailbox.poll(0xA11CE, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(
            kinds(&events),
            vec![KIND_MOVE, KIND_DOWN, KIND_MOVE, KIND_UP, KIND_DOWN, KIND_UP]
        );
        assert_eq!(events[0].button, BUTTON_NONE);
        assert_eq!((events[1].button, events[2].button, events[3].button), (BUTTON_RIGHT, BUTTON_RIGHT, BUTTON_RIGHT));
        assert_eq!((events[4].button, events[5].button), (BUTTON_MIDDLE, BUTTON_MIDDLE));
    }

    #[test]
    fn move_after_first_down_uses_most_recent_held_button() {
        let (mailbox, _, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        mailbox.publish(down(BUTTON_RIGHT));
        let out = mailbox.publish(mv(5, 6, BUTTON_NONE));
        assert!(!out.consume);
        mailbox.publish(up(BUTTON_RIGHT));
        mailbox.publish(mv(7, 8, BUTTON_NONE));
        mailbox.publish(up(BUTTON_LEFT));
        let events = mailbox.poll(0xA11CE, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_DOWN, KIND_MOVE, KIND_UP, KIND_MOVE, KIND_UP]);
        assert_eq!((events[2].button, events[3].button), (BUTTON_RIGHT, BUTTON_RIGHT));
        assert_eq!(events[4].button, BUTTON_LEFT);
    }

    #[test]
    fn capture_refused_without_observed_gesture_or_unauthorized() {
        let mailbox = LocalGestureMailbox::new();
        mailbox.register_runtime(0xA11CE);
        let token = mailbox.subscribe(0xA11CE, 0).unwrap();
        // Hovering only: nothing to capture.
        mailbox.publish(mv(1, 1, BUTTON_NONE));
        let receipt = mailbox.try_capture(0xA11CE, token);
        assert_eq!((receipt.status, receipt.button), (STATUS_NOT_FOUND, BUTTON_NONE));
        // Zero/unknown token / foreign runtime / bad flags.
        assert_eq!(mailbox.try_capture(0xA11CE, 0).status, STATUS_INVALID_ARGUMENT);
        assert_eq!(mailbox.try_capture(0xA11CE, 999).status, STATUS_REFUSED);
        assert_eq!(mailbox.try_capture(0xB0B, token).status, STATUS_REFUSED);
        assert_eq!(mailbox.subscribe(0xA11CE, 1), Err(STATUS_INVALID_ARGUMENT));
        assert_eq!(mailbox.subscribe(0xB0B, 0), Err(STATUS_REFUSED));
        // Down seen by another subscriber does not authorize this one.
        let other = mailbox.subscribe(0xB0B, 0);
        assert_eq!(other, Err(STATUS_REFUSED));
        mailbox.register_runtime(0xB0B);
        let other_token = mailbox.subscribe(0xB0B, 0).unwrap();
        mailbox.publish(down(BUTTON_LEFT));
        let receipt = mailbox.try_capture(0xB0B, token);
        assert_eq!(receipt.status, STATUS_REFUSED);
        let receipt = mailbox.try_capture(0xB0B, other_token);
        assert!(receipt.succeeded());
        assert_eq!((receipt.button, receipt.pointer_id), (BUTTON_LEFT, POINTER_MOUSE));
        // Idempotent for the owner; the other subscriber is refused.
        assert_eq!(mailbox.try_capture(0xB0B, other_token).status, STATUS_OK);
        assert_eq!(mailbox.try_capture(0xA11CE, token).status, STATUS_REFUSED);
    }

    #[test]
    fn capture_routes_moves_and_up_only_to_capturer_and_cancels_observer() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.register_runtime(0xB0B);
        let observer = mailbox.subscribe(0xB0B, 0).unwrap();
        mailbox.publish(down(BUTTON_LEFT));
        mailbox.publish(mv(30, 40, BUTTON_LEFT));
        let receipt = mailbox.try_capture(runtime, token);
        assert!(receipt.succeeded());
        assert_eq!((receipt.button, receipt.pointer_id), (BUTTON_LEFT, POINTER_MOUSE));
        let snapshot = mailbox.snapshot();
        assert_eq!(snapshot.capture_token, token);
        assert!(snapshot.suppressed && snapshot.stock_cancel_pending);
        assert!(mailbox.take_stock_cancel());
        assert!(!mailbox.take_stock_cancel());
        // Observer was terminated with a Cancel stamped at capture time; the
        // capturer keeps its observed prefix and gets only later events.
        let observer_events = mailbox.poll(0xB0B, observer, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&observer_events), vec![KIND_DOWN, KIND_MOVE, KIND_CANCEL]);
        assert_eq!((observer_events[2].button, observer_events[2].x, observer_events[2].y), (BUTTON_LEFT, 30, 40));
        assert!(observer_events[2].timestamp_us >= 110);
        // Captured events: consumed and delivered only to the capturer.
        let out = mailbox.publish(mv(60, 70, BUTTON_NONE));
        assert!(out.consume && out.captured && out.delivered == 1);
        let out = mailbox.publish(up(BUTTON_LEFT));
        assert!(out.consume && out.captured && out.delivered == 1);
        // Auto-release on the captured button's Up; stock suppression ends.
        let snapshot = mailbox.snapshot();
        assert_eq!(snapshot.capture_token, 0);
        assert!(!snapshot.suppressed);
        assert_eq!(snapshot.pressed_mask, 0);
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_MOVE, KIND_MOVE, KIND_UP]);
        assert_eq!((events[2].x, events[2].y, events[2].button, events[2].modifiers), (60, 70, BUTTON_LEFT, MODIFIER_SHIFT));
        assert_eq!((events[3].x, events[3].y), (15, 25));
        assert!(mailbox.poll(0xB0B, observer, MAX_QUEUE_EVENTS).unwrap().is_empty());
        // The next gesture is observer-mode again.
        let out = mailbox.publish(down(BUTTON_RIGHT));
        assert!(!out.consume && out.delivered == 2);
        let out = mailbox.publish(up(BUTTON_RIGHT));
        assert!(!out.consume && out.delivered == 2);
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_UP]);
        let observer_events = mailbox.poll(0xB0B, observer, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&observer_events), vec![KIND_DOWN, KIND_UP]);
    }

    #[test]
    fn early_release_swallows_remainder_and_stock_never_sees_it() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_RIGHT));
        assert!(mailbox.try_capture(runtime, token).succeeded());
        assert!(mailbox.take_stock_cancel());
        assert_eq!(mailbox.release(runtime, token), STATUS_OK);
        // Release is idempotent once no capture is owned.
        assert_eq!(mailbox.release(runtime, token), STATUS_OK);
        let snapshot = mailbox.snapshot();
        assert_eq!(snapshot.capture_token, 0);
        assert!(snapshot.suppressed && snapshot.pressed_mask != 0);
        // No capture any more, but the held remainder is consumed and not
        // delivered to the former capturer as a fresh observer gesture.
        let out = mailbox.publish(mv(90, 91, BUTTON_NONE));
        assert!(out.consume && !out.captured && out.delivered == 0);
        let out = mailbox.publish(up(BUTTON_RIGHT));
        assert!(out.consume && out.delivered == 0);
        assert!(mailbox.is_idle());
        // Next gesture observes normally again.
        let out = mailbox.publish(down(BUTTON_LEFT));
        assert!(!out.consume && out.delivered == 1);
        mailbox.publish(up(BUTTON_LEFT));
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_DOWN, KIND_UP]);
        // The captured Down is followed directly by the next observed gesture:
        // the swallowed Move/Up of the released capture never surface.
        assert_eq!((events[0].button, events[0].kind), (BUTTON_RIGHT, KIND_DOWN));
        assert_eq!((events[1].button, events[2].button), (BUTTON_LEFT, BUTTON_LEFT));
    }

    #[test]
    fn release_by_non_owner_or_bad_token_is_classified() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.register_runtime(0xB0B);
        let observer = mailbox.subscribe(0xB0B, 0).unwrap();
        mailbox.publish(down(BUTTON_LEFT));
        assert!(mailbox.try_capture(runtime, token).succeeded());
        assert_eq!(mailbox.release(0xB0B, observer), STATUS_REFUSED);
        assert_eq!(mailbox.release(0xB0B, token), STATUS_REFUSED);
        assert_eq!(mailbox.release(runtime, 0), STATUS_INVALID_ARGUMENT);
        assert_eq!(mailbox.release(runtime, 999), STATUS_NOT_FOUND);
        assert_eq!(mailbox.release(0xDEAD, token), STATUS_REFUSED);
        // Still captured by the original owner.
        assert_eq!(mailbox.snapshot().capture_token, token);
        assert!(mailbox.publish(up(BUTTON_LEFT)).captured);
    }

    #[test]
    fn second_button_up_does_not_end_capture_and_suppression_lasts_until_all_up() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        mailbox.publish(down(BUTTON_RIGHT));
        assert_eq!(mailbox.try_capture(runtime, token).button, BUTTON_RIGHT);
        assert!(mailbox.take_stock_cancel());
        mailbox.publish(up(BUTTON_RIGHT));
        assert_eq!(mailbox.snapshot().capture_token, 0);
        assert!(mailbox.snapshot().suppressed);
        // Left is still held after capture ended: no stock, no observers.
        let out = mailbox.publish(mv(5, 5, BUTTON_NONE));
        assert!(out.consume && out.delivered == 0);
        let out = mailbox.publish(up(BUTTON_LEFT));
        assert!(out.consume && out.delivered == 0);
        assert!(mailbox.is_idle());
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_DOWN, KIND_UP]);
    }

    #[test]
    fn cancel_all_delivers_terminal_cancel_to_observer_with_held_button() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        mailbox.publish(mv(33, 44, BUTTON_LEFT));
        mailbox.cancel_all();
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_MOVE, KIND_CANCEL]);
        assert_eq!((events[2].button, events[2].x, events[2].y, events[2].pointer_id), (BUTTON_LEFT, 33, 44, POINTER_MOUSE));
        assert_eq!(mailbox.snapshot().pressed_mask, 0);
        assert!(mailbox.is_idle());
        // Idempotent: a second cancel emits nothing.
        mailbox.cancel_all();
        assert!(mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap().is_empty());
        // No stale pressed state: a move after cancel is a hover move again.
        let out = mailbox.publish(mv(1, 2, BUTTON_NONE));
        assert!(!out.consume && out.delivered == 1);
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!((events[0].kind, events[0].button), (KIND_MOVE, BUTTON_NONE));
    }

    #[test]
    fn cancel_all_delivers_cancel_to_capture_owner_and_releases_everything() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_RIGHT));
        assert!(mailbox.try_capture(runtime, token).succeeded());
        assert!(mailbox.take_stock_cancel());
        mailbox.cancel_all();
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_CANCEL]);
        assert_eq!(events[1].button, BUTTON_RIGHT);
        let snapshot = mailbox.snapshot();
        assert_eq!(snapshot.capture_token, 0);
        assert_eq!(snapshot.pressed_mask, 0);
        assert!(!snapshot.suppressed && !snapshot.stock_cancel_pending);
        assert!(mailbox.is_idle());
        // After cancel the same button can be observed anew.
        assert!(!mailbox.publish(down(BUTTON_RIGHT)).consume);
        mailbox.publish(up(BUTTON_RIGHT));
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&events), vec![KIND_DOWN, KIND_UP]);
    }

    #[test]
    fn bounded_fifo_coalesces_tail_moves_only_when_full_and_preserves_edges() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        // 126 moves fit below capacity (1 Down + 126 Move = 127); one more
        // fills the queue to 128 without coalescing.
        for index in 0..127 {
            let out = mailbox.publish(mv(index, index, BUTTON_LEFT));
            assert!(!out.consume && out.delivered == 1);
        }
        assert_eq!(mailbox.pending(token), 128);
        // The next move replaces the tail Move rather than growing or dropping
        // a Down; intermediate moves remain.
        for index in 200..260 {
            mailbox.publish(mv(index, index * 2, BUTTON_LEFT));
        }
        assert_eq!(mailbox.pending(token), MAX_QUEUE_EVENTS);
        // An Up still gets in, evicting one (the oldest) queued Move.
        let out = mailbox.publish(up(BUTTON_LEFT));
        assert!(!out.consume && out.delivered == 1);
        assert_eq!(mailbox.pending(token), MAX_QUEUE_EVENTS);
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(events.len(), MAX_QUEUE_EVENTS);
        assert_eq!(events[0].kind, KIND_DOWN);
        assert_eq!(events[MAX_QUEUE_EVENTS - 1].kind, KIND_UP);
        // Oldest Move (index 0) was evicted by the Up; the newest Move is 259.
        assert_eq!(events[1].x, 1);
        let last_move = &events[MAX_QUEUE_EVENTS - 2];
        assert_eq!((last_move.kind, last_move.x, last_move.y), (KIND_MOVE, 259, 518));
        assert!(events[..MAX_QUEUE_EVENTS - 1].iter().all(|event| event.kind != KIND_UP));
    }

    #[test]
    fn full_queue_drops_move_behind_non_move_tail_but_never_drops_terminal() {
        let (mailbox, runtime, token) = active_mailbox();
        // Fill entirely with Down events: no Move to coalesce with or evict.
        for _ in 0..MAX_QUEUE_EVENTS {
            mailbox.publish(down(BUTTON_LEFT));
        }
        assert_eq!(mailbox.pending(token), MAX_QUEUE_EVENTS);
        // A Move behind the Down tail is dropped, not allowed to evict an edge.
        let out = mailbox.publish(mv(7, 7, BUTTON_LEFT));
        assert!(!out.consume);
        assert_eq!(mailbox.pending(token), MAX_QUEUE_EVENTS);
        // Up is still enqueued: it evicts the oldest edge only because there is
        // no Move in the queue.
        mailbox.publish(up(BUTTON_LEFT));
        assert_eq!(mailbox.pending(token), MAX_QUEUE_EVENTS);
        let events = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(events.len(), MAX_QUEUE_EVENTS);
        assert_eq!(events[MAX_QUEUE_EVENTS - 1].kind, KIND_UP);
        assert!(events[..MAX_QUEUE_EVENTS - 1].iter().all(|event| event.kind == KIND_DOWN));
        assert!(events.iter().all(|event| event.x != 7 || event.kind != KIND_MOVE));
    }

    #[test]
    fn poll_is_bounded_fifo_and_dequeues_only_the_requested_prefix() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        mailbox.publish(mv(1, 1, BUTTON_LEFT));
        mailbox.publish(mv(2, 2, BUTTON_LEFT));
        mailbox.publish(up(BUTTON_LEFT));
        let first = mailbox.poll(runtime, token, 2).unwrap();
        assert_eq!(kinds(&first), vec![KIND_DOWN, KIND_MOVE]);
        assert_eq!(first[1].x, 1);
        assert_eq!(mailbox.pending(token), 2);
        // Zero capacity dequeues nothing; oversized capacity is refused.
        assert!(mailbox.poll(runtime, token, 0).unwrap().is_empty());
        assert_eq!(mailbox.poll(runtime, token, MAX_QUEUE_EVENTS + 1), Err(STATUS_LIMIT));
        let rest = mailbox.poll(runtime, token, MAX_QUEUE_EVENTS).unwrap();
        assert_eq!(kinds(&rest), vec![KIND_MOVE, KIND_UP]);
        assert_eq!(rest[0].x, 2);
        // Poll authorization.
        mailbox.register_runtime(0xB0B);
        assert_eq!(mailbox.poll(0xB0B, token, 4), Err(STATUS_REFUSED));
        assert_eq!(mailbox.poll(runtime, 0, 4), Err(STATUS_INVALID_ARGUMENT));
        assert_eq!(mailbox.poll(runtime, 999, 4), Err(STATUS_NOT_FOUND));
        assert_eq!(mailbox.poll(0xDEAD, token, 4), Err(STATUS_REFUSED));
    }

    #[test]
    fn subscribe_is_idempotent_per_runtime_and_unsubscribe_is_authorized() {
        let mailbox = LocalGestureMailbox::new();
        mailbox.register_runtime(0xA11CE);
        mailbox.register_runtime(0xB0B);
        let first = mailbox.subscribe(0xA11CE, 0).unwrap();
        assert_eq!(mailbox.subscribe(0xA11CE, 0), Ok(first));
        assert_eq!(mailbox.snapshot().subscriptions, 1);
        let second = mailbox.subscribe(0xB0B, 0).unwrap();
        assert!(second > first && second != 0);
        assert_eq!(mailbox.snapshot().subscriptions, 2);
        // Foreign token cannot unsubscribe another runtime's subscription.
        assert_eq!(mailbox.unsubscribe(0xA11CE, second), STATUS_REFUSED);
        assert_eq!(mailbox.unsubscribe(0xA11CE, 0), STATUS_INVALID_ARGUMENT);
        assert_eq!(mailbox.unsubscribe(0xA11CE, 999), STATUS_NOT_FOUND);
        assert_eq!(mailbox.unsubscribe(0xA11CE, first), STATUS_OK);
        assert_eq!(mailbox.unsubscribe(0xA11CE, first), STATUS_NOT_FOUND);
        assert_eq!(mailbox.snapshot().subscriptions, 1);
        // The remaining subscriber still observes.
        assert_eq!(mailbox.publish(down(BUTTON_LEFT)).delivered, 1);
    }

    #[test]
    fn unsubscribe_owner_releases_capture_and_suppresses_remainder() {
        let mailbox = LocalGestureMailbox::new();
        mailbox.register_runtime(0xA11CE);
        mailbox.register_runtime(0xB0B);
        let a = mailbox.subscribe(0xA11CE, 0).unwrap();
        let _b = mailbox.subscribe(0xB0B, 0).unwrap();
        mailbox.publish(down(BUTTON_LEFT));
        assert!(mailbox.try_capture(0xA11CE, a).succeeded());
        assert!(mailbox.take_stock_cancel());
        assert_eq!(mailbox.unsubscribe(0xA11CE, a), STATUS_OK);
        let snapshot = mailbox.snapshot();
        assert_eq!(snapshot.capture_token, 0);
        assert!(snapshot.suppressed);
        // The observer already received Cancel at capture start; no events.
        assert_eq!(mailbox.pending(mailbox.subscription_token(0xB0B).unwrap()), 2);
        let out = mailbox.publish(up(BUTTON_LEFT));
        assert!(out.consume && out.delivered == 0);
        assert!(!mailbox.snapshot().suppressed);
    }

    #[test]
    fn unregister_runtime_drops_queue_and_capture_and_frees_token_for_future() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        assert!(mailbox.try_capture(runtime, token).succeeded());
        assert!(mailbox.take_stock_cancel());
        mailbox.unregister_runtime(runtime);
        // Runtime token is no longer registered: subscribe/poll refused.
        assert_eq!(mailbox.subscribe(runtime, 0), Err(STATUS_REFUSED));
        assert_eq!(mailbox.poll(runtime, token, 8), Err(STATUS_REFUSED));
        let snapshot = mailbox.snapshot();
        assert_eq!(snapshot.subscriptions, 0);
        assert_eq!(snapshot.capture_token, 0);
        assert_eq!(snapshot.pressed_mask, 0);
        assert!(!snapshot.suppressed);
        assert!(mailbox.is_idle());
        // No observers: subsequent input is not consumed even before an Up.
        let out = mailbox.publish(up(BUTTON_LEFT));
        assert!(!out.consume && out.delivered == 0);
    }

    #[test]
    fn unregister_with_pending_stock_cancel_keeps_the_request_until_taken() {
        let (mailbox, runtime, token) = active_mailbox();
        mailbox.publish(down(BUTTON_LEFT));
        assert!(mailbox.try_capture(runtime, token).succeeded());
        mailbox.unregister_runtime(runtime);
        assert!(!mailbox.is_idle());
        assert!(mailbox.take_stock_cancel());
        assert!(mailbox.is_idle());
        assert!(!mailbox.take_stock_cancel());
    }

    #[test]
    fn subscription_limit_and_invalid_events_are_refused() {
        let mailbox = LocalGestureMailbox::new();
        for runtime in 1..=(MAX_SUBSCRIPTIONS as u64 + 1) {
            mailbox.register_runtime(runtime);
        }
        for runtime in 1..=(MAX_SUBSCRIPTIONS as u64) {
            assert!(mailbox.subscribe(runtime, 0).is_ok());
        }
        assert_eq!(mailbox.subscribe(MAX_SUBSCRIPTIONS as u64 + 1, 0), Err(STATUS_LIMIT));
        // Invalid raw events are ignored without changing tracked state.
        assert_eq!(mailbox.publish(RawGestureEvent::new(99, BUTTON_LEFT, 0, 0, 0, 0, 0)).delivered, 0);
        assert_eq!(mailbox.publish(RawGestureEvent::new(KIND_DOWN, BUTTON_NONE, 0, 0, 0, 0, 0)).delivered, 0);
        assert_eq!(mailbox.publish(RawGestureEvent::new(KIND_CANCEL, BUTTON_LEFT, 0, 0, 0, 0, 0)).delivered, 0);
        assert!(mailbox.is_idle());
    }

    #[test]
    fn wire_event_mirror_matches_expected_48_byte_layout() {
        assert_eq!(std::mem::size_of::<LocalGestureEvent>(), 48);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, token), 0);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, timestamp_us), 8);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, frame), 16);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, x), 24);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, y), 28);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, kind), 32);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, button), 36);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, modifiers), 40);
        assert_eq!(std::mem::offset_of!(LocalGestureEvent, pointer_id), 44);
        assert_eq!(std::mem::size_of::<RawGestureEvent>(), 40);
    }
}

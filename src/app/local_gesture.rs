//! C6 app side of the generic local pointer gesture service.
//!
//! `sim::ext_native`'s append-only `LocalGesture*` host callbacks are thin
//! wrappers over `util::ext_local_gesture::mailbox()`. This module is the only
//! place the engine's input route feeds that mailbox and the only place a
//! capture is turned into a stock-gesture cancellation.
//!
//! ## Ordering
//!
//! In `input::dispatch::handle_mouse_input_inner` and
//! `handle_cursor_moved_in_game`, the gesture hooks run after the modal,
//! pause, layout-edit and input-lock gates and before `ext_ui`, WASM modules
//! and stock handling. In observer mode `pointer_button` / `pointer_moved`
//! publish the event, receive `consume == false`, and return `false`: every
//! stock consumer below them runs exactly as it did without the service.
//! There is no waiting on the extension and no callback into managed code;
//! the managed side polls the bounded FIFO from its own hook/frame.
//!
//! Once a subscription owns capture, `util::ext_local_gesture` reports
//! `consume == true` for the rest of that pointer gesture. These hooks then
//! return `true` before any stock consumer, so the ext overlay, WASM modules,
//! chrome/cameo, tactical selection/move/attack, placement and minimap never
//! see the captured moves or release. Every stock consumer that was already
//! holding pointer state from the observed press is reset once through
//! [`cancel_stock_gesture`] when [`sync`] drains the mailbox's stock-cancel
//! request (or immediately after `publish` when a concurrent capture arrived
//! between the sync and the event).
//!
//! ## Terminal Cancel triggers
//!
//! [`sync`] runs once per rendered frame beside `local_presentation::sync`
//! and at the start of every in-match pointer event. It emits one terminal
//! `Cancel` to every in-flight observed gesture (or the capture owner) and
//! releases capture whenever the local active battlefield surface is not live:
//! blur/focus loss and HouseOutcomeWait release (`on_pointer_reset` at the two
//! `release_in_game_pointer_state` call sites in `handler.rs`, before that
//! stock reset runs), pause/options/menu/modal/scenario-exit/outcome/load/
//! replay/watcher (the
//! `ext_ui::overlay_active` gate), a chat edit (`message_list.editing()`),
//! layout edit, campaign input lock, scenario change/teardown
//! ([`teardown`] beside `ext_ui::teardown`), and runtime unload
//! (`unregister_runtime` in `sim::ext_native`).
//!
//! Nothing in this module reads or writes simulation state, saves, replays or
//! the network.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use winit::event::{ElementState, MouseButton};

use crate::app::AppState;
use crate::util::ext_local_gesture as gesture;

/// Rounds a frame-pixel cursor coordinate exactly like the extension overlay
/// hit test; non-finite values map to the origin.
fn pixel(value: f32) -> i32 {
    if value.is_finite() {
        value.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32
    } else {
        0
    }
}

fn button_id(button: MouseButton) -> Option<u32> {
    match button {
        MouseButton::Left => Some(gesture::BUTTON_LEFT),
        MouseButton::Right => Some(gesture::BUTTON_RIGHT),
        MouseButton::Middle => Some(gesture::BUTTON_MIDDLE),
        _ => None,
    }
}

/// Modifier bits from the same held-modifier owner ext_ui/keyboard read.
fn modifier_bits(state: &AppState) -> u32 {
    let modifiers = state.match_state.input.hotkey_modifiers;
    let mut bits = 0u32;
    if modifiers.shift_key() {
        bits |= gesture::MODIFIER_SHIFT;
    }
    if modifiers.control_key() {
        bits |= gesture::MODIFIER_CTRL;
    }
    if modifiers.alt_key() {
        bits |= gesture::MODIFIER_ALT;
    }
    if modifiers.super_key() {
        bits |= gesture::MODIFIER_SUPER;
    }
    bits
}

/// The simulation frame the pointer event belongs to (0 before any runtime).
fn current_frame(state: &AppState) -> u64 {
    state
        .match_state
        .sim_runtime
        .runtime()
        .map(|runtime| runtime.simulation.session().binary_frame().max(0) as u64)
        .unwrap_or(0)
}

fn raw_event(state: &AppState, kind: u32, button: u32) -> gesture::RawGestureEvent {
    let (x, y) = state.match_state.input.cursor_position();
    gesture::RawGestureEvent {
        kind,
        button,
        modifiers: modifier_bits(state),
        pointer_id: gesture::POINTER_MOUSE,
        x: pixel(x),
        y: pixel(y),
        frame: current_frame(state),
        timestamp_us: gesture::monotonic_us(),
    }
}

/// Whether the local active battlefield surface over which managed gesture
/// observation is live. It is the managed-overlay surface
/// (`ext_ui::overlay_active`: in-match battlefield page, not paused, no
/// modal/menu/load/exit/outcome/replay/watcher) minus the input owners that
/// take the pointer away from the game: an open chat edit, layout edit and the
/// campaign input lock.
pub(crate) fn surface_live(state: &AppState) -> bool {
    crate::app::ext_ui::overlay_active(state)
        && !state.match_state.match_presentation.message_list.editing()
        && !crate::app::input::layout_edit::active(&state.match_state.match_presentation)
        && !crate::app::input::campaign_input::is_locked(&state.match_state)
}

/// Cancel every pending stock pointer gesture through the existing owners.
///
/// This is the one stock mutation a capture causes: the extension owns the
/// pointer from here until the captured button is released. `release_in_game_pointer_state`
/// drops the tactical capture byte, band rectangle, formation line, minimap
/// drag, touch stream, chrome capture and dialog/overlay pointer holds;
/// `cancel_pointer_mode` disarms building placement, repair/sell, power and
/// superweapon targeting; the beacon/ferry/guard-zone click modes are disarmed
/// here directly; WASM module consumed buttons/held look and the managed
/// `ExtUiHost` press/hover state are cancelled so neither can emit a click on
/// the captured release. Simulation state and the selected set are untouched.
fn cancel_stock_gesture(state: &mut AppState) {
    let match_state = &mut state.match_state;
    crate::app::App::release_in_game_pointer_state(match_state);
    let _ = match_state
        .input
        .cancel_pointer_mode(&mut match_state.match_presentation.sidebar_gadget_state);
    match_state
        .match_presentation
        .sidebar_gadget_state
        .place_beacon_mode_on = false;
    let _ = match_state.input.ferry.disarm();
    let _ = match_state.input.guard_zone.disarm();
    crate::app::ui_modules::cancel_pointer(match_state);
    crate::app::ext_ui::cancel_pointer(match_state);
    log::info!(target: "oreo_ext_gesture", "stock gesture cancelled for managed capture");
}

/// Once-per-pass sync, called in `App::render_frame` beside
/// `local_presentation::sync` and at the start of each in-match pointer event.
///
/// Fast-paths to nothing when no runtime is subscribed and no transient state
/// remains. Otherwise it drains a pending stock-cancel request and emits one
/// terminal `Cancel` (releasing capture) whenever the live surface is gone.
pub(crate) fn sync(state: &mut AppState) {
    let mailbox = gesture::mailbox();
    if !mailbox.has_work() {
        return;
    }
    let cancel_stock = mailbox.take_stock_cancel();
    if !surface_live(state) {
        // The gesture surface is gone: terminal Cancel, release capture. Stock
        // is owned by whatever modal/menu/teardown took the surface, so do not
        // mutate it from here.
        mailbox.cancel_all();
        return;
    }
    if cancel_stock {
        cancel_stock_gesture(state);
    }
}

/// Route one in-match pointer button edge through the gesture service.
///
/// Returns `true` only when the stock pointer path must not see the event
/// (captured or the suppressed remainder of a released capture). Observer
/// mode always returns `false`; the stock path runs unchanged afterwards.
pub(crate) fn pointer_button(state: &mut AppState, button: MouseButton, pressed: bool) -> bool {
    let Some(button) = button_id(button) else {
        return false;
    };
    let mailbox = gesture::mailbox();
    if !mailbox.has_work() {
        return false;
    }
    sync(state);
    if !surface_live(state) {
        return false;
    }
    let kind = if pressed {
        gesture::KIND_DOWN
    } else {
        gesture::KIND_UP
    };
    let raw = raw_event(state, kind, button);
    let outcome = mailbox.publish(raw);
    if mailbox.take_stock_cancel() {
        cancel_stock_gesture(state);
    }
    if outcome.consume {
        log::info!(
            target: "oreo_ext_gesture",
            "pointer button={:?} pressed={} consumed=true captured={} x={} y={}",
            button,
            pressed,
            outcome.captured,
            raw.x,
            raw.y
        );
    }
    outcome.consume
}

/// Route one in-match pointer motion through the gesture service.
///
/// Returns `true` only when the event is captured or part of the suppressed
/// remainder; observer mode always returns `false` and stock camera/hover
/// handling continues unchanged.
pub(crate) fn pointer_moved(state: &mut AppState) -> bool {
    let mailbox = gesture::mailbox();
    if !mailbox.has_work() {
        return false;
    }
    sync(state);
    if !surface_live(state) {
        return false;
    }
    let raw = raw_event(state, gesture::KIND_MOVE, gesture::BUTTON_NONE);
    let outcome = mailbox.publish(raw);
    if mailbox.take_stock_cancel() {
        cancel_stock_gesture(state);
    }
    if outcome.consume {
        log::info!(
            target: "oreo_ext_gesture",
            "pointer move consumed=true captured={} x={} y={}",
            outcome.captured,
            raw.x,
            raw.y
        );
    }
    outcome.consume
}

/// Blur / focus loss / modal wait release: called from
/// `App::release_in_game_pointer_state` while the stock pointer state is being
/// dropped. Emits terminal `Cancel` to every in-flight gesture and releases
/// capture; a pending stock-cancel request is consumed because the caller is
/// already resetting the stock gesture.
pub(crate) fn on_pointer_reset() {
    let mailbox = gesture::mailbox();
    if mailbox.has_work() {
        mailbox.cancel_all();
        let _ = mailbox.take_stock_cancel();
    }
}

/// Chat edit opened: terminal `Cancel` immediately, not one frame later.
pub(crate) fn on_chat_edit() {
    let mailbox = gesture::mailbox();
    if mailbox.has_work() {
        mailbox.cancel_all();
        let _ = mailbox.take_stock_cancel();
    }
}

/// Pause/menu/modal opened: terminal `Cancel` immediately, not one frame later.
pub(crate) fn on_menu_or_pause() {
    let mailbox = gesture::mailbox();
    if mailbox.has_work() {
        mailbox.cancel_all();
        let _ = mailbox.take_stock_cancel();
    }
}

/// Match retirement / world replacement: terminal `Cancel` to every in-flight
/// gesture, then release every capture. Called beside `ext_ui::teardown` in
/// `reset_scenario_exit_runtime` and `retire_running_scenario`; the stock side
/// is being torn down with the match, so any pending stock-cancel request is
/// consumed here.
pub(crate) fn teardown() {
    let mailbox = gesture::mailbox();
    if mailbox.has_work() || mailbox.has_subscribers() {
        mailbox.cancel_all();
        let _ = mailbox.take_stock_cancel();
    }
}

// ---------------------------------------------------------------- test probe
//
// Optional `-SPAWN`-only synthetic pointer driver used by the real-client
// evidence run (`VERA20K_GESTURE_PROBE_START_FRAME=<frame>`). It injects only
// through the same app input functions the window handler calls
// (`dispatch::handle_cursor_moved_in_game`, `dispatch::handle_mouse_input`)
// at frame-pixel coordinates, never through the gesture mailbox directly, so
// the production dispatch ordering, observer copies, capture suppression and
// stock cancellation are all exercised. Unset variables do nothing; ordinary
// launches never inject input.
//
// Relative to the start frame this plays:
//   0  move to (200,180)             hover move, observer only
//   1  left press at (200,180)       Down observed; stock sees the press too
//   3  move to (212,186)             observed drag move; stock sees it too
//   5  move to (228,196)             observed drag move; stock sees it too
//  12  move to (240,205)             captured move (demo took capture)
//  14  left release at (240,205)     captured Up; stock must not see it
//  18  move to (100,100)             observer hover again
//  19  left press at (100,100)       short observer press
//  20  left release at (100,100)     short observer release; stock click intact

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
}

fn probe_set_cursor(state: &mut AppState, x: u32, y: u32) {
    state.match_state.input.cursor_x = x as f32;
    state.match_state.input.cursor_y = y as f32;
}

fn probe_move_to(state: &mut AppState, x: u32, y: u32) {
    probe_set_cursor(state, x, y);
    crate::app::input::dispatch::handle_cursor_moved_in_game(state);
    state.platform.window.request_redraw();
}

fn probe_button(state: &mut AppState, x: u32, y: u32, button: MouseButton, pressed: bool) {
    probe_set_cursor(state, x, y);
    crate::app::input::dispatch::handle_mouse_input(
        state,
        button,
        if pressed {
            ElementState::Pressed
        } else {
            ElementState::Released
        },
    );
    state.platform.window.request_redraw();
}

/// Synthetic pointer driver for the C6 real-client evidence run. See the
/// comment above for the deterministic sequence.
pub(crate) fn probe_input(state: &mut AppState) {
    static START: OnceLock<Option<u32>> = OnceLock::new();
    static STEP: AtomicU32 = AtomicU32::new(0);
    // C6's short-click floor is steps 6..8. Long-press/boarding probes end at
    // the captured release; this `-SPAWN`-only switch suppresses that floor.
    static LONG_ONLY: OnceLock<bool> = OnceLock::new();
    let Some(start) = *START.get_or_init(|| env_u32("VERA20K_GESTURE_PROBE_START_FRAME")) else {
        return;
    };
    let long_only = *LONG_ONLY
        .get_or_init(|| env_u32("VERA20K_GESTURE_PROBE_LONG_ONLY").is_some_and(|value| value != 0));
    // Optional evidence-run origin (frame pixels), defaulting to the original
    // (200, 180). The fixed relative drag path below is shifted so a probe can
    // place its press over a fixture's on-screen position. -SPAWN-only, like
    // every other synthetic input above; ordinary launches never read it.
    let origin_x = env_u32("VERA20K_GESTURE_PROBE_ORIGIN_X").unwrap_or(200);
    let origin_y = env_u32("VERA20K_GESTURE_PROBE_ORIGIN_Y").unwrap_or(180);
    let shifted = |x: i64, y: i64| -> (u32, u32) {
        (
            (x - 200 + i64::from(origin_x)).clamp(0, i64::from(u32::MAX)) as u32,
            (y - 180 + i64::from(origin_y)).clamp(0, i64::from(u32::MAX)) as u32,
        )
    };
    if !state.external_launch.is_external()
        || state.frontend.screen != crate::ui::game_screen::GameScreen::InGame
    {
        return;
    }
    // A lent tick owns the live world on the simulation thread. Real window
    // events are held until that tick returns; the synthetic driver must not
    // dispatch into the presentation copy, whose entity store is detached
    // (drawing reads its own frame records). Leave STEP unchanged so the
    // pending step is evaluated again on the next pass.
    if state.match_state.sim_runtime.is_lent() {
        return;
    }
    let Some(frame) = state
        .match_state
        .sim_runtime
        .runtime()
        .map(|runtime| runtime.simulation.session().binary_frame().max(0) as u32)
    else {
        return;
    };
    loop {
        let step = STEP.load(Ordering::Relaxed);
        if long_only && step >= 6 {
            STEP.store(9, Ordering::Relaxed);
            break;
        }
        let (offset, scheduled) = match step {
            0 => (0, "move origin"),
            1 => (1, "left down origin"),
            2 => (3, "move origin+12,6"),
            3 => (5, "move origin+28,16"),
            4 => (12, "move origin+40,25"),
            5 => (14, "left up origin+40,25"),
            6 => (18, "move 100,100"),
            7 => (19, "left down 100,100"),
            8 => (20, "left up 100,100"),
            _ => break,
        };
        if frame < start.saturating_add(offset) {
            break;
        }
        STEP.store(step + 1, Ordering::Relaxed);
        log::info!(
            target: "oreo_ext_gesture",
            "gesture probe step={step} scheduled={} frame={frame} action={scheduled} origin={},{}",
            start.saturating_add(offset),
            origin_x,
            origin_y
        );
        let (press_x, press_y) = shifted(200, 180);
        let (m2_x, m2_y) = shifted(212, 186);
        let (m3_x, m3_y) = shifted(228, 196);
        let (up_x, up_y) = shifted(240, 205);
        match step {
            0 => probe_move_to(state, press_x, press_y),
            1 => probe_button(state, press_x, press_y, MouseButton::Left, true),
            2 => probe_move_to(state, m2_x, m2_y),
            3 => probe_move_to(state, m3_x, m3_y),
            4 => probe_move_to(state, up_x, up_y),
            5 => probe_button(state, up_x, up_y, MouseButton::Left, false),
            6 => probe_move_to(state, 100, 100),
            7 => probe_button(state, 100, 100, MouseButton::Left, true),
            8 => probe_button(state, 100, 100, MouseButton::Left, false),
            _ => break,
        }
        break;
    }
}

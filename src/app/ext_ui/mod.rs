//! Phase B1/B2: real extension UI overlay host for C# (`ExtUiHost`).
//!
//! The managed extension side speaks VUI1 (`UiBridge`); this module owns one
//! retained overlay in the match's real `dialog_ui: vera20k_gui::Gui`:
//!
//! - `host::ExtUiHost` applies validated `Submit` diffs to real `Gui` nodes
//!   under `Layer::Extensions` / `Origin::External(4)`, materializes the
//!   host-owned solid theme, tracks the bridge-only interaction sidecar
//!   (`Clickable`/`Hoverable`/`Focusable` are not `Gui` props), routes
//!   pointer/focus/keyboard input, and builds the overlay's `HudPaint`
//!   instances through `HudPaint::build_from` (the real solid/glyph path).
//!   C4 adds generic local pictures: an `Image` node names a PNG/APNG/WebP
//!   file through `UiProp::Art`; `host::ExtUiImages` resolves it from local
//!   assets only through the shared `render::ui_pictures::UiPictures` atlas
//!   and `HudPaint` emits a textured `Material::Sheet` quad for the node's
//!   rect, source sub-rect, tint and alpha.
//! - The bounded mailbox and strict VUI1 decoder live in the GPU-free core
//!   crate (`crate::util::ext_ui_mailbox`, `crate::util::ext_ui_wire`) so
//!   `sim::ext_native` Host API callbacks never touch `Gui`/render state.
//!
//! Round 61 wires the host into the real client (`Phase B2`):
//!
//! - `render_frame` is called by `App::render_frame` beside
//!   `ui_modules::render_frame` on every pass, even with no wasm modules. It
//!   computes the real active surface (local in-match battlefield page, no
//!   pause/menu/modal/replay/observer/outcome/load) and the frame-pixel
//!   viewport (`RendererState::render_width/height`), then drives
//!   `ExtUiHost::render_frame` against the match's `dialog_ui` and the real
//!   `BitFont`.
//! - The draw pass uploads `ExtUiHost::hud().instances()` to the pooled GPU
//!   buffer `"ext_ui"` (`presentation::render`) and draws its `Solid`/`Glyphs`
//!   and picture `Sheet` runs with `draw_passthrough_range_bound` over the
//!   module overlay and under tooltips/dialogs
//!   (`presentation::render::draw_passes`).
//! - `match_runtime::redraw_gate::StillFrame::Battlefield` carries
//!   `ExtUiHost::picture_key()`, so hover/press/click/toggle repaint while
//!   the simulation still holds still frames.
//! - `pointer_moved` / `pointer_button` / `key_edge` are called from the real
//!   input routes (`input::dispatch`, `input::keyboard`) with frame-pixel
//!   cursor coordinates (`MatchInputState::cursor_position`), before the wasm
//!   modules and game hotkeys, and are inert outside the active surface.
//! - `teardown` clears the overlay at match retirement/world replacement.
//!
//! All trace lines use target `oreo_ext_ui` at `info` and are change-only; a
//! match with no extension overlay emits none.

mod host;
mod images;
mod local_assets;

pub use host::{ExtNodeInfo, ExtUiFrameReport, ExtUiHost, ExtUiKey};
#[cfg(test)]
pub(crate) use images::UiImageStatus;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use vera20k_gui::Gui;
use winit::event::{ElementState, MouseButton};
use winit::keyboard::{Key, NamedKey};

use crate::app::AppState;
use crate::app::match_runtime::state::MatchState;
use crate::util::ext_ui_mailbox::{ExtUiMailbox, mailbox};

#[cfg(all(test, tests_app))]
mod tests;

/// Rounds a frame-pixel cursor coordinate for the hit test; non-finite
/// values (never produced by the cursor owner) map to the origin.
fn pixel(value: f32) -> i32 {
    if value.is_finite() {
        value.round().clamp(i32::MIN as f32, i32::MAX as f32) as i32
    } else {
        0
    }
}

/// Whether the extension overlay surface is live: a local, unpaused
/// in-match battlefield page with no modal, menu, load, exit or outcome over
/// it. Replay playback and watcher/observer sessions are inert.
pub(crate) fn overlay_active(state: &AppState) -> bool {
    use crate::app::input::precedence::{ScreenPage, presented};
    use crate::ui::game_screen::GameScreen;
    if state.frontend.screen != GameScreen::InGame {
        return false;
    }
    let match_state = &state.match_state;
    if match_state.paused()
        || match_state.scenario_exit.is_some()
        || match_state.scenario_outcome.is_some()
        || match_state.scenario_restart_requested
        || match_state.frame_stopped
        || match_state.network_failure.is_some()
        || state.persistence.pending_load.is_some()
        || state.frontend.quit_cascade.is_some()
        || crate::app::App::house_outcome_wait_pending(&match_state.sim_runtime)
        || match_state.match_diagnostics.is_replay_playback()
        || crate::app::match_runtime::watching::active(match_state)
        || state.frontend.replays.playing()
    {
        return false;
    }
    let rules = crate::app::shell_rules::active_rules(
        crate::app::shell_rules::RulesSource::of(
            state.frontend.shell_route,
            &state.frontend.screen,
        ),
        &state.shell_rules,
        &match_state.sim_runtime,
    );
    let (modal, page) = presented(
        &state.platform,
        &state.renderer,
        &state.shell_art,
        &state.frontend,
        &state.movie_player,
        &state.movies,
        match_state,
        rules,
        &state.settings,
        &state.saved_games,
    );
    modal.is_none() && page == ScreenPage::Battlefield
}

/// Once-per-pass render boundary, called by `App::render_frame` beside
/// `ui_modules::render_frame` before the redraw gate and the draw pass, even
/// when the match has no wasm modules. Applies queued VUI1 submits/reset to
/// the real GUI, rebuilds the overlay's `HudPaint` and keeps the mailbox's
/// screen info/generation in step with the real surface.
pub(crate) fn render_frame(state: &mut AppState) {
    probe_input(state);
    let active = overlay_active(state);
    let width = state.renderer.render_width(&state.frontend.screen);
    let height = state.renderer.render_height(&state.frontend.screen);
    // `HudPaint` instances are built in the UI camera's instance space: the
    // vertex shader subtracts `camera.camera_pos` (the frame's clamped world
    // scroll) from every corner, so frame-pixel rects and glyph pens carry
    // that same offset here, exactly like `ui_modules::paint::build`. Raw
    // (0,0)-based screen positions would be moved off screen by the scroll.
    let camera_origin = [
        state.match_state.input.camera_x.round(),
        state.match_state.input.camera_y.round(),
    ];
    let AppState {
        renderer,
        process_assets,
        match_state,
        ..
    } = state;
    let MatchState {
        ext_ui,
        match_presentation,
        ..
    } = match_state;
    let gui = match_presentation.dialog_ui.gui_mut();
    // The managed overlay's `Image` nodes resolve their local picture names
    // through the same interface picture atlas the client modules use: the
    // active mod's files first, then the installation's (local only).
    let assets = process_assets.manager();
    let _ = ext_ui.render_frame_at_loaded(
        gui,
        Some(&renderer.bit_font),
        mailbox(),
        width,
        height,
        camera_origin,
        active,
        |images, names| images.load(&renderer.gpu, &renderer.batch_renderer, assets, names),
    );
}

/// Clears the overlay and returns the mailbox surface to inactive at match
/// retirement or world replacement, so no extension node or pending input
/// survives into the shell or the next match even if no further frame draws.
pub(crate) fn teardown(match_state: &mut MatchState) {
    let mailbox = mailbox();
    let MatchState {
        ext_ui,
        match_presentation,
        ..
    } = match_state;
    let gui = match_presentation.dialog_ui.gui_mut();
    if ext_ui.surface_active() || ext_ui.node_count() > 0 || mailbox.owner().is_some() {
        let _ = ext_ui.render_frame(gui, None, mailbox, 0, 0, false);
    }
}

/// Route pointer motion to the extension overlay unless an in-game chat edit
/// owns the pointer. `chat_editing` is the canonical
/// `MessageList::editing()` state (in a network match that open edit is the
/// `InGameChat` IME target); while it is set the overlay yields any transient
/// hover/press/focus state and is not driven, and `false` is returned so the
/// stock/wasm paths keep their normal order. Once the edit closes, the next
/// move resumes normal overlay hover.
pub(super) fn route_pointer_moved(
    ext_ui: &mut ExtUiHost,
    gui: &mut Gui,
    x: i32,
    y: i32,
    chat_editing: bool,
    mailbox: &ExtUiMailbox,
) -> bool {
    if chat_editing {
        let _ = ext_ui.suspend_pointer(gui, x, y, mailbox);
        return false;
    }
    ext_ui.pointer_moved(gui, x, y, mailbox)
}

/// Route a left pointer button edge to the extension overlay unless an
/// in-game chat edit owns the pointer. While `chat_editing` is set both press
/// and release return `false` without pressing, clicking or focusing overlay
/// nodes; any press the overlay had captured before the edit is cancelled so
/// no stale capture survives to click on a later release. The next press
/// after the edit closes is handled normally.
pub(super) fn route_pointer_button(
    ext_ui: &mut ExtUiHost,
    gui: &mut Gui,
    x: i32,
    y: i32,
    pressed: bool,
    chat_editing: bool,
    mailbox: &ExtUiMailbox,
) -> bool {
    if chat_editing {
        let _ = ext_ui.suspend_pointer(gui, x, y, mailbox);
        return false;
    }
    ext_ui.pointer_button(gui, x, y, pressed, mailbox)
}

/// Pointer motion over the match at the current frame-pixel cursor. Returns
/// whether an interactive extension node lies under the pointer (the wasm
/// module hover is then skipped so it does not highlight through the overlay).
/// While stock in-game chat is editing pointer input belongs to the chat
/// edit, so the overlay neither hovers nor holds captured pointer state.
pub(crate) fn pointer_moved(state: &mut AppState) -> bool {
    let (x, y) = state.match_state.input.cursor_position();
    let (x, y) = (pixel(x), pixel(y));
    let mailbox = mailbox();
    let AppState { match_state, .. } = state;
    let MatchState {
        ext_ui,
        match_presentation,
        ..
    } = match_state;
    let chat_editing = match_presentation.message_list.editing();
    let gui = match_presentation.dialog_ui.gui_mut();
    route_pointer_moved(ext_ui, gui, x, y, chat_editing, mailbox)
}

/// Left button edge at the current frame-pixel cursor. Only the left button
/// reaches the overlay; right/middle/wheel pass through untouched. Returns
/// whether the overlay consumed the edge (a clickable press, or the release
/// of a press it captured). While stock in-game chat is editing pointer input
/// belongs to the chat edit: press and release both return `false` and any
/// captured press is cancelled rather than left stuck.
pub(crate) fn pointer_button(state: &mut AppState, button: MouseButton, pressed: bool) -> bool {
    if button != MouseButton::Left {
        return false;
    }
    let (x, y) = state.match_state.input.cursor_position();
    let (x, y) = (pixel(x), pixel(y));
    let mailbox = mailbox();
    let AppState { match_state, .. } = state;
    let MatchState {
        ext_ui,
        match_presentation,
        ..
    } = match_state;
    let chat_editing = match_presentation.message_list.editing();
    let gui = match_presentation.dialog_ui.gui_mut();
    route_pointer_button(ext_ui, gui, x, y, pressed, chat_editing, mailbox)
}

/// Drop any transient overlay pointer interaction (hover, captured press,
/// keyboard focus/owned key) without emitting a click. C6 capture calls this
/// when the managed gesture service takes the pointer over so the overlay
/// cannot later release a stale press into a click. The overlay is only
/// touched when its surface is live; outside it `suspend_pointer` would be a
/// no-op anyway.
pub(crate) fn cancel_pointer(match_state: &mut MatchState) {
    let (x, y) = match_state.input.cursor_position();
    let (x, y) = (pixel(x), pixel(y));
    let mailbox = mailbox();
    let MatchState {
        ext_ui,
        match_presentation,
        ..
    } = match_state;
    let gui = match_presentation.dialog_ui.gui_mut();
    let _ = ext_ui.suspend_pointer(gui, x, y, mailbox);
}

/// Only these four named keys can ever reach the extension overlay.
fn ext_key(logical: &Key, shift: bool) -> Option<ExtUiKey> {
    match logical {
        // winit has no `BackTab` named key: Shift+Tab arrives as `Tab` with
        // Shift held and maps to the host's backward focus step.
        Key::Named(NamedKey::Tab) => Some(if shift {
            ExtUiKey::BackTab
        } else {
            ExtUiKey::Tab
        }),
        Key::Named(NamedKey::Enter) => Some(ExtUiKey::Enter),
        Key::Named(NamedKey::Escape) => Some(ExtUiKey::Escape),
        _ => None,
    }
}

/// Whether the overlay's surface is live and the host holds extension
/// keyboard mode on a focused node.
///
/// The live surface check is the same [`overlay_active`] gate that drives
/// `surface_active`; reading it here keeps an Escape/pause/menu transition
/// that has not rendered its inactive frame yet from being preempted.
pub(crate) fn keyboard_focus_held(state: &AppState) -> bool {
    let ext_ui = &state.match_state.ext_ui;
    ext_ui.keyboard_active() && ext_ui.focused().is_some() && overlay_active(state)
}

/// Whether an in-game Enter edge belongs to the extension overlay before
/// stock chat sees it.
///
/// Stock chat's pre-hook answers an unmodified Enter (and, in a network
/// match, Enter with Ctrl/Alt) by opening its edit when none is open; it runs
/// before the overlay in the in-game keyboard route. While extension keyboard
/// focus is held and no chat edit is already open, Enter is the focused
/// button's activation key instead. An editing chat keeps Enter (send line),
/// and without extension keyboard focus stock chat keeps it unchanged. Only
/// Enter is arbitrated here: Tab/BackTab/Escape/typed keys and every other
/// chat key keep their existing order.
pub(crate) fn enter_preempts_chat(
    logical: &Key,
    chat_editing: bool,
    keyboard_focus_held: bool,
) -> bool {
    matches!(logical, Key::Named(NamedKey::Enter)) && !chat_editing && keyboard_focus_held
}

/// Keyboard edge from the real in-match route after chat/pause filters and
/// before game hotkeys. Maps only Tab/BackTab/Enter/Escape; the host consumes
/// them only while extension keyboard focus is held. A consumed key's
/// release (and auto-repeat) is consumed too, without another click; every
/// other key returns false untouched.
pub(crate) fn key_edge(
    state: &mut AppState,
    edge: &crate::app::input::keyboard::InGameKeyEdge<'_>,
) -> bool {
    let shift = state.match_state.input.hotkey_modifiers.shift_key();
    let Some(key) = ext_key(edge.logical, shift) else {
        return false;
    };
    let AppState { match_state, .. } = state;
    let MatchState {
        ext_ui,
        match_presentation,
        ..
    } = match_state;
    if !edge.state.is_pressed() {
        return ext_ui.key_release(key);
    }
    if edge.repeat {
        return ext_ui.key_owned(key);
    }
    let gui = match_presentation.dialog_ui.gui_mut();
    ext_ui.key_edge(gui, key, mailbox())
}

// ---------------------------------------------------------------- test probe
//
// Optional `-SPAWN`-only synthetic pointer driver used by the real-client
// evidence runs. It injects through the same app input functions the window
// event handler calls (`dispatch::handle_cursor_moved_in_game` and
// `dispatch::handle_mouse_input`), at frame-pixel coordinates, so hover,
// press capture, click emission and repaint all exercise the production
// routing. Unset variables do nothing; ordinary launches never inject input.

fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
}

fn probe_move(state: &mut AppState, x: u32, y: u32) {
    state.match_state.input.cursor_x = x as f32;
    state.match_state.input.cursor_y = y as f32;
    crate::app::input::dispatch::handle_cursor_moved_in_game(state);
}

/// Synthetic pointer driver for real-client evidence (`-SPAWN` launches only):
///
/// - `VERA20K_UI_PROBE_HOVER_AT_FRAME=<frame>` (optional `_HOVER_X`, `_HOVER_Y`,
///   default 96,125): once, when the simulated frame (`binary_frame`) is at
///   least `<frame>` and an extension overlay is already on the active match
///   surface, moves the frame-pixel cursor there through
///   `dispatch::handle_cursor_moved_in_game`.
/// - `VERA20K_UI_PROBE_CLICK_AT_FRAME=<frame>` (optional `_CLICK_X`, `_CLICK_Y`,
///   default 96,125): once under the same conditions, after any due hover,
///   moves there and sends a real left press then release through
///   `dispatch::handle_mouse_input`.
///
/// Both are independent and compose with `VERA20K_SPAWN_LEAVE_AT_FRAME`. The
/// probe logs `ui probe hover scheduled=.. x=.. y=..` /
/// `ui probe click scheduled=.. x=.. y=..` with the configured frame, never
/// the observed one, so transcripts stay deterministic.
pub(crate) fn probe_input(state: &mut AppState) {
    static HOVER_AT: OnceLock<Option<u32>> = OnceLock::new();
    static CLICK_AT: OnceLock<Option<u32>> = OnceLock::new();
    static HOVER_DONE: AtomicBool = AtomicBool::new(false);
    static CLICK_DONE: AtomicBool = AtomicBool::new(false);
    let (hover_at, click_at) = (
        *HOVER_AT.get_or_init(|| env_u32("VERA20K_UI_PROBE_HOVER_AT_FRAME")),
        *CLICK_AT.get_or_init(|| env_u32("VERA20K_UI_PROBE_CLICK_AT_FRAME")),
    );
    if hover_at.is_none() && click_at.is_none() {
        return;
    }
    if !state.external_launch.is_external()
        || state.match_state.ext_ui.node_count() == 0
        || !state.match_state.ext_ui.surface_active()
    {
        return;
    }
    let Some(frame) = state
        .match_state
        .sim_runtime
        .runtime()
        .map(|runtime| runtime.simulation.session().binary_frame())
    else {
        return;
    };
    if let Some(at) = hover_at
        && !HOVER_DONE.load(Ordering::Relaxed)
        && frame >= at
    {
        HOVER_DONE.store(true, Ordering::Relaxed);
        let x = env_u32("VERA20K_UI_PROBE_HOVER_X").unwrap_or(96);
        let y = env_u32("VERA20K_UI_PROBE_HOVER_Y").unwrap_or(125);
        log::info!(target: "oreo_ext_ui", "ui probe hover scheduled={at} x={x} y={y}");
        probe_move(state, x, y);
        return;
    }
    if let Some(at) = click_at
        && !CLICK_DONE.load(Ordering::Relaxed)
        && frame >= at
    {
        CLICK_DONE.store(true, Ordering::Relaxed);
        let x = env_u32("VERA20K_UI_PROBE_CLICK_X").unwrap_or(96);
        let y = env_u32("VERA20K_UI_PROBE_CLICK_Y").unwrap_or(125);
        log::info!(target: "oreo_ext_ui", "ui probe click scheduled={at} x={x} y={y}");
        probe_move(state, x, y);
        crate::app::input::dispatch::handle_mouse_input(
            state,
            MouseButton::Left,
            ElementState::Pressed,
        );
        crate::app::input::dispatch::handle_mouse_input(
            state,
            MouseButton::Left,
            ElementState::Released,
        );
    }
}

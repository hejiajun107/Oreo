//! Phase B1: real extension UI overlay host for C# (`ExtUiHost`).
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
//! - The bounded mailbox and strict VUI1 decoder live in the GPU-free core
//!   crate (`crate::util::ext_ui_mailbox`, `crate::util::ext_ui_wire`) so
//!   `sim::ext_native` Host API callbacks never touch `Gui`/render state.
//!
//! Round 60 (this module) is headless-tested against real `Gui`/`HudPaint`.
//! Round 61 wires it into `MatchState`, the app frame pass (upload/draw),
//! the redraw gate and the pointer/keyboard call sites:
//! `ExtUiHost::render_frame`, `pointer_moved`, `pointer_button`, `key_edge`
//! and `picture_key` are the intended call surface.

mod host;

pub use host::{ExtNodeInfo, ExtUiFrameReport, ExtUiHost, ExtUiKey};

#[cfg(all(test, tests_app))]
mod tests;

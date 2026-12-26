//! `ExtUiHost`: a retained extension overlay on the real `vera20k_gui::Gui`
//! and `render::hud_paint::HudPaint` (Phase B1, Round 60).
//!
//! The host is app-owned presentation state: it is never part of
//! `Simulation`, snapshots, replay hashes or managed state. Its only input
//! from managed code is the bounded mailbox; its outputs to managed code are
//! ordered 32-byte client events.

use std::cell::Cell;
use std::collections::HashMap;

use vera20k_gui::{Gui, Layer, NodeId, NodeKind, Origin, Prop, Rect, Rgba, Value};

use crate::render::bit_font::BitFont;
use crate::render::hud_paint::{HudPaint, HudSpace, NodeDraw, Picture};
#[cfg(test)]
use crate::render::ui_pictures::UiPictures;
use crate::util::ext_ui_mailbox::{ExtUiMailbox, UiRequest};
use crate::util::ext_ui_wire::{
    UiClientEvent, UiNodeKind, UiProp, UiSubmitFrame, UiSubmitOp, decode_submit_frame,
};

use super::images::ExtUiImages;
#[cfg(test)]
use super::images::UiImageStatus;

/// Origin reserved for the extension overlay. Existing external origins are
/// module=1, map=2, map layout=3; `Origin::External(4)` is next free.
pub const EXT_UI_ORIGIN: Origin = Origin::External(4);

/// Hard cap on live extension nodes (DESIGN §3.2 mailbox/node bounds).
pub const EXT_UI_MAX_NODES: usize = 1024;

/// Level the overlay paints at: above module overlays and below stock
/// tooltips/dialogs/modals.
const EXT_LAYER: Layer = Layer::Extensions;

// Host-owned Phase B1 solid theme (the VUI1 wire carries no template/colors).
// Roles follow the Phase A reference theme; pixels deliberately use the real
// `BitFont` top-left glyph path, not the reference 5x7 preview renderer.
const COLOR_PANEL: Rgba = Rgba(64, 64, 64, 255);
const COLOR_BUTTON_NORMAL: Rgba = Rgba(64, 64, 64, 255);
const COLOR_BUTTON_HOVER: Rgba = Rgba(96, 96, 96, 255);
const COLOR_BUTTON_PRESSED: Rgba = Rgba(32, 32, 32, 255);
const COLOR_BUTTON_DISABLED: Rgba = Rgba(40, 40, 40, 255);
const COLOR_TEXT: Rgba = Rgba(255, 255, 255, 255);
const COLOR_TEXT_DISABLED: Rgba = Rgba(140, 140, 140, 255);

/// Keys the host intercepts only while an extension focus is held (after a
/// press on an extension focusable button). Every other key is never routed
/// here and keeps stock/wasm/game handling unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtUiKey {
    Tab,
    BackTab,
    Enter,
    Escape,
}

impl ExtUiKey {
    fn name(self) -> &'static str {
        match self {
            Self::Tab => "Tab",
            Self::BackTab => "BackTab",
            Self::Enter => "Enter",
            Self::Escape => "Escape",
        }
    }
}

/// Last overlay state written to the change-only `oreo_ext_ui` trace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ExtUiTrace {
    generation: u32,
    nodes: usize,
    runs: usize,
    instances: usize,
}

fn trace_focus(focus: Option<u32>) -> String {
    focus.map_or_else(|| "none".to_owned(), |serial| serial.to_string())
}

/// Read-only view of one extension node's real `NodeId` and bridge sidecar
/// flags, for diagnostics and headless tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtNodeInfo {
    pub node: NodeId,
    pub kind: UiNodeKind,
    pub parent_serial: u32,
    pub clickable: bool,
    pub hoverable: bool,
    pub focusable: bool,
}

/// What one [`ExtUiHost::render_frame`] pass did (for logs/tests/probes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtUiFrameReport {
    pub active: bool,
    pub generation: u32,
    /// Number of Submit frames successfully applied this pass.
    pub applied: usize,
    /// Whether the overlay was cleared this pass (reset, deactivate,
    /// viewport/owner change or quarantine).
    pub cleared: bool,
    pub nodes: usize,
    pub runs: usize,
    pub instances: usize,
}

#[derive(Clone, Debug)]
struct ExtNode {
    node: NodeId,
    kind: UiNodeKind,
    parent_serial: u32,
    clickable: bool,
    hoverable: bool,
    focusable: bool,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    /// The `Art` picture name of an `Image` node; empty draws nothing.
    art: String,
    /// Source rectangle inside the picture in image pixels
    /// (`[left, top, width, height]`); all zero is the whole picture.
    source: [i32; 4],
    /// Packed RGBA multiplier (`0xRRGGBBAA`), white opaque by default.
    tint: [u8; 4],
    /// Child serials in creation order (GUI paint order).
    children: Vec<u32>,
}

impl ExtNode {
    fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.width, self.height)
    }
}

/// Scratch sidecar state for transactional validation of one Submit frame.
#[derive(Clone, Debug)]
struct ScratchNode {
    kind: UiNodeKind,
    parent: u32,
    clickable: bool,
    hoverable: bool,
    focusable: bool,
    rect: [i32; 4],
    source: [i32; 4],
    children: Vec<u32>,
}

/// The real retained overlay + interaction sidecar. See module docs.
pub struct ExtUiHost {
    nodes: HashMap<u32, ExtNode>,
    by_node: HashMap<NodeId, u32>,
    /// Top-level serials in creation order, bottom to top.
    roots: Vec<u32>,
    hovered: Option<u32>,
    pressed: Option<u32>,
    focus: Option<u32>,
    ext_keyboard_active: bool,
    hud: HudPaint,
    revision: u64,
    surface_active: bool,
    width: u32,
    height: u32,
    owner_token: u64,
    generation: u32,
    /// Change-only trace state (logging never alters overlay behaviour).
    trace: ExtUiTrace,
    /// Picture key whose GPU draw was last traced (`Cell`: the draw pass
    /// holds the match state immutably).
    last_drawn_key: Cell<Option<u64>>,
    /// Keyboard key whose press edge the overlay consumed; its matching
    /// release is consumed without calling [`Self::key_edge`] again.
    owned_key: Option<ExtUiKey>,
    /// Local picture names the overlay's `Image` nodes use, resolved through
    /// the shared interface picture atlas; cleared with the overlay.
    images: ExtUiImages,
}

impl Default for ExtUiHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtUiHost {
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            by_node: HashMap::new(),
            roots: Vec::new(),
            hovered: None,
            pressed: None,
            focus: None,
            ext_keyboard_active: false,
            hud: HudPaint::default(),
            revision: 0,
            surface_active: false,
            width: 0,
            height: 0,
            owner_token: 0,
            generation: 0,
            trace: ExtUiTrace::default(),
            last_drawn_key: Cell::new(None),
            owned_key: None,
            images: ExtUiImages::default(),
        }
    }

    // ------------------------------------------------------------ inspection

    /// Current overlay generation (synced from the mailbox at render
    /// boundaries and bumps).
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// Host-local visual revision: bumped on applied ops and real look
    /// changes. Intended for the R61 redraw gate via [`Self::picture_key`].
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the host last observed an active match surface.
    pub fn surface_active(&self) -> bool {
        self.surface_active
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Top-level serials in paint order (bottom to top).
    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    pub fn node_info(&self, serial: u32) -> Option<ExtNodeInfo> {
        self.nodes.get(&serial).map(|n| ExtNodeInfo {
            node: n.node,
            kind: n.kind,
            parent_serial: n.parent_serial,
            clickable: n.clickable,
            hoverable: n.hoverable,
            focusable: n.focusable,
        })
    }

    pub fn hovered(&self) -> Option<u32> {
        self.hovered
    }

    pub fn pressed(&self) -> Option<u32> {
        self.pressed
    }

    pub fn focused(&self) -> Option<u32> {
        self.focus
    }

    pub fn keyboard_active(&self) -> bool {
        self.ext_keyboard_active
    }

    /// The real `HudPaint` instances/runs built by the last
    /// [`Self::render_frame`] with non-empty extension roots.
    pub fn hud(&self) -> &HudPaint {
        &self.hud
    }

    /// Redraw-gate key for the extension overlay: `None` when no extension
    /// roots exist (stock paths must then ignore it); `Some(key)` changes on
    /// every applied submit, look change, hover/press/focus change, viewport
    /// or generation change. Intended for R61's still-frame gate.
    pub fn picture_key(&self) -> Option<u64> {
        if self.roots.is_empty() {
            return None;
        }
        let pack = |value: Option<u32>, shift: u32| u64::from(value.unwrap_or(0)).rotate_left(shift);
        let viewport = (u64::from(self.width) << 32) | u64::from(self.height);
        Some(
            viewport
                ^ (u64::from(self.generation) << 32).rotate_left(7)
                ^ self.revision.rotate_left(13)
                ^ pack(self.hovered, 8)
                ^ pack(self.pressed, 16)
                ^ pack(self.focus, 24)
                ^ 0x9E37_79B9_7F4A_7C15,
        )
    }

    // ----------------------------------------------------------- app boundary

    /// Removes every extension-owned node from the real GUI (through the
    /// reserved origin, leaving stock/wasm/module nodes untouched), drops the
    /// sidecar/interaction state and clears the paint instances.
    pub fn clear(&mut self, gui: &mut Gui) {
        gui.remove_origin(EXT_UI_ORIGIN);
        self.nodes.clear();
        self.by_node.clear();
        self.roots.clear();
        self.hovered = None;
        self.pressed = None;
        self.focus = None;
        self.ext_keyboard_active = false;
        self.owned_key = None;
        self.last_drawn_key.set(None);
        self.hud.clear();
        self.images.clear();
        self.revision = self.revision.wrapping_add(1);
    }

    /// Status of the local picture `name` in this overlay epoch, or `None`
    /// when no `Image` node has named it since the last clear.
    #[cfg(test)]
    pub(crate) fn image_status(&self, name: &str) -> Option<UiImageStatus> {
        self.images.status(name)
    }

    /// Sheet `sheet`'s GPU texture, for the real draw pass.
    pub(crate) fn picture_sheet(
        &self,
        sheet: u16,
    ) -> Option<&crate::render::batch::BatchTexture> {
        self.images.sheet(sheet)
    }

    /// Drops the overlay's picture sheet textures and queues its ready
    /// names for resolution on the replacement graphics device.
    #[cfg_attr(
        not(all(feature = "wasm", target_arch = "wasm32", target_os = "unknown")),
        allow(dead_code, reason = "the browser build alone loses its device")
    )]
    pub(crate) fn forget_pictures(&mut self) {
        self.images.forget_pictures();
    }

    /// Pre-seeds the picture atlas for GPU-free host tests (the GPU loader is
    /// the only production writer).
    #[cfg(test)]
    pub(crate) fn install_test_pictures(&mut self, pictures: UiPictures) {
        *self.images.pictures_mut() = pictures;
    }

    /// Change-only overlay trace on target `oreo_ext_ui`: one
    /// `ui overlay applied gen=.. applied=.. nodes=.. runs=.. instances=..
    /// frame=WxH` line per applied/changed active overlay, and one
    /// `ui overlay cleared gen=.. reason=.. nodes=0` per real clear. A match
    /// with no extension overlay emits neither.
    fn trace_render(
        &mut self,
        report: &ExtUiFrameReport,
        width: u32,
        height: u32,
        clear_reason: Option<&'static str>,
    ) {
        let snapshot = ExtUiTrace {
            generation: report.generation,
            nodes: report.nodes,
            runs: report.runs,
            instances: report.instances,
        };
        if !report.active {
            let was_visible = self.trace.nodes > 0 || self.trace.instances > 0;
            if report.cleared || was_visible {
                log::info!(target: "oreo_ext_ui", 
                    "ui overlay cleared gen={} reason={} nodes=0",
                    report.generation,
                    clear_reason.unwrap_or("inactive")
                );
            }
            self.last_drawn_key.set(None);
            self.trace = snapshot;
            return;
        }
        let changed = report.applied > 0
            || report.cleared
            || snapshot != self.trace;
        if changed
            && (report.applied > 0 || report.nodes > 0 || self.trace.nodes > 0 || report.cleared)
        {
            log::info!(target: "oreo_ext_ui", 
                "ui overlay applied gen={} applied={} nodes={} runs={} instances={} frame={}x{}",
                report.generation,
                report.applied,
                report.nodes,
                report.runs,
                report.instances,
                width,
                height
            );
        }
        if report.cleared {
            log::info!(target: "oreo_ext_ui", 
                "ui overlay cleared gen={} reason={} nodes=0",
                report.generation,
                clear_reason.unwrap_or("reset")
            );
        }
        if report.nodes == 0 {
            self.last_drawn_key.set(None);
        }
        self.trace = snapshot;
    }

    /// Called by the real draw pass after it recorded this overlay's
    /// instances: logs `ui overlay drawn runs=<n> instances=<n>` once per
    /// distinct overlay picture (generation, revision, hover/press/focus,
    /// viewport), not once per presented frame.
    pub fn note_draw_evidence(&self) {
        let runs = self.hud.runs().len();
        let instances = self.hud.instances().len();
        if runs == 0 || instances == 0 {
            return;
        }
        let key = self.picture_key();
        if self.last_drawn_key.get() != key {
            self.last_drawn_key.set(key);
            log::info!(target: "oreo_ext_ui", "ui overlay drawn runs={} instances={}", runs, instances);
        }
    }

    /// Once-per-pass render boundary (to be called by R61's `App::render_frame`
    /// before the redraw-gate decision, next to `ui_modules::render_frame`):
    ///
    /// 1. Tracks surface activation/viewport/owner changes, bumping the
    ///    generation and clearing the overlay when any changes.
    /// 2. Drains the bounded mailbox (owned `Vec` moved out first) and applies
    ///    `Reset`/`Submit` requests in order in one `Gui` transaction each.
    ///    A validation/apply failure clears the overlay, quarantines the UI
    ///    and bumps the generation.
    /// 3. Writes button looks from hover/press/disabled state.
    /// 4. Calls `Gui::layout` for the shared tree only when extension roots
    ///    exist, then builds `HudPaint` from the extension roots alone at
    ///    frame pixels offset by the UI camera's world-space scroll
    ///    (`HudSpace { origin, scale: 1 }`).
    ///
    /// The caller supplies the frame-pixel viewport `width`/`height` (from
    /// `RendererState::render_width/height`) and whether the extension
    /// surface is active (in-match, battlefield page, no pause/modal).
    pub fn render_frame(
        &mut self,
        gui: &mut Gui,
        font: Option<&BitFont>,
        mailbox: &ExtUiMailbox,
        width: u32,
        height: u32,
        active: bool,
    ) -> ExtUiFrameReport {
        self.render_frame_at(gui, font, mailbox, width, height, [0.0; 2], active)
    }

    /// [`Self::render_frame`] in the UI pass's instance space.
    ///
    /// `origin` is the world-space scroll of the UI camera
    /// (`BatchRenderer::ui_camera_uniform().camera_pos`, i.e. the frame's
    /// clamped `camera_x/camera_y`): `HudPaint` adds it to every frame-pixel
    /// rect and glyph pen, exactly as `ui_modules::paint::build` does, so the
    /// vertex shader's `corner - camera.camera_pos` lands the overlay at the
    /// frame pixels (24,72)..(272,180) where the sample authored it. Building
    /// at raw screen coordinates while drawing through `ui_camera_bind_group`
    /// subtracts the scroll a second time and sends every quad off screen.
    pub fn render_frame_at(
        &mut self,
        gui: &mut Gui,
        font: Option<&BitFont>,
        mailbox: &ExtUiMailbox,
        width: u32,
        height: u32,
        origin: [f32; 2],
        active: bool,
    ) -> ExtUiFrameReport {
        self.render_frame_at_loaded(gui, font, mailbox, width, height, origin, active, |_, _| false)
    }

    /// [`Self::render_frame_at`] with a local picture loader: after the
    /// frame's Submit ops are applied, every newly named valid picture is
    /// handed to `load` once (the app passes the shared interface picture
    /// atlas resolver `UiPictures::ask`). A `true` return means the names
    /// were resolved and are classified `Ready`/`Missing`/`Failed`; `false`
    /// keeps them pending for a later frame (no asset manager yet). With the
    /// no-op loader of [`Self::render_frame`] names stay pending, so a
    /// GPU-free host never claims a picture is ready.
    pub(crate) fn render_frame_at_loaded(
        &mut self,
        gui: &mut Gui,
        font: Option<&BitFont>,
        mailbox: &ExtUiMailbox,
        width: u32,
        height: u32,
        origin: [f32; 2],
        active: bool,
        mut load: impl FnMut(&mut ExtUiImages, &[String]) -> bool,
    ) -> ExtUiFrameReport {
        let mut report = ExtUiFrameReport {
            generation: mailbox.generation(),
            ..Default::default()
        };
        let mut clear_reason: Option<&'static str> = None;
        if !active {
            let had_overlay = !self.nodes.is_empty();
            let was_live = self.surface_active || self.owner_token != 0 || mailbox.owner().is_some();
            if had_overlay {
                self.clear(gui);
            } else {
                self.hovered = None;
                self.pressed = None;
                self.focus = None;
                self.ext_keyboard_active = false;
                self.hud.clear();
                self.images.clear();
            }
            self.owned_key = None;
            if was_live {
                let generation = mailbox.bump_generation();
                mailbox.set_screen(0, 0, false, generation);
            } else {
                mailbox.set_screen(0, 0, false, mailbox.generation());
            }
            self.surface_active = false;
            self.width = 0;
            self.height = 0;
            self.owner_token = 0;
            self.generation = mailbox.generation();
            report.generation = self.generation;
            report.cleared = had_overlay;
            self.trace_render(&report, width, height, Some("inactive"));
            return report;
        }

        let owner_now = mailbox.owner().unwrap_or(0);
        let activating = !self.surface_active;
        let dims_changed = self.surface_active && (self.width != width || self.height != height);
        // A first owner claiming an active-but-unowned surface is normal: its
        // queued frames must be applied, not discarded. Only a real change
        // from one previously applied owner (including to none) invalidates
        // the overlay and pending work.
        let owner_changed =
            self.surface_active && self.owner_token != 0 && self.owner_token != owner_now;
        let mut cleared_now = false;
        if activating || dims_changed || owner_changed {
            if !self.nodes.is_empty() {
                self.clear(gui);
                cleared_now = true;
                clear_reason = Some(if activating {
                    "reactivate"
                } else if dims_changed {
                    "viewport"
                } else {
                    "owner"
                });
            } else {
                self.hovered = None;
                self.pressed = None;
                self.focus = None;
                self.ext_keyboard_active = false;
                self.owned_key = None;
                self.hud.clear();
            }
            if dims_changed || owner_changed {
                // Pending frames/input were authored for the old surface or
                // owner; the generation bump makes managed code rebuild the
                // whole tree from its root on the next pump.
                mailbox.discard_queued();
            }
            let generation = mailbox.bump_generation();
            self.generation = generation;
        }
        self.surface_active = true;
        self.width = width;
        self.height = height;
        self.owner_token = owner_now;
        self.generation = mailbox.generation();
        mailbox.set_screen(width, height, true, self.generation);

        if owner_now != 0 {
            let requests = mailbox.take_requests(owner_now);
            for request in requests {
                if mailbox.is_quarantined() {
                    break;
                }
                match request {
                    UiRequest::Reset => {
                        self.clear(gui);
                        cleared_now = true;
                        clear_reason = Some("reset");
                        self.generation = mailbox.bump_generation();
                        mailbox.set_screen(width, height, true, self.generation);
                    }
                    UiRequest::Submit(bytes) => {
                        let outcome = match decode_submit_frame(&bytes) {
                            Ok(frame) => self
                                .apply_submit(gui, &frame, mailbox)
                                .map_err(|error| format!("apply failed: {error}")),
                            Err(error) => Err(format!("decode failed at apply: {error}")),
                        };
                        match outcome {
                            Ok(()) => report.applied += 1,
                            Err(reason) => {
                                if !self.nodes.is_empty() {
                                    self.clear(gui);
                                    cleared_now = true;
                                    clear_reason = Some("apply-failed");
                                }
                                mailbox.quarantine(&reason);
                                self.generation = mailbox.generation();
                                mailbox.set_screen(width, height, true, self.generation);
                                break;
                            }
                        }
                    }
                }
            }
        }
        self.generation = mailbox.generation();
        if mailbox.is_quarantined() && !self.nodes.is_empty() {
            self.clear(gui);
            cleared_now = true;
            clear_reason = Some("apply-failed");
        }
        mailbox.set_screen(width, height, true, self.generation);
        report.generation = self.generation;
        report.cleared = cleared_now;
        report.active = true;

        // Resolve the local pictures this frame's `Image` nodes name before
        // building the paint list; a resolved picture then draws on the same
        // frame that named it. Each name's status is reported once per epoch.
        let pending = self.images.take_pending();
        if !pending.is_empty() {
            if load(&mut self.images, &pending) {
                if self.images.finish_pending(&pending) {
                    self.revision = self.revision.wrapping_add(1);
                }
            } else {
                self.images.requeue_pending(pending);
            }
        }
        if owner_now != 0 {
            for (name_hash, status) in self.images.take_unreported() {
                self.emit(mailbox, UiClientEvent::image_status(name_hash, status));
            }
        }

        if self.roots.is_empty() {
            self.hud.clear();
            self.trace_render(&report, width, height, clear_reason);
            return report;
        }
        self.refresh_looks(gui);
        // Required before `Gui::paint_from`: it reads the last layout's placed
        // rects/visibility/enabled state. Extension nodes carry absolute
        // `Prop::Rect`s; the shared tree's stock/wasm layout is derived state
        // only and is re-derived identically. Only called when ext roots exist.
        let viewport = Rect::new(
            0,
            0,
            width.min(i32::MAX as u32) as i32,
            height.min(i32::MAX as u32) as i32,
        );
        gui.layout(viewport);
        let roots: Vec<NodeId> = self
            .roots
            .iter()
            .filter_map(|serial| self.nodes.get(serial).map(|node| node.node))
            .collect();
        // `HudPaint` draws a picture node's quad from this map: the node's
        // rect stretched over the resolved sheet part, its source sub-rect,
        // tint and alpha. Nodes without a ready picture draw nothing.
        let draws = self.node_draws();
        self.hud.build_from(
            gui,
            Some(&roots),
            HudSpace {
                origin,
                scale: 1.0,
            },
            font,
            |node| draws.get(&node).copied().unwrap_or_default(),
        );
        report.nodes = self.nodes.len();
        report.runs = self.hud.runs().len();
        report.instances = self.hud.instances().len();
        self.trace_render(&report, width, height, clear_reason);
        report
    }

    // -------------------------------------------------------------- input

    /// Pointer motion at frame-pixel `(x, y)`. Never consumes the motion;
    /// updates hover over shown extension `Hoverable` nodes and queues
    /// `Hover(old, 0)` then `Hover(new, 1)` on change. Returns whether any
    /// extension interactive node (hoverable or clickable) lies under the
    /// pointer (R61 may use this to avoid hover-through to wasm modules;
    /// clicks never pass through an extension target because
    /// [`Self::pointer_button`] consumes the press).
    pub fn pointer_moved(
        &mut self,
        gui: &mut Gui,
        x: i32,
        y: i32,
        mailbox: &ExtUiMailbox,
    ) -> bool {
        if !self.surface_active {
            return false;
        }
        let target = gui.top_at(&[EXT_LAYER], x, y, |id| {
            self.by_node
                .get(&id)
                .and_then(|serial| self.nodes.get(serial))
                .is_some_and(|node| node.hoverable)
        });
        let next = target.and_then(|id| self.by_node.get(&id).copied());
        if next != self.hovered {
            let old = self.hovered;
            self.hovered = next;
            if let Some(old) = old {
                self.emit(mailbox, UiClientEvent::hover(old, 0));
                log::info!(target: "oreo_ext_ui", "ui pointer hover serial={old} enter=0 x={x} y={y}");
            }
            if let Some(new) = next {
                self.emit(mailbox, UiClientEvent::hover(new, 1));
                log::info!(target: "oreo_ext_ui", "ui pointer hover serial={new} enter=1 x={x} y={y}");
            }
            self.refresh_looks(gui);
        }
        if next.is_some() {
            return true;
        }
        self.clickable_target(gui, x, y).is_some()
    }

    /// Left pointer button edge at frame-pixel `(x, y)`: `down = true` is a
    /// left press, `down = false` a left release. Call only for the left
    /// button; right/middle/wheel pass through untouched in B1.
    ///
    /// Returns whether the edge was consumed by the extension overlay:
    /// - press on the topmost shown, effectively enabled extension
    ///   `Clickable` node: captures it as pressed, moves focus to it when it
    ///   is a focusable button (`FocusChanged` on change) and consumes;
    /// - press elsewhere: clears extension focus/keyboard mode
    ///   (`FocusChanged(0,0)` only if one was held) and returns false so
    ///   stock/wasm handling sees the press;
    /// - release of a captured press: always consumed; emits `Click` only
    ///   when the pressed node is still the topmost shown enabled `Clickable`
    ///   target under the release point (release-inside), then clears capture;
    /// - release without a captured extension press returns false.
    ///
    /// Hover is updated first from the same coordinates, matching the
    /// reference event order (`Hover` before `FocusChanged`/`Click`).
    pub fn pointer_button(
        &mut self,
        gui: &mut Gui,
        x: i32,
        y: i32,
        down: bool,
        mailbox: &ExtUiMailbox,
    ) -> bool {
        if !self.surface_active {
            return false;
        }
        if down {
            let _ = self.pointer_moved(gui, x, y, mailbox);
            if let Some(target) = self.clickable_target(gui, x, y) {
                self.pressed = Some(target);
                log::info!(target: "oreo_ext_ui", "ui pointer press serial={target} x={x} y={y}");
                if self.is_focus_stop(gui, target) {
                    let changed = self.focus != Some(target);
                    self.focus = Some(target);
                    self.ext_keyboard_active = true;
                    if changed {
                        self.emit(mailbox, UiClientEvent::focus_changed(Some(target)));
                        log::info!(target: "oreo_ext_ui", "ui focus serial={target}");
                    }
                }
                self.refresh_looks(gui);
                return true;
            }
            self.pressed = None;
            self.release_focus(mailbox);
            self.refresh_looks(gui);
            return false;
        }
        let Some(pressed) = self.pressed.take() else {
            let _ = self.pointer_moved(gui, x, y, mailbox);
            return false;
        };
        let _ = self.pointer_moved(gui, x, y, mailbox);
        if self.clickable_target(gui, x, y) == Some(pressed) {
            self.emit(mailbox, UiClientEvent::click(pressed));
            log::info!(target: "oreo_ext_ui", "ui click serial={pressed} x={x} y={y}");
        } else {
            log::info!(target: "oreo_ext_ui", "ui pointer release serial={pressed} click=0 x={x} y={y}");
        }
        self.refresh_looks(gui);
        true
    }

    /// Yields transient pointer interaction while stock in-game chat editing
    /// owns input: emits the hover leave and focus release for state the
    /// overlay actually held, silently drops any captured press (never a
    /// `Click`) and clears any owned key release. No-op while the surface is
    /// inactive. Returns whether any interaction state was held.
    pub fn suspend_pointer(
        &mut self,
        gui: &mut Gui,
        x: i32,
        y: i32,
        mailbox: &ExtUiMailbox,
    ) -> bool {
        if !self.surface_active {
            return false;
        }
        let mut suspended = false;
        if let Some(old) = self.hovered.take() {
            self.emit(mailbox, UiClientEvent::hover(old, 0));
            log::info!(target: "oreo_ext_ui", "ui pointer hover serial={old} enter=0 x={x} y={y}");
            suspended = true;
        }
        if self.pressed.take().is_some() {
            suspended = true;
        }
        let had_focus = self.focus.take().is_some();
        let was_active = std::mem::take(&mut self.ext_keyboard_active);
        if had_focus || was_active {
            self.emit(mailbox, UiClientEvent::focus_changed(None));
            log::info!(target: "oreo_ext_ui", "ui focus serial=none");
            suspended = true;
        }
        if self.owned_key.take().is_some() {
            suspended = true;
        }
        if suspended {
            self.refresh_looks(gui);
        }
        suspended
    }

    /// Keyboard edge while extension keyboard focus is held: only `Tab`
    /// (next focus stop, wrapping), `BackTab` (previous, wrapping), `Enter`
    /// (Click the focused button when still shown/enabled/clickable) and
    /// `Escape` (release focus and keyboard mode, `FocusChanged(0,0)`).
    ///
    /// Returns false without any effect when no extension keyboard focus is
    /// active, so every key keeps stock/wasm/game handling. Only route those
    /// four keys here in R61; any other key is never intercepted.
    pub fn key_edge(&mut self, gui: &mut Gui, key: ExtUiKey, mailbox: &ExtUiMailbox) -> bool {
        if !self.surface_active || !self.ext_keyboard_active {
            return false;
        }
        let Some(focus_serial) = self.focus else {
            self.ext_keyboard_active = false;
            return false;
        };
        if !self.is_focus_stop(gui, focus_serial) {
            self.focus = None;
            self.ext_keyboard_active = false;
            self.emit(mailbox, UiClientEvent::focus_changed(None));
            log::info!(target: "oreo_ext_ui", "ui focus serial=none");
            return false;
        }
        match key {
            ExtUiKey::Enter => {
                let clickable = self.nodes.get(&focus_serial).is_some_and(|node| {
                    node.clickable && gui.enabled(node.node) && gui.shown(node.node)
                });
                if clickable {
                    self.emit(mailbox, UiClientEvent::click(focus_serial));
                    log::info!(target: "oreo_ext_ui", "ui click serial={focus_serial} key=Enter");
                }
                self.owned_key = Some(key);
                log::info!(target: "oreo_ext_ui", 
                    "ui key key={} consumed=1 focus={}",
                    key.name(),
                    trace_focus(self.focus)
                );
                true
            }
            ExtUiKey::Escape => {
                self.focus = None;
                self.ext_keyboard_active = false;
                self.emit(mailbox, UiClientEvent::focus_changed(None));
                self.owned_key = Some(key);
                log::info!(target: "oreo_ext_ui", "ui key key={} consumed=1 focus=none", key.name());
                log::info!(target: "oreo_ext_ui", "ui focus serial=none");
                true
            }
            ExtUiKey::Tab | ExtUiKey::BackTab => {
                let stops = self.focus_stops(gui);
                if stops.is_empty() {
                    let had_focus = self.focus.take().is_some();
                    self.ext_keyboard_active = false;
                    if had_focus {
                        self.emit(mailbox, UiClientEvent::focus_changed(None));
                        log::info!(target: "oreo_ext_ui", "ui focus serial=none");
                    }
                    self.owned_key = Some(key);
                    log::info!(target: "oreo_ext_ui", "ui key key={} consumed=1 focus=none", key.name());
                    return true;
                }
                let index = stops.iter().position(|serial| *serial == focus_serial);
                let next = match (index, key) {
                    (Some(i), ExtUiKey::Tab) => stops[(i + 1) % stops.len()],
                    (Some(i), ExtUiKey::BackTab) => stops[(i + stops.len() - 1) % stops.len()],
                    (None, ExtUiKey::Tab) => stops[0],
                    (None, ExtUiKey::BackTab) => stops[stops.len() - 1],
                    _ => unreachable!(),
                };
                if next != focus_serial {
                    self.focus = Some(next);
                    self.emit(mailbox, UiClientEvent::focus_changed(Some(next)));
                    log::info!(target: "oreo_ext_ui", "ui focus serial={next}");
                }
                self.ext_keyboard_active = true;
                self.owned_key = Some(key);
                log::info!(target: "oreo_ext_ui", 
                    "ui key key={} consumed=1 focus={}",
                    key.name(),
                    trace_focus(self.focus)
                );
                true
            }
        }
    }

    /// Whether `key` is the key whose press edge the overlay consumed and
    /// whose matching release it still owns.
    pub fn key_owned(&self, key: ExtUiKey) -> bool {
        self.owned_key == Some(key)
    }

    /// Consumes the release of a key press [`Self::key_edge`] took: true once
    /// for that key's release, false for every other key. Does not emit any
    /// event of its own.
    pub fn key_release(&mut self, key: ExtUiKey) -> bool {
        if self.owned_key == Some(key) {
            self.owned_key = None;
            true
        } else {
            false
        }
    }

    // ---------------------------------------------------------- input helpers

    /// Topmost shown, effectively enabled extension `Clickable` node at
    /// frame-pixel `(x, y)`.
    fn clickable_target(&self, gui: &Gui, x: i32, y: i32) -> Option<u32> {
        let id = gui.top_at(&[EXT_LAYER], x, y, |id| {
            self.by_node
                .get(&id)
                .and_then(|serial| self.nodes.get(serial))
                .is_some_and(|node| node.clickable)
                && gui.enabled(id)
        })?;
        self.by_node.get(&id).copied()
    }

    /// A focus stop is a live shown, effectively enabled extension node that
    /// is both flagged `Focusable` in the sidecar and button-like
    /// (`UiNodeKind::Button`), matching the Phase A reference host.
    fn is_focus_stop(&self, gui: &Gui, serial: u32) -> bool {
        let Some(node) = self.nodes.get(&serial) else {
            return false;
        };
        node.focusable
            && node.kind == UiNodeKind::Button
            && gui.shown(node.node)
            && gui.enabled(node.node)
            && gui.get(node.node, Prop::Rect).is_ok()
    }

    /// Focus stops in GUI paint order (root creation order, parents before
    /// children, earlier siblings below later ones).
    fn focus_stops(&self, gui: &Gui) -> Vec<u32> {
        self.paint_order()
            .into_iter()
            .filter(|serial| self.is_focus_stop(gui, *serial))
            .collect()
    }

    /// Extension serials in paint order (pre-order over roots and children).
    fn paint_order(&self) -> Vec<u32> {
        let mut order = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<u32> = self.roots.iter().rev().copied().collect();
        while let Some(serial) = stack.pop() {
            let Some(node) = self.nodes.get(&serial) else {
                continue;
            };
            order.push(serial);
            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }
        order
    }

    fn emit(&self, mailbox: &ExtUiMailbox, event: UiClientEvent) {
        if let Some(owner) = mailbox.owner() {
            let _ = mailbox.push_event(owner, event);
        }
    }

    /// Releases extension focus and keyboard mode; queues
    /// `FocusChanged(0,0)` only when some focus/keyboard state was held.
    fn release_focus(&mut self, mailbox: &ExtUiMailbox) {
        let had_focus = self.focus.take().is_some();
        let was_active = std::mem::take(&mut self.ext_keyboard_active);
        if had_focus || was_active {
            self.emit(mailbox, UiClientEvent::focus_changed(None));
            log::info!(target: "oreo_ext_ui", "ui focus serial=none");
        }
    }

    /// Writes each Button's host-owned `Background` from the look precedence
    /// effectively disabled > (pressed && hovered) > hovered > normal. Bumps
    /// the host revision only when a real look changed.
    fn refresh_looks(&mut self, gui: &mut Gui) {
        let mut updates: Vec<(u32, NodeId, Rgba)> = Vec::new();
        for (&serial, node) in &self.nodes {
            if node.kind != UiNodeKind::Button {
                continue;
            }
            let enabled = gui.enabled(node.node);
            let hovered = self.hovered == Some(serial);
            let pressed = self.pressed == Some(serial) && hovered;
            let background = if !enabled {
                COLOR_BUTTON_DISABLED
            } else if pressed {
                COLOR_BUTTON_PRESSED
            } else if hovered {
                COLOR_BUTTON_HOVER
            } else {
                COLOR_BUTTON_NORMAL
            };
            let current = match gui.get(node.node, Prop::Background) {
                Ok(Some(Value::Rgba(color))) => Some(*color),
                _ => None,
            };
            if current != Some(background) {
                updates.push((serial, node.node, background));
            }
        }
        updates.sort_by_key(|(serial, _, _)| *serial);
        let mut changed = false;
        for (_, node, background) in updates {
            if gui.set(node, Prop::Background, Value::Rgba(background)).is_ok() {
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// `HudPaint` extras for every `Image` node with a ready local picture.
    fn node_draws(&self) -> HashMap<NodeId, NodeDraw> {
        let mut draws = HashMap::new();
        for node in self.nodes.values() {
            if let Some(draw) = self.image_draw(node) {
                draws.insert(node.node, draw);
            }
        }
        draws
    }

    /// One `Image` node's picture as a `HudPaint` quad: the node's rect as
    /// the destination size, the source rectangle (image pixels; all zero
    /// is the whole picture, otherwise clipped to it) as the sampled part of
    /// its sheet, the packed RGBA tint as colour and opacity. `None` when
    /// the node is not an image, names nothing, or its name is not `Ready`.
    fn image_draw(&self, ext: &ExtNode) -> Option<NodeDraw> {
        if ext.kind != UiNodeKind::Image || ext.art.is_empty() {
            return None;
        }
        let part = self.images.picture(&ext.art)?;
        let entry = part.entry;
        let [natural_width, natural_height] = entry.pixel_size;
        if !(natural_width > 0.0 && natural_height > 0.0) || ext.width <= 0 || ext.height <= 0 {
            return None;
        }
        let (left, top, width, height) = if ext.source == [0, 0, 0, 0] {
            (0.0f32, 0.0f32, natural_width, natural_height)
        } else {
            let [source_x, source_y, source_width, source_height] = ext.source;
            if source_width <= 0 || source_height <= 0 {
                return None;
            }
            let x0 = (source_x as f32).clamp(0.0, natural_width);
            let y0 = (source_y as f32).clamp(0.0, natural_height);
            let x1 = (source_x as f32 + source_width as f32).clamp(0.0, natural_width);
            let y1 = (source_y as f32 + source_height as f32).clamp(0.0, natural_height);
            if x1 <= x0 || y1 <= y0 {
                return None;
            }
            (x0, y0, x1 - x0, y1 - y0)
        };
        let uv_per_pixel = [
            entry.uv_size[0] / natural_width,
            entry.uv_size[1] / natural_height,
        ];
        let [red, green, blue, alpha] = ext.tint;
        if alpha == 0 {
            return None;
        }
        Some(NodeDraw {
            picture: Some(Picture {
                uv_origin: [
                    entry.uv_origin[0] + left * uv_per_pixel[0],
                    entry.uv_origin[1] + top * uv_per_pixel[1],
                ],
                uv_size: [width * uv_per_pixel[0], height * uv_per_pixel[1]],
                pixel_size: [width, height],
                sheet: Some(part.sheet),
            }),
            picture_size: Some([ext.width as f32, ext.height as f32]),
            picture_alpha: Some(f32::from(alpha) / 255.0),
            tint: Some([
                f32::from(red) / 255.0,
                f32::from(green) / 255.0,
                f32::from(blue) / 255.0,
            ]),
            ..Default::default()
        })
    }

    // ---------------------------------------------------------- apply / diff

    /// Reconciles interaction state after a Submit was applied: hover leave
    /// for a node gone/hidden/no-longer-hoverable, silent press clear for a
    /// gone/hidden/disabled node, and focus clear (+ `FocusChanged(0,0)` when
    /// focus was held) for a node gone/hidden/disabled/no-longer-focusable.
    fn reconcile(&mut self, gui: &mut Gui, mailbox: &ExtUiMailbox) {
        if let Some(serial) = self.hovered {
            let keep = self
                .nodes
                .get(&serial)
                .is_some_and(|node| node.hoverable && gui.shown(node.node));
            if !keep {
                self.hovered = None;
                self.emit(mailbox, UiClientEvent::hover(serial, 0));
            }
        }
        if let Some(serial) = self.pressed {
            let keep = self
                .nodes
                .get(&serial)
                .is_some_and(|node| gui.shown(node.node) && gui.enabled(node.node));
            if !keep {
                self.pressed = None;
            }
        }
        if let Some(serial) = self.focus {
            if !self.is_focus_stop(gui, serial) {
                self.focus = None;
                let was_active = std::mem::take(&mut self.ext_keyboard_active);
                if was_active {
                    self.emit(mailbox, UiClientEvent::focus_changed(None));
                }
            }
        } else {
            self.ext_keyboard_active = false;
        }
        self.refresh_looks(gui);
    }

    /// Validates every op of one decoded Submit frame against a scratch view
    /// of live serials/kinds/parents/limits *before* touching the real GUI.
    /// A failure rejects the whole frame with no `Gui` change.
    fn validate_frame(&self, gui: &Gui, frame: &UiSubmitFrame) -> Result<(), String> {
        let mut scratch: HashMap<u32, ScratchNode> = self
            .nodes
            .iter()
            .map(|(&serial, node)| {
                (
                    serial,
                    ScratchNode {
                        kind: node.kind,
                        parent: node.parent_serial,
                        clickable: node.clickable,
                        hoverable: node.hoverable,
                        focusable: node.focusable,
                        rect: [node.x, node.y, node.width, node.height],
                        source: node.source,
                        children: node.children.clone(),
                    },
                )
            })
            .collect();
        let limit = gui.node_limit();
        let shared_cap = limit - limit.div_ceil(4);
        let mut projected_live = gui.tree().live_count();
        for (index, op) in frame.ops.iter().enumerate() {
            match op {
                UiSubmitOp::Create {
                    serial,
                    parent,
                    kind,
                    init,
                } => {
                    if scratch.contains_key(serial) {
                        return Err(format!("op {index}: create of duplicate serial {serial}"));
                    }
                    if !kind.is_b1_supported() {
                        return Err(format!(
                            "op {index}: node kind {} ({}) is not supported in Phase B1",
                            kind.wire(),
                            kind.name()
                        ));
                    }
                    if *parent != 0 {
                        match scratch.get(parent) {
                            None => {
                                return Err(format!(
                                    "op {index}: parent serial {parent} is not a live extension node"
                                ));
                            }
                            Some(parent_node) if !parent_node.kind.is_container() => {
                                return Err(format!(
                                    "op {index}: parent serial {parent} ({}) is not a container",
                                    parent_node.kind.name()
                                ));
                            }
                            Some(_) => {}
                        }
                    }
                    if scratch.len() >= EXT_UI_MAX_NODES {
                        return Err(format!(
                            "op {index}: extension node limit {EXT_UI_MAX_NODES} exceeded"
                        ));
                    }
                    let next_live = projected_live
                        .checked_add(1)
                        .ok_or_else(|| format!("op {index}: GUI node limit overflow"))?;
                    if next_live > shared_cap {
                        return Err(format!(
                            "op {index}: GUI node limit reached ({shared_cap} shared nodes)"
                        ));
                    }
                    let mut node = ScratchNode {
                        kind: *kind,
                        parent: *parent,
                        clickable: false,
                        hoverable: false,
                        focusable: false,
                        rect: [0, 0, 0, 0],
                        source: [0; 4],
                        children: Vec::new(),
                    };
                    for (prop, value) in init {
                        apply_scratch_numeric(&mut node, *prop, *value)
                            .map_err(|error| format!("op {index}: {error}"))?;
                    }
                    if *parent != 0
                        && let Some(parent_node) = scratch.get_mut(parent)
                    {
                        parent_node.children.push(*serial);
                    }
                    scratch.insert(*serial, node);
                    projected_live = next_live;
                }
                UiSubmitOp::Set {
                    serial,
                    prop,
                    value,
                } => {
                    let node = scratch
                        .get_mut(serial)
                        .ok_or_else(|| format!("op {index}: set targets unknown serial {serial}"))?;
                    apply_scratch_numeric(node, *prop, *value)
                        .map_err(|error| format!("op {index}: {error}"))?;
                }
                UiSubmitOp::SetText { serial, prop, .. } => {
                    if !scratch.contains_key(serial) {
                        return Err(format!(
                            "op {index}: set-text targets unknown serial {serial}"
                        ));
                    }
                    if !prop.is_text() {
                        return Err(format!(
                            "op {index}: property {} is not a text property",
                            prop.wire()
                        ));
                    }
                }
                UiSubmitOp::Remove { serial } => {
                    let Some(node) = scratch.get(serial) else {
                        return Err(format!("op {index}: remove targets unknown serial {serial}"));
                    };
                    let parent = node.parent;
                    let mut stack = vec![*serial];
                    let mut removed = 0usize;
                    while let Some(current) = stack.pop() {
                        if let Some(node) = scratch.remove(&current) {
                            removed += 1;
                            stack.extend(node.children);
                        }
                    }
                    if parent != 0 {
                        if let Some(parent_node) = scratch.get_mut(&parent) {
                            parent_node.children.retain(|child| child != serial);
                        }
                    }
                    projected_live = projected_live.saturating_sub(removed);
                }
            }
        }
        Ok(())
    }

    /// Applies one pre-validated Submit frame to the real `Gui` and sidecar.
    /// Any failure from the GUI itself rejects the state (caller clears the
    /// overlay and quarantines), so no partial frame becomes visible.
    fn apply_submit(
        &mut self,
        gui: &mut Gui,
        frame: &UiSubmitFrame,
        mailbox: &ExtUiMailbox,
    ) -> Result<(), String> {
        self.validate_frame(gui, frame)?;
        for (index, op) in frame.ops.iter().enumerate() {
            match op {
                UiSubmitOp::Create {
                    serial,
                    parent,
                    kind,
                    init,
                } => {
                    let gui_kind = gui_kind(*kind).ok_or_else(|| {
                        format!(
                            "op {index}: node kind {} ({}) is not supported in Phase B1",
                            kind.wire(),
                            kind.name()
                        )
                    })?;
                    let node = if *parent == 0 {
                        gui.create_root(EXT_LAYER, EXT_UI_ORIGIN, gui_kind)
                    } else {
                        let parent_node = self
                            .nodes
                            .get(parent)
                            .map(|node| node.node)
                            .ok_or_else(|| format!("op {index}: missing parent serial {parent}"))?;
                        gui.create_by(gui_kind, Some(parent_node), EXT_UI_ORIGIN)
                    }
                    .map_err(|error| format!("op {index}: GUI refused create: {error:?}"))?;
                    self.nodes.insert(
                        *serial,
                        ExtNode {
                            node,
                            kind: *kind,
                            parent_serial: *parent,
                            clickable: false,
                            hoverable: false,
                            focusable: false,
                            x: 0,
                            y: 0,
                            width: 0,
                            height: 0,
                            art: String::new(),
                            source: [0; 4],
                            tint: [255; 4],
                            children: Vec::new(),
                        },
                    );
                    self.by_node.insert(node, *serial);
                    if *parent == 0 {
                        self.roots.push(*serial);
                    } else if let Some(parent_node) = self.nodes.get_mut(parent) {
                        parent_node.children.push(*serial);
                    }
                    for (prop, value) in init {
                        self.apply_numeric(gui, *serial, *prop, *value)
                            .map_err(|error| format!("op {index}: {error}"))?;
                    }
                    self.apply_theme(gui, *serial, *kind)
                        .map_err(|error| format!("op {index}: {error}"))?;
                    self.revision = self.revision.wrapping_add(1);
                }
                UiSubmitOp::Set {
                    serial,
                    prop,
                    value,
                } => {
                    self.apply_numeric(gui, *serial, *prop, *value)
                        .map_err(|error| format!("op {index}: {error}"))?;
                }
                UiSubmitOp::SetText { serial, prop, text } => {
                    self.apply_text(gui, *serial, *prop, text)
                        .map_err(|error| format!("op {index}: {error}"))?;
                }
                UiSubmitOp::Remove { serial } => {
                    self.remove_tree(gui, *serial)
                        .map_err(|error| format!("op {index}: {error}"))?;
                }
            }
        }
        self.reconcile(gui, mailbox);
        Ok(())
    }

    /// Writes one node's host-owned theme properties (solid colors only).
    fn apply_theme(&self, gui: &mut Gui, serial: u32, kind: UiNodeKind) -> Result<(), String> {
        let node = self
            .nodes
            .get(&serial)
            .ok_or_else(|| format!("theme for missing serial {serial}"))?
            .node;
        match kind {
            UiNodeKind::Panel | UiNodeKind::Dialog => {
                set_prop(gui, node, Prop::Background, Value::Rgba(COLOR_PANEL))?;
            }
            UiNodeKind::Text => {
                set_prop(gui, node, Prop::Color, Value::Rgba(COLOR_TEXT))?;
                set_prop(
                    gui,
                    node,
                    Prop::DisabledColor,
                    Value::Rgba(COLOR_TEXT_DISABLED),
                )?;
            }
            UiNodeKind::Button => {
                set_prop(
                    gui,
                    node,
                    Prop::Background,
                    Value::Rgba(COLOR_BUTTON_NORMAL),
                )?;
                set_prop(gui, node, Prop::Color, Value::Rgba(COLOR_TEXT))?;
                set_prop(
                    gui,
                    node,
                    Prop::DisabledColor,
                    Value::Rgba(COLOR_TEXT_DISABLED),
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_numeric(
        &mut self,
        gui: &mut Gui,
        serial: u32,
        prop: UiProp,
        value: i64,
    ) -> Result<(), String> {
        let node = self
            .nodes
            .get(&serial)
            .ok_or_else(|| format!("set targets unknown serial {serial}"))?
            .node;
        match prop {
            UiProp::X | UiProp::Y | UiProp::Width | UiProp::Height => {
                let value = i32::try_from(value)
                    .map_err(|_| format!("property {} value {value} is outside Int32", prop.wire()))?;
                let ext = self
                    .nodes
                    .get_mut(&serial)
                    .ok_or_else(|| format!("set targets unknown serial {serial}"))?;
                match prop {
                    UiProp::X => ext.x = value,
                    UiProp::Y => ext.y = value,
                    UiProp::Width => ext.width = value,
                    UiProp::Height => ext.height = value,
                    _ => unreachable!(),
                }
                let rect = ext.rect();
                set_prop(gui, node, Prop::Rect, Value::Rect(rect))?;
            }
            UiProp::Visible | UiProp::Enabled => {
                let flag = parse_bool(prop, value)?;
                let gui_prop = if prop == UiProp::Visible {
                    Prop::Visible
                } else {
                    Prop::Enabled
                };
                set_prop(gui, node, gui_prop, Value::Bool(flag))?;
            }
            UiProp::Clickable | UiProp::Hoverable | UiProp::Focusable => {
                let flag = parse_bool(prop, value)?;
                let ext = self
                    .nodes
                    .get_mut(&serial)
                    .ok_or_else(|| format!("set targets unknown serial {serial}"))?;
                match prop {
                    UiProp::Clickable => ext.clickable = flag,
                    UiProp::Hoverable => ext.hoverable = flag,
                    UiProp::Focusable => ext.focusable = flag,
                    _ => unreachable!(),
                }
            }
            UiProp::SourceX | UiProp::SourceY | UiProp::SourceWidth | UiProp::SourceHeight => {
                let value = i32::try_from(value)
                    .map_err(|_| format!("property {} value {value} is outside Int32", prop.wire()))?;
                if value < 0 {
                    return Err(format!(
                        "property {} value {value} must not be negative",
                        prop.wire()
                    ));
                }
                let ext = self
                    .nodes
                    .get_mut(&serial)
                    .ok_or_else(|| format!("set targets unknown serial {serial}"))?;
                if ext.kind != UiNodeKind::Image {
                    return Err(format!(
                        "property {} is only valid on Image nodes, serial {serial} is {}",
                        prop.wire(),
                        ext.kind.name()
                    ));
                }
                match prop {
                    UiProp::SourceX => ext.source[0] = value,
                    UiProp::SourceY => ext.source[1] = value,
                    UiProp::SourceWidth => ext.source[2] = value,
                    UiProp::SourceHeight => ext.source[3] = value,
                    _ => unreachable!(),
                }
            }
            UiProp::Tint => {
                let packed = u32::try_from(value)
                    .map_err(|_| format!("property {} value {value} is outside u32", prop.wire()))?;
                let ext = self
                    .nodes
                    .get_mut(&serial)
                    .ok_or_else(|| format!("set targets unknown serial {serial}"))?;
                if ext.kind != UiNodeKind::Image {
                    return Err(format!(
                        "property {} is only valid on Image nodes, serial {serial} is {}",
                        prop.wire(),
                        ext.kind.name()
                    ));
                }
                ext.tint = packed.to_be_bytes();
            }
            UiProp::Name | UiProp::Label | UiProp::Art => {
                return Err(format!(
                    "property {} is text and cannot travel in Create/Set",
                    prop.wire()
                ));
            }
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    fn apply_text(
        &mut self,
        gui: &mut Gui,
        serial: u32,
        prop: UiProp,
        text: &str,
    ) -> Result<(), String> {
        let (node, kind) = {
            let ext = self
                .nodes
                .get(&serial)
                .ok_or_else(|| format!("set-text targets unknown serial {serial}"))?;
            (ext.node, ext.kind)
        };
        if prop == UiProp::Art {
            if kind != UiNodeKind::Image {
                return Err(format!(
                    "property {} (Art) is only valid on Image nodes, serial {serial} is {}",
                    prop.wire(),
                    kind.name()
                ));
            }
            if let Some(ext) = self.nodes.get_mut(&serial) {
                ext.art = text.to_owned();
            }
            // The real Gui carries the name as `Prop::Art`, so its paint list
            // emits `PaintOp::Image` for the node while the name is non-empty;
            // `node_draws` supplies the resolved sheet part to `HudPaint`.
            set_prop(gui, node, Prop::Art, Value::Text(text.to_owned()))?;
            // Request resolution (or the cached status) before reporting.
            let _ = self.images.request(text);
            self.revision = self.revision.wrapping_add(1);
            return Ok(());
        }
        let gui_prop = match prop {
            UiProp::Name => Prop::Name,
            UiProp::Label => Prop::Label,
            _ => {
                return Err(format!(
                    "property {} is numeric and must travel in Set",
                    prop.wire()
                ));
            }
        };
        set_prop(gui, node, gui_prop, Value::Text(text.to_owned()))?;
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    /// Removes one extension node serial and its sidecar descendants from the
    /// real `Gui` (accepting a child serial removes its subtree too).
    fn remove_tree(&mut self, gui: &mut Gui, serial: u32) -> Result<(), String> {
        let Some(ext) = self.nodes.get(&serial) else {
            return Err(format!("remove targets unknown serial {serial}"));
        };
        let node = ext.node;
        let parent_serial = ext.parent_serial;
        let mut stack = vec![serial];
        let mut removed: Vec<(u32, NodeId)> = Vec::new();
        while let Some(current) = stack.pop() {
            if let Some(ext) = self.nodes.get(&current) {
                removed.push((current, ext.node));
                stack.extend(ext.children.iter().copied());
            }
        }
        gui.remove(node)
            .map_err(|error| format!("GUI refused remove of serial {serial}: {error:?}"))?;
        for (removed_serial, removed_node) in removed {
            self.nodes.remove(&removed_serial);
            self.by_node.remove(&removed_node);
        }
        if parent_serial == 0 {
            self.roots.retain(|root| *root != serial);
        } else if let Some(parent) = self.nodes.get_mut(&parent_serial) {
            parent.children.retain(|child| *child != serial);
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }
}

fn set_prop(gui: &mut Gui, node: NodeId, prop: Prop, value: Value) -> Result<(), String> {
    gui.set(node, prop, value)
        .map_err(|error| format!("GUI refused {prop:?}: {error:?}"))
}

fn parse_bool(prop: UiProp, value: i64) -> Result<bool, String> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(format!(
            "property {} expects bool 0 or 1, got {other}",
            prop.wire()
        )),
    }
}

fn apply_scratch_numeric(node: &mut ScratchNode, prop: UiProp, value: i64) -> Result<(), String> {
    match prop {
        UiProp::X | UiProp::Y | UiProp::Width | UiProp::Height => {
            let value = i32::try_from(value)
                .map_err(|_| format!("property {} value {value} is outside Int32", prop.wire()))?;
            match prop {
                UiProp::X => node.rect[0] = value,
                UiProp::Y => node.rect[1] = value,
                UiProp::Width => node.rect[2] = value,
                UiProp::Height => node.rect[3] = value,
                _ => unreachable!(),
            }
        }
        UiProp::Visible | UiProp::Enabled => {
            let _ = parse_bool(prop, value)?;
        }
        UiProp::Clickable | UiProp::Hoverable | UiProp::Focusable => {
            let flag = parse_bool(prop, value)?;
            match prop {
                UiProp::Clickable => node.clickable = flag,
                UiProp::Hoverable => node.hoverable = flag,
                UiProp::Focusable => node.focusable = flag,
                _ => unreachable!(),
            }
        }
        UiProp::SourceX | UiProp::SourceY | UiProp::SourceWidth | UiProp::SourceHeight => {
            let value = i32::try_from(value)
                .map_err(|_| format!("property {} value {value} is outside Int32", prop.wire()))?;
            if value < 0 {
                return Err(format!(
                    "property {} value {value} must not be negative",
                    prop.wire()
                ));
            }
            if node.kind != UiNodeKind::Image {
                return Err(format!(
                    "property {} is only valid on Image nodes, got {}",
                    prop.wire(),
                    node.kind.name()
                ));
            }
            match prop {
                UiProp::SourceX => node.source[0] = value,
                UiProp::SourceY => node.source[1] = value,
                UiProp::SourceWidth => node.source[2] = value,
                UiProp::SourceHeight => node.source[3] = value,
                _ => unreachable!(),
            }
        }
        UiProp::Tint => {
            u32::try_from(value)
                .map_err(|_| format!("property {} value {value} is outside u32", prop.wire()))?;
            if node.kind != UiNodeKind::Image {
                return Err(format!(
                    "property {} is only valid on Image nodes, got {}",
                    prop.wire(),
                    node.kind.name()
                ));
            }
        }
        UiProp::Name | UiProp::Label | UiProp::Art => {
            return Err(format!(
                "property {} is text and cannot travel in Create/Set",
                prop.wire()
            ));
        }
    }
    Ok(())
}

/// GUI node kind for a B1-supported VUI1 kind (Phase B1: Panel, Dialog, Text,
/// Button only; every other valid kind is rejected as Unsupported).
fn gui_kind(kind: UiNodeKind) -> Option<NodeKind> {
    match kind {
        UiNodeKind::Panel => Some(NodeKind::Panel),
        UiNodeKind::Dialog => Some(NodeKind::Dialog),
        UiNodeKind::Text => Some(NodeKind::Text),
        UiNodeKind::Button => Some(NodeKind::Button),
        UiNodeKind::Image => Some(NodeKind::Image),
        _ => None,
    }
}

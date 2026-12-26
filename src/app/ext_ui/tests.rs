//! Headless Phase B1 host tests against the real `Gui`/`HudPaint`/`BitFont`
//! types (CPU only: no GPU, window or audio).

use super::{
    ExtUiHost, ExtUiKey, UiImageStatus, enter_preempts_chat, route_pointer_button,
    route_pointer_moved,
};
use crate::render::bit_font::BitFont;
use crate::render::bit_font::tests::make_test_font;
use crate::render::hud_paint::{HudPaint, HudSpace, Material, NodeDraw};
use crate::render::sidebar_chrome::SidebarChromeEntry;
use crate::render::ui_pictures::{SheetPart, UiPictures};
use crate::util::ext_ui_mailbox::{
    EXT_UI_MAX_PENDING_FRAMES, ExtUiMailbox, UI_STATUS_DISABLED, UI_STATUS_INVALID_ARGUMENT,
    UI_STATUS_LIMIT, UI_STATUS_OK, UI_STATUS_REFUSED, UI_STATUS_VERSION_MISMATCH,
};
use crate::util::ext_ui_wire::{
    UI_EVENT_IMAGE_STATUS, UI_FRAME_HEADER_SIZE, UI_IMAGE_STATUS_FAILED, UI_IMAGE_STATUS_INVALID,
    UI_IMAGE_STATUS_MISSING, UI_IMAGE_STATUS_READY, UiClientEvent, UiNodeKind, UiProp,
    decode_events_frame, ui_image_name_hash, ui_node_reference,
};
use vera20k_gui::{
    Gui, Layer, NodeId, NodeKind, Origin, PaintOp, Prop, Rect, Rgba, Value,
};

const TOKEN: u64 = 0x7001;
const TOKEN2: u64 = 0x7002;

const INITIAL: &[u8] = include_bytes!("../../../../artifacts/ui-headless/ui-headless-submit-initial.vui");
const TOGGLED: &[u8] = include_bytes!("../../../../artifacts/ui-headless/ui-headless-submit-toggled.vui");
const MULTI: &[u8] = include_bytes!("../../../../artifacts/ui-headless/ui-headless-multi-initial.vui");
const EVENTS_CLICK: &[u8] = include_bytes!("../../../../artifacts/ui-headless/ui-headless-events-click.vui");

const PANEL: Rgba = Rgba(64, 64, 64, 255);
const BUTTON_NORMAL: Rgba = Rgba(64, 64, 64, 255);
const BUTTON_HOVER: Rgba = Rgba(96, 96, 96, 255);
const BUTTON_PRESSED: Rgba = Rgba(32, 32, 32, 255);
const BUTTON_DISABLED: Rgba = Rgba(40, 40, 40, 255);
const TEXT: Rgba = Rgba(255, 255, 255, 255);
const TEXT_DISABLED: Rgba = Rgba(140, 140, 140, 255);

/// A test-only VUI1 Submit encoder for custom scenarios (the production path
/// only decodes managed wire bytes).
struct SubmitBuilder {
    body: Vec<u8>,
    count: u32,
}

impl SubmitBuilder {
    fn new() -> Self {
        Self {
            body: Vec::new(),
            count: 0,
        }
    }

    fn create(
        mut self,
        serial: u32,
        parent: u32,
        kind: UiNodeKind,
        init: &[(UiProp, i64)],
    ) -> Self {
        self.body.extend_from_slice(&1u16.to_le_bytes());
        self.body.extend_from_slice(&serial.to_le_bytes());
        self.body.extend_from_slice(&parent.to_le_bytes());
        self.body.extend_from_slice(&kind.wire().to_le_bytes());
        self.body
            .extend_from_slice(&(init.len() as u16).to_le_bytes());
        for (prop, value) in init {
            self.body.extend_from_slice(&prop.wire().to_le_bytes());
            self.body.extend_from_slice(&value.to_le_bytes());
        }
        self.count += 1;
        self
    }

    fn set(mut self, serial: u32, prop: UiProp, value: i64) -> Self {
        self.body.extend_from_slice(&2u16.to_le_bytes());
        self.body.extend_from_slice(&serial.to_le_bytes());
        self.body.extend_from_slice(&prop.wire().to_le_bytes());
        self.body.extend_from_slice(&value.to_le_bytes());
        self.count += 1;
        self
    }

    fn set_text(mut self, serial: u32, prop: UiProp, text: &str) -> Self {
        self.body.extend_from_slice(&3u16.to_le_bytes());
        self.body.extend_from_slice(&serial.to_le_bytes());
        self.body.extend_from_slice(&prop.wire().to_le_bytes());
        self.body
            .extend_from_slice(&(text.len() as u32).to_le_bytes());
        self.body.extend_from_slice(text.as_bytes());
        self.count += 1;
        self
    }

    fn remove(mut self, serial: u32) -> Self {
        self.body.extend_from_slice(&4u16.to_le_bytes());
        self.body.extend_from_slice(&serial.to_le_bytes());
        self.count += 1;
        self
    }

    fn build(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(UI_FRAME_HEADER_SIZE + self.body.len());
        out.extend_from_slice(b"VUI1");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&99i64.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.body);
        out
    }
}

fn geometry(x: i64, y: i64, w: i64, h: i64) -> Vec<(UiProp, i64)> {
    vec![
        (UiProp::X, x),
        (UiProp::Y, y),
        (UiProp::Width, w),
        (UiProp::Height, h),
        (UiProp::Visible, 1),
        (UiProp::Enabled, 1),
    ]
}

fn button_init(x: i64, y: i64, w: i64, h: i64, enabled: bool) -> Vec<(UiProp, i64)> {
    let mut init = geometry(x, y, w, h);
    init.extend_from_slice(&[
        (UiProp::Enabled, i64::from(enabled)),
        (UiProp::Clickable, 1),
        (UiProp::Hoverable, 1),
        (UiProp::Focusable, 1),
    ]);
    init
}

fn test_font() -> BitFont {
    // Every printable ASCII glyph is present so real BitFont shaping emits one
    // normal (non-missing) glyph per character and keeps the node's tint.
    let glyphs: Vec<(u16, u32)> = (0x20u16..0x7F).map(|codepoint| (codepoint, 4)).collect();
    make_test_font(&glyphs, 3)
}

fn setup() -> (ExtUiMailbox, ExtUiHost, Gui) {
    let mailbox = ExtUiMailbox::new();
    mailbox.register_runtime(TOKEN);
    mailbox.register_runtime(TOKEN2);
    (mailbox, ExtUiHost::new(), Gui::new(4096))
}

fn render(
    host: &mut ExtUiHost,
    gui: &mut Gui,
    font: &BitFont,
    mailbox: &ExtUiMailbox,
) -> super::ExtUiFrameReport {
    host.render_frame(gui, Some(font), mailbox, 240, 120, true)
}

/// Polls every queued event in batches through the two-call Host API shape,
/// returning the raw VUI1 Events frames.
fn poll_frames(mailbox: &ExtUiMailbox, token: u64) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    loop {
        // SAFETY: null out with zero cap is the documented size query; it
        // writes nothing.
        let required = unsafe { mailbox.ui_poll_input(token, std::ptr::null_mut(), 0) };
        if required <= 0 {
            assert_eq!(required, 0, "poll failed with {required}");
            return frames;
        }
        let mut buffer = vec![0u8; required as usize];
        // SAFETY: `buffer` is writable for exactly `required` bytes, which is
        // the capacity passed; the mailbox writes at most that many bytes.
        let got = unsafe { mailbox.ui_poll_input(token, buffer.as_mut_ptr(), buffer.len() as u32) };
        assert_eq!(got, required);
        frames.push(buffer);
    }
}

fn poll(mailbox: &ExtUiMailbox, token: u64) -> Vec<UiClientEvent> {
    let mut events = Vec::new();
    for frame in poll_frames(mailbox, token) {
        let (_, mut decoded) = decode_events_frame(&frame).expect("valid Events frame");
        events.append(&mut decoded);
    }
    events
}

#[test]
fn golden_initial_and_toggled_apply_to_real_gui_and_paint_through_hud_paint() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    let first = render(&mut host, &mut gui, &font, &mailbox);
    assert!(first.active);
    assert_eq!(first.generation, 1);
    assert_eq!(first.nodes, 0);
    assert_eq!(first.runs, 0);
    let info = mailbox.ui_screen_info(TOKEN).unwrap();
    assert!(info.active);
    assert_eq!((info.width, info.height, info.generation), (240, 120, 1));
    // Before an owner is claimed both registered runtimes see the active surface.
    assert!(mailbox.ui_screen_info(TOKEN2).unwrap().active);

    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 3);
    assert_eq!(report.runs, 4);
    assert_eq!(report.instances, 14);
    assert!(!report.cleared);
    assert_eq!(report.generation, 1);
    assert_eq!(host.roots(), &[1]);
    assert_eq!(gui.roots(Layer::Extensions).len(), 1);
    let root = host.node_info(1).unwrap();
    assert_eq!(root.kind, UiNodeKind::Panel);
    assert_eq!(gui.layer(root.node), Ok(Layer::Extensions));
    assert_eq!(gui.origin(root.node), Ok(Origin::External(4)));
    assert_eq!(gui.roots(Layer::Extensions), &[root.node]);
    let title = host.node_info(2).unwrap();
    let button = host.node_info(3).unwrap();
    assert_eq!(title.kind, UiNodeKind::Text);
    assert_eq!(title.parent_serial, 1);
    assert!(!title.clickable && !title.hoverable && !title.focusable);
    assert_eq!(button.kind, UiNodeKind::Button);
    assert!(button.clickable && button.hoverable && button.focusable);
    assert!(gui.shown(button.node) && gui.enabled(button.node));

    // Real Gui props materialized from the wire + host-owned theme.
    assert_eq!(
        gui.get(root.node, Prop::Rect),
        Ok(Some(&Value::Rect(Rect::new(0, 0, 240, 120))))
    );
    assert_eq!(
        gui.get(root.node, Prop::Background),
        Ok(Some(&Value::Rgba(PANEL)))
    );
    assert_eq!(
        gui.get(root.node, Prop::Name),
        Ok(Some(&Value::Text("panel".into())))
    );
    assert_eq!(
        gui.get(title.node, Prop::Label),
        Ok(Some(&Value::Text("Shield".into())))
    );
    assert_eq!(
        gui.get(title.node, Prop::Color),
        Ok(Some(&Value::Rgba(TEXT)))
    );
    assert_eq!(
        gui.get(title.node, Prop::DisabledColor),
        Ok(Some(&Value::Rgba(TEXT_DISABLED)))
    );
    assert_eq!(
        gui.get(button.node, Prop::Rect),
        Ok(Some(&Value::Rect(Rect::new(20, 52, 100, 32))))
    );
    assert_eq!(
        gui.get(button.node, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_NORMAL)))
    );
    assert_eq!(
        gui.get(button.node, Prop::Label),
        Ok(Some(&Value::Text("Toggle".into())))
    );
    assert_eq!(
        gui.get(button.node, Prop::Name),
        Ok(Some(&Value::Text("button".into())))
    );

    // Real PaintCmd order: panel fill, title text, button fill, button text.
    let mut commands = Vec::new();
    gui.paint(&mut commands);
    assert_eq!(commands.len(), 4);
    assert!(matches!(
        commands[0].op,
        PaintOp::Fill { rect, color } if rect == Rect::new(0, 0, 240, 120) && color == PANEL
    ));
    assert!(matches!(
        commands[1].op,
        PaintOp::Text { rect, key: "Shield", color: Some(TEXT), enabled: true, .. }
            if rect == Rect::new(20, 20, 190, 24)
    ));
    assert!(matches!(
        commands[2].op,
        PaintOp::Fill { rect, color } if rect == Rect::new(20, 52, 100, 32) && color == BUTTON_NORMAL
    ));
    assert!(matches!(
        commands[3].op,
        PaintOp::Text { rect, key: "Toggle", color: Some(TEXT), enabled: true, .. }
            if rect == Rect::new(20, 52, 100, 32)
    ));

    // Real HudPaint builds solid quads for fills and real BitFont glyph runs
    // for the title and the button caption, in paint order.
    assert_eq!(
        host.hud().runs(),
        [
            (Material::Solid, 0..1),
            (Material::Glyphs, 1..7),
            (Material::Solid, 7..8),
            (Material::Glyphs, 8..14),
        ]
    );
    let instances = host.hud().instances();
    assert_eq!(instances.len(), 14);
    assert_eq!(instances[0].position, [0.0, 0.0]);
    assert_eq!(instances[0].size, [240.0, 120.0]);
    for channel in 0..3 {
        assert!((instances[0].tint[channel] - 64.0 / 255.0).abs() < 1e-6);
    }
    assert!((instances[0].alpha - 1.0).abs() < 1e-6);
    assert_eq!(instances[7].position, [20.0, 52.0]);
    assert_eq!(instances[7].size, [100.0, 32.0]);
    for channel in 0..3 {
        assert!((instances[7].tint[channel] - 64.0 / 255.0).abs() < 1e-6);
    }
    // Captions are literal top-left glyph runs at each node rect's origin.
    assert_eq!(instances[1].position, [20.0, 20.0]);
    assert_eq!(instances[8].position, [20.0, 52.0]);
    for channel in 0..3 {
        assert!((instances[1].tint[channel] - 1.0).abs() < 1e-6);
    }

    // Toggled: one SetText diff through the managed wire toggles only the
    // button caption on the next render; the panel/title/nodes stay put.
    let root_node = root.node;
    assert_eq!(mailbox.ui_submit(TOKEN, TOGGLED), UI_STATUS_OK);
    let toggled = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(toggled.applied, 1);
    assert_eq!(toggled.nodes, 3);
    assert_eq!(toggled.runs, 4);
    assert_eq!(toggled.instances, 15); // "Shield" 6 + "Toggled" 7 + 2 fills
    assert_eq!(host.roots(), &[1]);
    assert_eq!(host.node_info(1).unwrap().node, root_node);
    assert_eq!(
        gui.get(button.node, Prop::Label),
        Ok(Some(&Value::Text("Toggled".into())))
    );
    assert_eq!(
        gui.get(title.node, Prop::Label),
        Ok(Some(&Value::Text("Shield".into())))
    );
    let mut commands = Vec::new();
    gui.paint(&mut commands);
    assert!(commands.iter().any(|command| matches!(
        command.op,
        PaintOp::Text { key: "Toggled", rect, .. } if rect == Rect::new(20, 52, 100, 32)
    )));
    assert!(!commands
        .iter()
        .any(|command| matches!(command.op, PaintOp::Text { key: "Toggle", .. })));
    assert_eq!(
        host.hud().runs(),
        [
            (Material::Solid, 0..1),
            (Material::Glyphs, 1..7),
            (Material::Solid, 7..8),
            (Material::Glyphs, 8..15),
        ]
    );
}

#[test]
fn multi_fixture_applies_four_nodes_and_six_paint_commands() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, MULTI), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 4);
    assert_eq!(report.runs, 6);
    // Fills: panel, button, button; glyphs: "Shield"(6), "Toggle"(6), "HOLD"(4).
    assert_eq!(report.instances, 3 + 6 + 6 + 4);
    assert_eq!(host.roots(), &[1]);
    for serial in [3, 4] {
        let info = host.node_info(serial).unwrap();
        assert_eq!(info.kind, UiNodeKind::Button);
        assert_eq!(info.parent_serial, 1);
        assert!(info.clickable && info.hoverable && info.focusable);
    }
    let mut commands = Vec::new();
    gui.paint(&mut commands);
    let keys: Vec<&str> = commands
        .iter()
        .filter_map(|command| match command.op {
            PaintOp::Text { key, .. } => Some(key),
            _ => None,
        })
        .collect();
    assert_eq!(keys, ["Shield", "Toggle", "HOLD"]);
    let fills: Vec<Rect> = commands
        .iter()
        .filter_map(|command| match command.op {
            PaintOp::Fill { rect, .. } => Some(rect),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        [
            Rect::new(0, 0, 240, 120),
            Rect::new(20, 52, 100, 32),
            Rect::new(140, 52, 80, 32),
        ]
    );
}

#[test]
fn hover_press_release_inside_activates_click_and_updates_looks_and_glyphs() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    let button = host.node_info(3).unwrap().node;
    let handle = ui_node_reference(3);
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Move onto the button: Hover enter once; motion is not consumed.
    assert!(host.pointer_moved(&mut gui, 30, 60, &mailbox));
    assert_eq!(host.hovered(), Some(3));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::hover(3, 1)]);
    // Repeated motion over the same node emits nothing.
    assert!(host.pointer_moved(&mut gui, 31, 61, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());
    // Moving onto the non-interactive panel does not hover anything.
    assert!(!host.pointer_moved(&mut gui, 5, 5, &mailbox));
    assert_eq!(host.hovered(), None);
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::hover(3, 0)]);
    assert!(host.pointer_moved(&mut gui, 30, 60, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::hover(3, 1)]);

    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 0);
    assert_eq!(
        gui.get(button, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_HOVER)))
    );
    assert!((host.hud().instances()[7].tint[0] - 96.0 / 255.0).abs() < 1e-6);

    // Press: captured, focus moves to the focusable button, pressed look.
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert_eq!(host.pressed(), Some(3));
    assert_eq!(host.focused(), Some(3));
    assert!(host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(Some(3))]
    );
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 0);
    assert_eq!(
        gui.get(button, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_PRESSED)))
    );
    assert!((host.hud().instances()[7].tint[0] - 32.0 / 255.0).abs() < 1e-6);

    // Release inside: Click on the exact 32-byte record shape shared with the
    // Phase A events-click golden fixture, capture cleared, hover look back.
    assert!(host.pointer_button(&mut gui, 35, 64, false, &mailbox));
    assert_eq!(host.pressed(), None);
    assert_eq!(host.hovered(), Some(3));
    assert_eq!(host.focused(), Some(3));
    let frames = poll_frames(&mailbox, TOKEN);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].len(), 52);
    // The mailbox numbers event frames from 0; the golden fixture used frame 4.
    assert_eq!(&frames[0][..8], &EVENTS_CLICK[..8]);
    assert_eq!(frames[0][16..], EVENTS_CLICK[16..]);
    let (_, click_events) = decode_events_frame(&frames[0]).unwrap();
    assert_eq!(
        click_events,
        vec![UiClientEvent {
            kind: 0,
            source: 0,
            reference: handle,
            id: -1,
            value: -1,
        }]
    );
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(
        gui.get(button, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_HOVER)))
    );
    assert!((host.hud().instances()[7].tint[0] - 96.0 / 255.0).abs() < 1e-6);

    // A release with no captured press is not consumed and emits no Click.
    assert!(!host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Exact rect boundary: (119, 83) is the last inside pixel of
    // Rect(20, 52, 100, 32); (120, 60) and (20, 84) miss.
    assert!(host.pointer_moved(&mut gui, 119, 83, &mailbox));
    assert!(!host.pointer_moved(&mut gui, 120, 83, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::hover(3, 0)]);
    assert!(!host.pointer_moved(&mut gui, 20, 84, &mailbox));
    assert!(host.pointer_moved(&mut gui, 20, 52, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::hover(3, 1)]);
    // Press inside, release outside the button (but still inside the panel):
    // the release is consumed for the captured press, yet no Click fires.
    assert!(host.pointer_button(&mut gui, 119, 83, true, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty(), "already focused: no duplicate FocusChanged");
    assert!(host.pointer_button(&mut gui, 120, 60, false, &mailbox));
    assert_eq!(host.pressed(), None);
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 0)],
        "drag-out release must leave hover but never click"
    );
}

#[test]
fn keyboard_tab_backtab_enter_escape_only_while_extension_focus_is_held() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, MULTI), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    let toggle_handle = ui_node_reference(3);
    let hold_handle = ui_node_reference(4);

    // Before a click on an extension button every key falls through untouched.
    for key in [ExtUiKey::Tab, ExtUiKey::BackTab, ExtUiKey::Enter, ExtUiKey::Escape] {
        assert!(!host.key_edge(&mut gui, key, &mailbox), "{key:?} before focus");
    }
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Click Toggle: Hover enter, focus acquire, then Click on release-inside.
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert_eq!(host.focused(), Some(3));
    assert!(host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 1), UiClientEvent::focus_changed(Some(3))]
    );
    assert!(host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(3)]);

    // Tab -> next shown enabled focusable button (HOLD), wrapping forward.
    assert!(host.key_edge(&mut gui, ExtUiKey::Tab, &mailbox));
    assert_eq!(host.focused(), Some(4));
    assert!(host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(Some(4))]
    );
    assert_eq!(
        UiClientEvent::focus_changed(Some(4)),
        UiClientEvent {
            kind: 16,
            source: 0,
            reference: hold_handle,
            id: -1,
            value: 1
        }
    );
    // Tab again wraps to Toggle.
    assert!(host.key_edge(&mut gui, ExtUiKey::Tab, &mailbox));
    assert_eq!(host.focused(), Some(3));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(Some(3))]
    );
    // BackTab wraps backwards to HOLD.
    assert!(host.key_edge(&mut gui, ExtUiKey::BackTab, &mailbox));
    assert_eq!(host.focused(), Some(4));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(Some(4))]
    );
    // Enter activates the focused button with the same Click event, no focus change.
    assert!(host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert_eq!(host.focused(), Some(4));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(4)]);
    assert_eq!(
        UiClientEvent::click(4),
        UiClientEvent {
            kind: 0,
            source: 0,
            reference: hold_handle,
            id: -1,
            value: -1
        }
    );
    // Focus alone does not change button looks; the pointer still hovers Toggle.
    render(&mut host, &mut gui, &font, &mailbox);
    let toggle = host.node_info(3).unwrap().node;
    let hold = host.node_info(4).unwrap().node;
    assert_eq!(
        gui.get(toggle, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_HOVER)))
    );
    assert_eq!(
        gui.get(hold, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_NORMAL)))
    );

    // Escape releases focus + keyboard mode and emits FocusChanged(0,0).
    assert!(host.key_edge(&mut gui, ExtUiKey::Escape, &mailbox));
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent {
            kind: 16,
            source: 0,
            reference: 0,
            id: -1,
            value: 0,
        }]
    );
    for key in [ExtUiKey::Tab, ExtUiKey::BackTab, ExtUiKey::Enter, ExtUiKey::Escape] {
        assert!(!host.key_edge(&mut gui, key, &mailbox), "{key:?} after Escape");
    }
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Click HOLD: pointer leaves Toggle, enters HOLD, focus moves to HOLD.
    assert!(host.pointer_button(&mut gui, 150, 60, true, &mailbox));
    assert_eq!(host.focused(), Some(4));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![
            UiClientEvent::hover(3, 0),
            UiClientEvent::hover(4, 1),
            UiClientEvent::focus_changed(Some(4)),
        ]
    );
    assert!(host.pointer_button(&mut gui, 150, 60, false, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(4)]);

    // A press outside any extension clickable target returns false (stock/wasm
    // sees it) and clears extension focus with FocusChanged(0,0).
    assert!(!host.pointer_button(&mut gui, 5, 100, true, &mailbox));
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![
            UiClientEvent::hover(4, 0),
            UiClientEvent::focus_changed(None),
        ]
    );
    assert!(!host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());
    assert_eq!(toggle_handle, ui_node_reference(3));
}

#[test]
fn tab_skips_disabled_hidden_and_non_button_nodes_and_reconcile_clears_focus() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    let frame = SubmitBuilder::new()
        .create(1, 0, UiNodeKind::Panel, &geometry(0, 0, 240, 120))
        .create(2, 1, UiNodeKind::Button, &button_init(10, 10, 50, 24, true))
        .set_text(2, UiProp::Label, "A")
        .create(3, 1, UiNodeKind::Button, &button_init(70, 10, 50, 24, false))
        .set_text(3, UiProp::Label, "B")
        .create(4, 1, UiNodeKind::Button, &button_init(130, 10, 50, 24, true))
        .set(4, UiProp::Visible, 0)
        .set_text(4, UiProp::Label, "C")
        .create(
            5,
            1,
            UiNodeKind::Button,
            &button_init(10, 50, 50, 24, true),
        )
        .set_text(5, UiProp::Label, "D")
        .create(6, 1, UiNodeKind::Text, &{
            let mut init = geometry(70, 50, 50, 24);
            init.extend_from_slice(&[
                (UiProp::Clickable, 1),
                (UiProp::Hoverable, 1),
                (UiProp::Focusable, 1),
            ]);
            init
        })
        .set_text(6, UiProp::Label, "note")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 6);

    // A is the only clickable focusable button reachable at (15, 15); B is
    // disabled, C hidden, and serial 6 is a Text (not a focus-stop kind).
    assert!(host.pointer_button(&mut gui, 15, 15, true, &mailbox));
    assert_eq!(host.focused(), Some(2));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(2, 1), UiClientEvent::focus_changed(Some(2))]
    );
    assert!(host.pointer_button(&mut gui, 15, 15, false, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(2)]);
    // Tab skips B (disabled), C (hidden) and Text, landing on D.
    assert!(host.key_edge(&mut gui, ExtUiKey::Tab, &mailbox));
    assert_eq!(host.focused(), Some(5));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(Some(5))]
    );
    // Tab wraps back to A; BackTab goes to D again.
    assert!(host.key_edge(&mut gui, ExtUiKey::Tab, &mailbox));
    assert_eq!(host.focused(), Some(2));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::focus_changed(Some(2))]);
    assert!(host.key_edge(&mut gui, ExtUiKey::BackTab, &mailbox));
    assert_eq!(host.focused(), Some(5));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::focus_changed(Some(5))]);
    // Enter on D emits one Click; serial 4 (hidden) cannot be focused by pointer.
    assert!(host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(5)]);
    assert!(host.pointer_button(&mut gui, 80, 60, true, &mailbox));
    assert_eq!(host.focused(), Some(5), "press on non-focusable Text leaves focus");
    assert!(host.pointer_button(&mut gui, 80, 60, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).contains(&UiClientEvent::click(6)));

    // Disabling the focused button via Submit clears focus and emits
    // FocusChanged(0,0); subsequent keys fall through to the game.
    let disable = SubmitBuilder::new()
        .set(5, UiProp::Enabled, 0)
        .set_text(5, UiProp::Label, "D")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &disable), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(None)]
    );
    for key in [ExtUiKey::Tab, ExtUiKey::BackTab, ExtUiKey::Enter, ExtUiKey::Escape] {
        assert!(!host.key_edge(&mut gui, key, &mailbox));
    }
    let d = host.node_info(5).unwrap().node;
    assert_eq!(
        gui.get(d, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_DISABLED)))
    );
    // Re-enabled D can be focused and activated again by pointer.
    let enable = SubmitBuilder::new().set(5, UiProp::Enabled, 1).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &enable), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert!(host.pointer_button(&mut gui, 15, 60, true, &mailbox));
    assert_eq!(host.focused(), Some(5));
    assert!(host.pointer_button(&mut gui, 15, 60, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).contains(&UiClientEvent::click(5)));
}

#[test]
fn hover_and_focus_reconcile_after_hide_disable_and_remove() {
    let font = test_font();

    // Case 1: hide the hovered, pressed, focused button.
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 1), UiClientEvent::focus_changed(Some(3))]
    );
    let hide = SubmitBuilder::new().set(3, UiProp::Visible, 0).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &hide), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 3);
    assert_eq!(report.runs, 2, "hidden button contributes no paint commands");
    assert_eq!(report.instances, 7, "panel fill + title glyphs only");
    assert_eq!(host.hovered(), None);
    assert_eq!(host.pressed(), None);
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 0), UiClientEvent::focus_changed(None)]
    );
    assert!(!host.pointer_button(&mut gui, 30, 60, false, &mailbox), "capture was cleared");
    assert!(!host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Case 2: remove the pressed/focused button; releasing afterwards is not
    // consumed and emits no Click. Recreating the serial under the same root
    // works on the next submit.
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 1), UiClientEvent::focus_changed(Some(3))]
    );
    let remove = SubmitBuilder::new().remove(3).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &remove), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 2);
    assert_eq!(host.roots(), &[1]);
    assert_eq!(host.node_info(3), None);
    assert_eq!(report.runs, 2);
    assert_eq!(report.instances, 7);
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 0), UiClientEvent::focus_changed(None)]
    );
    assert!(!host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());
    // Same serial recreated in the same parent; old events have been drained.
    let recreate = SubmitBuilder::new()
        .create(3, 1, UiNodeKind::Button, &button_init(20, 52, 100, 32, true))
        .set_text(3, UiProp::Label, "Again")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &recreate), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 3);
    assert!(host.node_info(3).is_some());
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert!(host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    let events = poll(&mailbox, TOKEN);
    assert!(events.contains(&UiClientEvent::click(3)));
    assert!(events.contains(&UiClientEvent::focus_changed(Some(3))));

    // Case 3: disable while pressed/focused: pressed is cleared silently,
    // focus clears with FocusChanged(0,0), the button paints disabled colors,
    // and neither pointer nor keyboard can activate or focus it.
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    let _ = poll(&mailbox, TOKEN);
    let disable = SubmitBuilder::new().set(3, UiProp::Enabled, 0).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &disable), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(host.pressed(), None);
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert_eq!(host.hovered(), Some(3), "disabled hoverable nodes still hover");
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::focus_changed(None)]);
    let button = host.node_info(3).unwrap().node;
    assert_eq!(
        gui.get(button, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_DISABLED)))
    );
    let mut commands = Vec::new();
    gui.paint(&mut commands);
    assert!(matches!(
        commands[3].op,
        PaintOp::Text { key: "Toggle", color: Some(TEXT_DISABLED), enabled: false, .. }
    ));
    assert!((host.hud().instances()[7].tint[0] - 40.0 / 255.0).abs() < 1e-6);
    assert!((host.hud().instances()[8].tint[0] - 140.0 / 255.0).abs() < 1e-6);
    assert!(!host.pointer_button(&mut gui, 30, 60, false, &mailbox), "no captured press");
    assert!(!host.pointer_button(&mut gui, 30, 60, true, &mailbox), "disabled clickable misses");
    assert!(!host.key_edge(&mut gui, ExtUiKey::Tab, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());
    // Moving away still emits Hover leave for the disabled hoverable node.
    assert!(!host.pointer_moved(&mut gui, 5, 5, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::hover(3, 0)]);
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(
        gui.get(button, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_DISABLED)))
    );
    // Re-enable: normal look and a fresh press/release clicks again.
    let enable = SubmitBuilder::new().set(3, UiProp::Enabled, 1).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &enable), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(
        gui.get(button, Prop::Background),
        Ok(Some(&Value::Rgba(BUTTON_NORMAL)))
    );
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert!(host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    let events = poll(&mailbox, TOKEN);
    assert!(events.contains(&UiClientEvent::click(3)));
    assert!(events.contains(&UiClientEvent::focus_changed(Some(3))));
}

#[test]
fn reset_viewport_change_owner_rules_and_deactivation() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(host.node_count(), 3);
    assert_eq!(mailbox.owner(), Some(TOKEN));

    // Another runtime is refused every owner-only operation and cannot see
    // the owned surface as active.
    assert_eq!(mailbox.ui_submit(TOKEN2, INITIAL), UI_STATUS_REFUSED);
    assert_eq!(mailbox.ui_reset(TOKEN2), UI_STATUS_REFUSED);
    let other = mailbox.ui_screen_info(TOKEN2).unwrap();
    assert!(!other.active);
    assert_eq!((other.width, other.height), (0, 0));
    assert_eq!(other.generation, 1);

    // Owner reset: pending submits/events are dropped immediately; the app
    // clears the overlay and bumps the generation at the next render boundary.
    assert!(host.pointer_moved(&mut gui, 30, 60, &mailbox));
    assert_eq!(mailbox.pending_events(), 1);
    let queued_before_reset = SubmitBuilder::new().set_text(3, UiProp::Label, "stale").build();
    assert_eq!(mailbox.ui_submit(TOKEN, &queued_before_reset), UI_STATUS_OK);
    assert_eq!(mailbox.ui_reset(TOKEN), UI_STATUS_OK);
    assert_eq!(mailbox.pending_events(), 0);
    assert_eq!(mailbox.ui_screen_info(TOKEN).unwrap().generation, 1);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert!(report.cleared);
    assert_eq!(report.nodes, 0);
    assert_eq!(report.runs, 0);
    assert_eq!(report.instances, 0);
    assert_eq!(report.generation, 2);
    assert!(gui.roots(Layer::Extensions).is_empty());
    assert_eq!(host.roots(), &[] as &[u32]);
    let info = mailbox.ui_screen_info(TOKEN).unwrap();
    assert!(info.active);
    assert_eq!((info.width, info.height, info.generation), (240, 120, 2));
    assert!(!host.pointer_moved(&mut gui, 30, 60, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Fresh generation accepts a full tree again.
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 3);
    assert_eq!(report.generation, 2);

    // Viewport change: bump generation, clear the overlay and discard queued
    // work; publish the new frame-pixel viewport.
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 320, 200, true);
    assert!(report.cleared);
    assert_eq!(report.nodes, 0);
    assert_eq!(report.generation, 3);
    assert_eq!(report.runs, 0);
    let info = mailbox.ui_screen_info(TOKEN).unwrap();
    assert!(info.active);
    assert_eq!((info.width, info.height, info.generation), (320, 200, 3));
    assert!(!host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());
    assert_eq!(mailbox.ui_submit(TOKEN, MULTI), UI_STATUS_OK);
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 320, 200, true);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 4);
    assert_eq!(report.generation, 3);
    assert_eq!(report.runs, 6);

    // Deactivate: overlay cleared, owner dropped, rounded up generation,
    // screen reports inactive zero viewport. Both runtimes see inactive.
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 320, 200, false);
    assert!(report.cleared);
    assert!(!report.active);
    assert_eq!(report.nodes, 0);
    assert_eq!(report.generation, 4);
    assert_eq!(mailbox.owner(), None);
    assert!(gui.roots(Layer::Extensions).is_empty());
    for token in [TOKEN, TOKEN2] {
        let info = mailbox.ui_screen_info(token).unwrap();
        assert!(!info.active);
        assert_eq!((info.width, info.height, info.generation), (0, 0, 4));
    }
    // Repeated inactive frames do not keep bumping the generation.
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 0, 0, false);
    assert_eq!(report.generation, 4);
    assert!(!report.cleared);
    // Reactivate: a new generation; before any owner is claimed either token
    // sees the active surface, and the second token may become the new owner.
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 240, 120, true);
    assert_eq!(report.generation, 5);
    assert!(!report.cleared);
    assert!(mailbox.ui_screen_info(TOKEN2).unwrap().active);
    assert_eq!(mailbox.ui_submit(TOKEN2, MULTI), UI_STATUS_OK);
    assert_eq!(mailbox.owner(), Some(TOKEN2));
    assert!(mailbox.ui_screen_info(TOKEN2).unwrap().active);
    assert!(!mailbox.ui_screen_info(TOKEN).unwrap().active);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 4);
    assert_eq!(report.generation, 5);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_REFUSED);
}

#[test]
fn invalid_wire_never_disturbs_the_overlay_and_is_not_queued() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(host.node_count(), 3);
    let before_key = host.picture_key();

    assert_eq!(mailbox.ui_submit(TOKEN, &[]), UI_STATUS_INVALID_ARGUMENT);
    assert_eq!(mailbox.ui_submit(TOKEN, b"not a frame"), UI_STATUS_INVALID_ARGUMENT);
    let mut wrong_version = INITIAL.to_vec();
    wrong_version[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert_eq!(mailbox.ui_submit(TOKEN, &wrong_version), UI_STATUS_VERSION_MISMATCH);
    let oversized = vec![0u8; 64 * 1024 + 1];
    assert_eq!(mailbox.ui_submit(TOKEN, &oversized), UI_STATUS_LIMIT);
    // Other frame kinds are not Submit frames.
    let paint_frame = include_bytes!("../../../../artifacts/ui-headless/ui-headless-paint-normal.vui");
    assert_eq!(mailbox.ui_submit(TOKEN, paint_frame), UI_STATUS_INVALID_ARGUMENT);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 0);
    assert!(!report.cleared);
    assert_eq!(report.nodes, 3);
    assert_eq!(host.picture_key(), before_key);
    assert!(!mailbox.is_quarantined());
    assert_eq!(mailbox.generation(), 1);
}

#[test]
fn semantic_failure_clears_overlay_quarantines_and_fresh_generation_recovers() {
    let font = test_font();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "unsupported Checkbox kind",
            SubmitBuilder::new()
                .create(4, 1, UiNodeKind::Checkbox, &geometry(10, 10, 20, 20))
                .build(),
        ),
        (
            "duplicate serial",
            SubmitBuilder::new()
                .create(2, 1, UiNodeKind::Panel, &geometry(0, 0, 10, 10))
                .build(),
        ),
        (
            "parent is a non-container Text",
            SubmitBuilder::new()
                .create(4, 2, UiNodeKind::Panel, &geometry(0, 0, 10, 10))
                .build(),
        ),
        (
            "parent serial unknown",
            SubmitBuilder::new()
                .create(4, 99, UiNodeKind::Panel, &geometry(0, 0, 10, 10))
                .build(),
        ),
        (
            "set unknown serial",
            SubmitBuilder::new().set(99, UiProp::X, 3).build(),
        ),
        (
            "set-text unknown serial",
            SubmitBuilder::new().set_text(99, UiProp::Label, "x").build(),
        ),
        (
            "remove unknown serial",
            SubmitBuilder::new().remove(99).build(),
        ),
        (
            "remove with descendants then set stale child",
            SubmitBuilder::new().remove(1).set(3, UiProp::X, 1).build(),
        ),
    ];
    for (name, invalid) in cases {
        let (mailbox, mut host, mut gui) = setup();
        // A stock host node and a wasm-origin overlay node must survive.
        let stock = gui
            .create_root(Layer::Panels, Origin::Host, NodeKind::Panel)
            .unwrap();
        gui.set(stock, Prop::Rect, Value::Rect(Rect::new(0, 0, 240, 120)))
            .unwrap();
        gui.set(stock, Prop::Background, Value::Rgba(Rgba(5, 6, 7, 255)))
            .unwrap();
        let wasm = gui
            .create_root(Layer::Overlay, Origin::External(1), NodeKind::Panel)
            .unwrap();
        gui.set(wasm, Prop::Rect, Value::Rect(Rect::new(0, 0, 10, 10)))
            .unwrap();
        render(&mut host, &mut gui, &font, &mailbox);
        assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK, "{name}");
        render(&mut host, &mut gui, &font, &mailbox);
        assert_eq!(host.node_count(), 3, "{name}");
        assert_eq!(mailbox.generation(), 1, "{name}");

        // The invalid frame is wire-valid, so ui_submit queues it; the failure
        // happens when the app applies it: overlay cleared, generation bumped,
        // quarantine set, stock/wasm nodes untouched.
        assert_eq!(mailbox.ui_submit(TOKEN, &invalid), UI_STATUS_OK, "{name}");
        let report = render(&mut host, &mut gui, &font, &mailbox);
        assert!(report.cleared, "{name}");
        assert_eq!(report.applied, 0, "{name}");
        assert_eq!(report.nodes, 0, "{name}");
        assert_eq!(report.runs, 0, "{name}");
        assert_eq!(report.generation, 2, "{name}");
        assert_eq!(host.node_count(), 0, "{name}");
        assert!(host.roots().is_empty(), "{name}");
        assert!(gui.roots(Layer::Extensions).is_empty(), "{name}");
        assert!(mailbox.is_quarantined(), "{name}");
        assert_eq!(gui.roots(Layer::Panels), &[stock], "{name}");
        assert_eq!(gui.roots(Layer::Overlay), &[wasm], "{name}");
        assert_eq!(
            gui.get(stock, Prop::Background),
            Ok(Some(&Value::Rgba(Rgba(5, 6, 7, 255)))),
            "{name}"
        );
        // Quarantine refuses submits and polls until the owner resets.
        assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_DISABLED, "{name}");
        // SAFETY: null out with zero cap is the documented size query; it
        // writes nothing.
        assert_eq!(
            unsafe { mailbox.ui_poll_input(TOKEN, std::ptr::null_mut(), 0) },
            -UI_STATUS_DISABLED,
            "{name}"
        );
        let info = mailbox.ui_screen_info(TOKEN).unwrap();
        assert!(info.active, "{name}");
        assert_eq!(info.generation, 2, "{name}");
        let report = render(&mut host, &mut gui, &font, &mailbox);
        assert_eq!(report.applied, 0, "{name}");
        assert_eq!(report.nodes, 0, "{name}");
        assert_eq!(report.generation, 2, "{name}");

        // Owner reset clears quarantine and queues Reset; the next boundary
        // bumps generation, and a fresh full tree applies again.
        assert_eq!(mailbox.ui_reset(TOKEN), UI_STATUS_OK, "{name}");
        assert!(!mailbox.is_quarantined(), "{name}");
        let report = render(&mut host, &mut gui, &font, &mailbox);
        assert!(report.cleared, "{name}");
        assert_eq!(report.generation, 3, "{name}");
        assert_eq!(report.nodes, 0, "{name}");
        assert_eq!(mailbox.ui_submit(TOKEN, MULTI), UI_STATUS_OK, "{name}");
        let report = render(&mut host, &mut gui, &font, &mailbox);
        assert_eq!(report.applied, 1, "{name}");
        assert_eq!(report.nodes, 4, "{name}");
        assert_eq!(report.generation, 3, "{name}");
        assert_eq!(gui.roots(Layer::Panels), &[stock], "{name}");
        assert_eq!(gui.roots(Layer::Overlay), &[wasm], "{name}");
        assert_eq!(gui.roots(Layer::Extensions).len(), 1, "{name}");
    }
}

#[test]
fn extension_node_limit_is_enforced_without_partial_apply() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    // 1 root + 1024 children = 1025 creates: one past EXT_UI_MAX_NODES (1024).
    let mut builder = SubmitBuilder::new().create(1, 0, UiNodeKind::Panel, &geometry(0, 0, 240, 120));
    for serial in 2..=1025u32 {
        builder = builder.create(serial, 1, UiNodeKind::Panel, &[]);
    }
    let frame = builder.build();
    assert!(frame.len() <= 64 * 1024, "frame size {}", frame.len());
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert!(!report.cleared, "no overlay existed before the rejected frame");
    assert_eq!(report.applied, 0);
    assert_eq!(host.node_count(), 0);
    assert!(gui.roots(Layer::Extensions).is_empty());
    assert!(mailbox.is_quarantined());
    assert_eq!(mailbox.generation(), 2);
    // Exactly 1024 extension nodes is accepted.
    assert_eq!(mailbox.ui_reset(TOKEN), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    let mut builder = SubmitBuilder::new().create(1, 0, UiNodeKind::Panel, &geometry(0, 0, 240, 120));
    for serial in 2..=1024u32 {
        builder = builder.create(serial, 1, UiNodeKind::Panel, &[]);
    }
    let frame = builder.build();
    assert!(frame.len() <= 64 * 1024);
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 1024);
    assert_eq!(report.runs, 1, "only the 240x120 panel has positive area");
}

#[test]
fn pending_queue_limits_and_event_overflow_quarantine_through_the_mailbox() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    // Fill the frame queue before any render boundary drains it.
    for index in 0..EXT_UI_MAX_PENDING_FRAMES {
        assert_eq!(mailbox.ui_submit(TOKEN, TOGGLED), UI_STATUS_OK, "frame {index}");
    }
    assert_eq!(mailbox.ui_submit(TOKEN, TOGGLED), UI_STATUS_LIMIT);
    assert!(mailbox.is_quarantined());
    assert_eq!(mailbox.generation(), 2, "quarantine bumps the generation immediately");
    assert_eq!(mailbox.pending_requests(), 0, "overflow drops pending frames");
    // The app boundary sees the bumped generation and no queued frames; the
    // overlay is empty, screen information reports the new generation, and
    // the owner can reset and resubmit.
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.generation, 2);
    assert_eq!(report.nodes, 0);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_DISABLED);
    assert_eq!(mailbox.ui_reset(TOKEN), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.generation, 3);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 3);
    assert_eq!(report.generation, 3);

    // Event-queue overflow (the managed side stopped polling): alternating
    // hover enter/leave pushes past the 256-event bound, which quarantines,
    // bumps generation and makes the app clear the overlay.
    let mut flicker = 0usize;
    while !mailbox.is_quarantined() && flicker < 400 {
        let inside = flicker % 2 == 0;
        let x = if inside { 30 } else { 5 };
        host.pointer_moved(&mut gui, x, 60, &mailbox);
        flicker += 1;
    }
    assert!(mailbox.is_quarantined(), "event overflow must quarantine");
    assert_eq!(mailbox.generation(), 4);
    assert_eq!(mailbox.pending_events(), 0);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert!(report.cleared);
    assert_eq!(report.nodes, 0);
    assert_eq!(report.generation, 4);
    assert_eq!(host.node_count(), 0);
    assert!(host.hovered().is_none() && host.pressed().is_none() && host.focused().is_none());
}

#[test]
fn stock_gui_nodes_unrelated_origins_and_stock_paint_are_untouched() {
    let font = test_font();
    let mailbox = ExtUiMailbox::new();
    mailbox.register_runtime(TOKEN);
    let mut host = ExtUiHost::new();
    let mut gui = Gui::new(4096);
    // Stock host panel on Panels and a wasm module overlay on Overlay.
    let stock = gui
        .create_root(Layer::Panels, Origin::Host, NodeKind::Panel)
        .unwrap();
    gui.set(stock, Prop::Rect, Value::Rect(Rect::new(0, 0, 240, 120)))
        .unwrap();
    gui.set(stock, Prop::Background, Value::Rgba(Rgba(12, 34, 56, 200)))
        .unwrap();
    let wasm = gui
        .create_root(Layer::Overlay, Origin::External(1), NodeKind::Panel)
        .unwrap();
    gui.set(wasm, Prop::Rect, Value::Rect(Rect::new(4, 4, 40, 20)))
        .unwrap();
    gui.set(wasm, Prop::Background, Value::Rgba(Rgba(90, 80, 70, 255)))
        .unwrap();
    gui.layout(Rect::new(0, 0, 240, 120));
    // Owned signature: PaintCmd borrows label/art text from `gui`, so keep
    // only Debug text + node ids to compare after later mutable passes.
    let baseline_commands: Vec<(NodeId, String)> = {
        let mut commands = Vec::new();
        gui.paint(&mut commands);
        assert_eq!(commands.len(), 2);
        commands
            .iter()
            .map(|command| (command.node, format!("{:?}", command.op)))
            .collect()
    };
    let baseline_revision = gui.revision();
    let mut stock_hud = HudPaint::default();
    stock_hud.build_from(
        &gui,
        Some(&[stock]),
        HudSpace {
            origin: [0.0, 0.0],
            scale: 1.0,
        },
        Some(&font),
        |_| NodeDraw::default(),
    );
    let baseline_stock: Vec<[f32; 8]> = stock_hud
        .instances()
        .iter()
        .map(|instance| {
            [
                instance.position[0],
                instance.position[1],
                instance.size[0],
                instance.size[1],
                instance.tint[0],
                instance.tint[1],
                instance.tint[2],
                instance.alpha,
            ]
        })
        .collect();
    assert_eq!(baseline_stock.len(), 1);

    // Inactive and active-without-extension renders are no-ops for the stock tree.
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 240, 120, false);
    assert!(!report.active);
    assert_eq!(report.nodes, 0);
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 240, 120, true);
    assert!(report.active);
    assert_eq!(report.generation, 1);
    assert_eq!(report.nodes, 0);
    assert_eq!(report.runs, 0);
    assert_eq!(gui.revision(), baseline_revision);
    assert_eq!(gui.roots(Layer::Panels), &[stock]);
    assert_eq!(gui.roots(Layer::Overlay), &[wasm]);
    assert!(gui.roots(Layer::Extensions).is_empty());
    assert!(host.hud().instances().is_empty());
    assert_eq!(host.picture_key(), None);

    // With the extension overlay present the host HUD contains only extension
    // instances/runs; stock and wasm roots and their paint stay identical.
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    let report = host.render_frame(&mut gui, Some(&font), &mailbox, 240, 120, true);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 3);
    assert_eq!(report.runs, 4);
    assert_eq!(report.instances, 14);
    assert_eq!(gui.roots(Layer::Panels), &[stock]);
    assert_eq!(gui.roots(Layer::Overlay), &[wasm]);
    assert_eq!(gui.roots(Layer::Extensions).len(), 1);
    // Stock nodes' props and layer are unchanged; only the derived layout
    // cache was refreshed for the shared tree.
    assert_eq!(
        gui.get(stock, Prop::Rect),
        Ok(Some(&Value::Rect(Rect::new(0, 0, 240, 120))))
    );
    assert_eq!(
        gui.get(wasm, Prop::Background),
        Ok(Some(&Value::Rgba(Rgba(90, 80, 70, 255))))
    );
    let after_commands: Vec<(NodeId, String)> = {
        let mut commands = Vec::new();
        gui.paint(&mut commands);
        assert_eq!(commands.len(), 6);
        assert_eq!(commands[0].node, stock);
        assert_eq!(commands[1].node, wasm);
        assert!(matches!(
            commands[2].op,
            PaintOp::Fill { rect, color } if rect == Rect::new(0, 0, 240, 120) && color == PANEL
        ));
        commands
            .iter()
            .map(|command| (command.node, format!("{:?}", command.op)))
            .collect()
    };
    assert_eq!(&after_commands[..2], &baseline_commands[..]);
    // The stock subtree built alone is byte-for-byte the baseline HUD.
    let mut after_hud = HudPaint::default();
    after_hud.build_from(
        &gui,
        Some(&[stock]),
        HudSpace {
            origin: [0.0, 0.0],
            scale: 1.0,
        },
        Some(&font),
        |_| NodeDraw::default(),
    );
    let after_stock: Vec<[f32; 8]> = after_hud
        .instances()
        .iter()
        .map(|instance| {
            [
                instance.position[0],
                instance.position[1],
                instance.size[0],
                instance.size[1],
                instance.tint[0],
                instance.tint[1],
                instance.tint[2],
                instance.alpha,
            ]
        })
        .collect();
    assert_eq!(after_stock, baseline_stock);
    assert_eq!(
        host.hud().runs(),
        [
            (Material::Solid, 0..1),
            (Material::Glyphs, 1..7),
            (Material::Solid, 7..8),
            (Material::Glyphs, 8..14),
        ],
        "host HUD paints extension roots only, never the stock/wasm nodes"
    );

    // Clearing the extension origin leaves stock/wasm nodes in place and
    // restores the exact baseline paint list.
    host.clear(&mut gui);
    assert!(gui.roots(Layer::Extensions).is_empty());
    assert_eq!(gui.roots(Layer::Panels), &[stock]);
    assert_eq!(gui.roots(Layer::Overlay), &[wasm]);
    let cleared_commands: Vec<(NodeId, String)> = {
        let mut commands = Vec::new();
        gui.paint(&mut commands);
        assert_eq!(commands.len(), 2);
        commands
            .iter()
            .map(|command| (command.node, format!("{:?}", command.op)))
            .collect()
    };
    assert_eq!(cleared_commands, baseline_commands);
    assert!(host.hud().instances().is_empty());
    assert_eq!(host.picture_key(), None);
}

#[test]
fn topmost_overlapping_extension_node_wins_hit_testing() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    let frame = SubmitBuilder::new()
        .create(1, 0, UiNodeKind::Panel, &geometry(0, 0, 240, 120))
        .create(2, 1, UiNodeKind::Button, &button_init(10, 10, 60, 30, true))
        .set_text(2, UiProp::Label, "Lower")
        .create(3, 1, UiNodeKind::Button, &button_init(30, 20, 60, 30, true))
        .set_text(3, UiProp::Label, "Upper")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    // Overlap region belongs to the later sibling (Upper).
    assert!(host.pointer_button(&mut gui, 40, 25, true, &mailbox));
    assert_eq!(host.focused(), Some(3));
    assert!(host.pointer_button(&mut gui, 40, 25, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).contains(&UiClientEvent::click(3)));
    // Exclusive part of Lower still hits Lower.
    assert!(host.pointer_button(&mut gui, 15, 15, true, &mailbox));
    assert_eq!(host.focused(), Some(2));
    assert!(host.pointer_button(&mut gui, 15, 15, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).contains(&UiClientEvent::click(2)));
    // Hiding Upper exposes Lower under the overlap point.
    let hide_upper = SubmitBuilder::new().set(3, UiProp::Visible, 0).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &hide_upper), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    assert!(host.pointer_button(&mut gui, 40, 25, true, &mailbox));
    assert_eq!(host.focused(), Some(2));
    assert!(host.pointer_button(&mut gui, 40, 25, false, &mailbox));
    assert!(poll(&mailbox, TOKEN).contains(&UiClientEvent::click(2)));
}

#[test]
fn picture_key_tracks_submit_look_and_interaction_and_is_none_when_empty() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    assert_eq!(host.picture_key(), None);
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(host.picture_key(), None, "no extension roots yet");
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    let initial = host.picture_key().expect("overlay present");
    // Re-rendering with no changes keeps the same key (static frame can skip).
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(host.picture_key(), Some(initial));
    // Submitting a diff changes the key.
    assert_eq!(mailbox.ui_submit(TOKEN, TOGGLED), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    let toggled = host.picture_key().unwrap();
    assert_ne!(toggled, initial);
    // Hover/press/focus each change the key; repeated same state does not.
    assert!(host.pointer_moved(&mut gui, 30, 60, &mailbox));
    let hovered = host.picture_key().unwrap();
    assert_ne!(hovered, toggled);
    assert!(host.pointer_moved(&mut gui, 31, 61, &mailbox));
    assert_eq!(host.picture_key(), Some(hovered));
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    let pressed = host.picture_key().unwrap();
    assert_ne!(pressed, hovered);
    assert!(host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    let released = host.picture_key().unwrap();
    assert_ne!(released, pressed);
    assert_eq!(host.picture_key(), Some(released));
    // Escape clears focus (focus/press/hover are part of the key).
    assert!(host.key_edge(&mut gui, ExtUiKey::Escape, &mailbox));
    let escaped = host.picture_key().unwrap();
    assert_ne!(escaped, released);
    // Deactivation removes all roots: None again.
    let _ = host.render_frame(&mut gui, Some(&font), &mailbox, 240, 120, false);
    assert_eq!(host.picture_key(), None);
}

#[test]
fn host_and_mailbox_public_constants_and_status_shapes() {
    // ABI-facing status values used by the Host API callbacks / C# SDK.
    assert_eq!(UI_STATUS_OK, 0);
    assert_eq!(UI_STATUS_INVALID_ARGUMENT, 1);
    assert_eq!(UI_STATUS_REFUSED, 4);
    assert_eq!(UI_STATUS_LIMIT, 6);
    assert_eq!(UI_STATUS_VERSION_MISMATCH, 7);
    assert_eq!(UI_STATUS_DISABLED, 9);
    let mailbox = ExtUiMailbox::new();
    assert_eq!(mailbox.ui_screen_info(TOKEN), Err(UI_STATUS_REFUSED));
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_REFUSED);
    assert_eq!(mailbox.ui_reset(TOKEN), UI_STATUS_REFUSED);
    assert_eq!(
        // SAFETY: null out with zero cap is the documented size query.
        unsafe { mailbox.ui_poll_input(TOKEN, std::ptr::null_mut(), 0) },
        -UI_STATUS_REFUSED
    );
    assert_eq!(
        ui_node_reference(1),
        0x0005_0000_0000_0001,
        "node handle kind 5 in bits 48..52"
    );
    // `ExtUiHost` is app-presentation data: no `Gui` changes before a submit.
    let mut gui = Gui::new(16);
    let revision = gui.revision();
    let mut host = ExtUiHost::new();
    let _ = host.render_frame(&mut gui, Some(&test_font()), &mailbox, 100, 100, true);
    assert_eq!(gui.revision(), revision);
    assert_eq!(host.revision(), 0);
    let _ = HudPaint::default();
}

/// Round 64 keyboard priority: Enter with extension keyboard focus held is
/// the overlay's focused-button activation, not stock chat's open-edit key.
/// Chat that is already editing keeps Enter; no extension focus leaves stock
/// chat untouched; every key other than Enter keeps the existing order.
#[test]
fn enter_preempts_chat_only_with_focus_held_and_no_open_chat_edit() {
    use winit::keyboard::{Key, NamedKey};
    let enter = Key::Named(NamedKey::Enter);
    // The real R63 gap: pointer click established focus serial=3, chat was
    // not editing, and Enter was still sent to chat before ext_ui.
    assert!(enter_preempts_chat(&enter, false, true));
    // Chat already capturing input (an open edit, IME target InGameChat)
    // keeps Enter: it sends the line, and the overlay does not click.
    assert!(!enter_preempts_chat(&enter, true, true));
    // Initial/stock state: no extension keyboard focus, chat keeps Enter.
    assert!(!enter_preempts_chat(&enter, false, false));
    assert!(!enter_preempts_chat(&enter, true, false));
    // Only Enter is reordered; chat's other openers, the overlay's other
    // keys and typed characters are not preempted by this rule.
    for key in [
        Key::Named(NamedKey::Tab),
        Key::Named(NamedKey::Escape),
        Key::Named(NamedKey::Backspace),
        Key::Named(NamedKey::Home),
        Key::Named(NamedKey::End),
        Key::Character("/".into()),
        Key::Character("\\".into()),
        Key::Character("x".into()),
    ] {
        assert!(!enter_preempts_chat(&key, false, true), "{key:?}");
        assert!(!enter_preempts_chat(&key, false, false), "{key:?}");
    }
}

/// The host side of Enter activation on the Toggle that a real pointer press
/// focused: one Click on press, the matching release owned once, then the
/// next press activates again. Escape still releases focus and keyboard mode.
#[test]
fn enter_activates_the_pointer_focused_toggle_once_per_press_and_owns_its_release() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, MULTI), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);

    // Before pointer focus is held, Enter is declined by the overlay (the
    // stock route's chat path is then free to handle it).
    assert!(!host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Real pointer press on Toggle (30,60): hover enter, focus serial 3 and
    // extension keyboard mode; release-inside clicks once.
    assert!(host.pointer_button(&mut gui, 30, 60, true, &mailbox));
    assert_eq!(host.focused(), Some(3));
    assert!(host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 1), UiClientEvent::focus_changed(Some(3))]
    );
    assert!(host.pointer_button(&mut gui, 30, 60, false, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(3)]);

    // Real Enter press: one Click on the still-focused Toggle, no focus change.
    assert!(host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert_eq!(host.focused(), Some(3));
    assert!(host.keyboard_active());
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(3)]);
    assert!(host.key_owned(ExtUiKey::Enter));

    // The matching Enter release is consumed exactly once and emits nothing.
    assert!(host.key_release(ExtUiKey::Enter));
    assert!(!host.key_release(ExtUiKey::Enter));
    assert!(!host.key_owned(ExtUiKey::Enter));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // A second Enter press activates again, then its release is owned too.
    assert!(host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert_eq!(poll(&mailbox, TOKEN), vec![UiClientEvent::click(3)]);
    assert!(host.key_release(ExtUiKey::Enter));

    // Enter never released focus. Escape still does, and then Enter is
    // declined again without any Click.
    assert_eq!(host.focused(), Some(3));
    assert!(host.key_edge(&mut gui, ExtUiKey::Escape, &mailbox));
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::focus_changed(None)]
    );
    assert!(!host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert!(poll(&mailbox, TOKEN).is_empty());
}

/// R85 real-lifecycle fix (§26.4 ChatClick): an open in-game chat edit
/// (`MessageList::editing()`, IME target `InGameChat` in a network match) owns
/// pointer input. Motion and both left-button edges over the overlay button
/// while editing do not hover, capture, focus or click it; once the edit
/// closes, the same coordinates hover/press/release and Click once.
#[test]
fn chat_editing_owns_pointer_and_overlay_resumes_after_edit_closes() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);
    let button = host.node_info(3).expect("button serial");
    assert_eq!(button.kind, UiNodeKind::Button);
    assert!(button.clickable && button.hoverable && button.focusable);

    // Chat edit open: motion over the button center (30,60) is not driven.
    assert!(!route_pointer_moved(
        &mut host, &mut gui, 30, 60, true, &mailbox
    ));
    assert_eq!(host.hovered(), None);
    // Left press/release while editing are declined by the overlay: no
    // capture, focus, keyboard mode or Click event reaches managed code.
    assert!(!route_pointer_button(
        &mut host, &mut gui, 30, 60, true, true, &mailbox
    ));
    assert_eq!(host.pressed(), None);
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    assert!(!route_pointer_button(
        &mut host, &mut gui, 30, 60, false, true, &mailbox
    ));
    assert_eq!(host.pressed(), None);
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Escape closed chat: normal overlay hover, press and release resume and
    // emit exactly one Click for the button.
    assert!(route_pointer_moved(
        &mut host, &mut gui, 30, 60, false, &mailbox
    ));
    assert_eq!(host.hovered(), Some(3));
    assert!(route_pointer_button(
        &mut host, &mut gui, 30, 60, true, false, &mailbox
    ));
    assert_eq!(host.pressed(), Some(3));
    assert_eq!(host.focused(), Some(3));
    assert!(host.keyboard_active());
    assert!(route_pointer_button(
        &mut host, &mut gui, 30, 60, false, false, &mailbox
    ));
    assert_eq!(host.pressed(), None);
    let events = poll(&mailbox, TOKEN);
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == UiClientEvent::click(3))
            .count(),
        1
    );
    assert_eq!(events.last(), Some(&UiClientEvent::click(3)));
}

/// R85 real-lifecycle fix (§26.4 ChatClick): if the overlay captured a press
/// before chat started editing, the release while editing is not routed to
/// the overlay and must not leave a stuck capture/focus or a stale Click for
/// a later release. Hover/focus are yielded once and keyboard focus returns
/// to normal after the edit closes.
#[test]
fn chat_editing_cancels_captured_overlay_press_and_focus_without_stale_click() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(mailbox.ui_submit(TOKEN, INITIAL), UI_STATUS_OK);
    render(&mut host, &mut gui, &font, &mailbox);

    // Overlay press captured before chat opens (for example Backspace opens
    // the edit while the left button is still held on the button).
    assert!(route_pointer_moved(
        &mut host, &mut gui, 30, 60, false, &mailbox
    ));
    assert!(route_pointer_button(
        &mut host, &mut gui, 30, 60, true, false, &mailbox
    ));
    assert_eq!(host.hovered(), Some(3));
    assert_eq!(host.pressed(), Some(3));
    assert_eq!(host.focused(), Some(3));
    assert!(host.keyboard_active());
    let _ = poll(&mailbox, TOKEN);

    // Release while editing: the press is cancelled silently, the held hover
    // and focus/keyboard mode are yielded, and no Click is emitted.
    assert!(!route_pointer_button(
        &mut host, &mut gui, 30, 60, false, true, &mailbox
    ));
    assert_eq!(host.hovered(), None);
    assert_eq!(host.pressed(), None);
    assert_eq!(host.focused(), None);
    assert!(!host.keyboard_active());
    let events = poll(&mailbox, TOKEN);
    assert_eq!(
        events,
        vec![
            UiClientEvent::hover(3, 0),
            UiClientEvent::focus_changed(None),
        ]
    );
    assert!(!events.contains(&UiClientEvent::click(3)));

    // Escape closes chat. A stale release has no capture to complete: it only
    // re-hovers and emits no Click. A fresh press/release clicks once.
    assert!(!route_pointer_button(
        &mut host, &mut gui, 30, 60, false, false, &mailbox
    ));
    assert_eq!(host.pressed(), None);
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::hover(3, 1)]
    );
    assert!(route_pointer_button(
        &mut host, &mut gui, 30, 60, true, false, &mailbox
    ));
    assert_eq!(host.pressed(), Some(3));
    assert_eq!(host.focused(), Some(3));
    assert!(route_pointer_button(
        &mut host, &mut gui, 30, 60, false, false, &mailbox
    ));
    let events = poll(&mailbox, TOKEN);
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == UiClientEvent::click(3))
            .count(),
        1
    );
    assert_eq!(events.last(), Some(&UiClientEvent::click(3)));

    // R63 keyboard activation held before chat opened is also yielded by a
    // pointer event while editing: the owned Enter and focus do not survive,
    // and after the edit closes a new Enter press is not preempted.
    assert!(host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert!(host.key_owned(ExtUiKey::Enter));
    let _ = poll(&mailbox, TOKEN);
    assert!(!route_pointer_moved(
        &mut host, &mut gui, 30, 60, true, &mailbox
    ));
    assert!(!host.key_owned(ExtUiKey::Enter));
    assert!(!host.keyboard_active());
    assert!(!host.key_release(ExtUiKey::Enter));
    assert!(!host.key_edge(&mut gui, ExtUiKey::Enter, &mailbox));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![
            UiClientEvent::hover(3, 0),
            UiClientEvent::focus_changed(None),
        ]
    );
}

// ---------------------------------------------------------------------------
// C4: generic local pictures on managed `Image` nodes
// ---------------------------------------------------------------------------

fn picture_part(sheet: u16) -> SheetPart {
    SheetPart {
        sheet,
        entry: SidebarChromeEntry {
            uv_origin: [0.25, 0.5],
            uv_size: [10.0 / 64.0, 8.0 / 64.0],
            pixel_size: [10.0, 8.0],
        },
    }
}

/// A test atlas that already holds `names` at `part`, as if the GPU loader
/// had decoded them: `UiPictures::with_known` is the shared test seam.
fn known_pictures(names: &[&str], part: SheetPart) -> UiPictures {
    let known: Vec<(&str, SheetPart, [Option<SheetPart>; 3])> =
        names.iter().map(|name| (*name, part, [None; 3])).collect();
    UiPictures::with_known(&known)
}

fn image_init(x: i64, y: i64, w: i64, h: i64) -> Vec<(UiProp, i64)> {
    geometry(x, y, w, h)
}

fn assert_close<const N: usize>(actual: [f32; N], expected: [f32; N], what: &str) {
    for axis in 0..N {
        assert!(
            (actual[axis] - expected[axis]).abs() < 1e-6,
            "{what}: axis {axis} was {} not {}",
            actual[axis],
            expected[axis]
        );
    }
}

/// The smallest C4 vertical slice: a managed `Image` node naming a local
/// picture already in the interface picture atlas becomes a real `Gui`
/// `Image` node with `Art`, and `HudPaint` emits one stretched textured quad
/// on `Material::Sheet` with the node's rect as destination, its source
/// sub-rect as UVs, and its packed tint as colour and opacity. The status
/// event is delivered once per epoch.
#[test]
fn image_node_draws_ready_local_picture_with_rect_source_rect_tint_and_alpha() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();
    let part = picture_part(2);
    host.install_test_pictures(known_pictures(&["panel.png"], part));

    // Create the node and name its picture; the atlas already holds it.
    let frame = SubmitBuilder::new()
        .create(1, 0, UiNodeKind::Image, &image_init(20, 30, 40, 24))
        .set_text(1, UiProp::Art, "Panel.PNG")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!(report.applied, 1);
    assert_eq!(report.nodes, 1);
    assert_eq!(report.runs, 1);
    assert_eq!(report.instances, 1);
    assert_eq!(
        host.hud().runs(),
        [(Material::Sheet(2), 0..1)],
        "the picture samples the shared interface picture sheet"
    );
    let drawn = host.hud().instances()[0];
    assert_eq!(drawn.position, [20.0, 30.0]);
    assert_eq!(drawn.size, [40.0, 24.0], "stretched to the node's rect");
    assert_eq!(drawn.uv_origin, [0.25, 0.5]);
    assert_close(drawn.uv_size, [10.0 / 64.0, 8.0 / 64.0], "uv size");
    assert_eq!(drawn.tint, [1.0, 1.0, 1.0]);
    assert_eq!(drawn.alpha, 1.0);
    assert_eq!(drawn.depth, 0.0);

    // The real Gui node carries the Image kind and the Art name.
    let info = host.node_info(1).expect("node info");
    assert_eq!(info.kind, UiNodeKind::Image);
    match gui.get(info.node, Prop::Art) {
        Ok(Some(Value::Text(art))) => assert_eq!(art, "Panel.PNG"),
        other => panic!("Art text on the Gui node: {other:?}"),
    }
    // Lookup is case-insensitive; status becomes Ready and is reported once.
    assert_eq!(host.image_status("panel.png"), Some(UiImageStatus::Ready));
    assert_eq!(host.image_status("PANEL.PNG"), Some(UiImageStatus::Ready));
    let events = poll(&mailbox, TOKEN);
    assert_eq!(
        events,
        vec![
            UiClientEvent::image_status(
                ui_image_name_hash("panel.png"),
                UI_IMAGE_STATUS_READY
            ),
            // The decoded facts accompany Ready: 10x8, one frame.
            UiClientEvent::image_info(ui_image_name_hash("panel.png"), 10, 8, 1),
        ]
    );
    assert_eq!(events[0].kind, UI_EVENT_IMAGE_STATUS);
    assert_eq!(events[1].kind, crate::util::ext_ui_wire::UI_EVENT_IMAGE_INFO);
    // An unchanged frame redraws the same quad and reports no status again.
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.instances), (0, 1));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // Source sub-rect (2,1,5,4) of the 10x8 picture and a tinted, partly
    // transparent 0xFF804020: UVs move into the sheet, size is still the
    // node rect, tint channels and alpha multiply the picture.
    let frame = SubmitBuilder::new()
        .set(1, UiProp::SourceX, 2)
        .set(1, UiProp::SourceY, 1)
        .set(1, UiProp::SourceWidth, 5)
        .set(1, UiProp::SourceHeight, 4)
        .set(1, UiProp::Tint, 0xFF80_4020)
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.instances), (1, 1));
    let drawn = host.hud().instances()[0];
    let per_pixel = [part.entry.uv_size[0] / 10.0, part.entry.uv_size[1] / 8.0];
    assert_close(
        drawn.uv_origin,
        [
            part.entry.uv_origin[0] + 2.0 * per_pixel[0],
            part.entry.uv_origin[1] + 1.0 * per_pixel[1],
        ],
        "source uv origin",
    );
    assert_close(
        drawn.uv_size,
        [5.0 * per_pixel[0], 4.0 * per_pixel[1]],
        "source uv size",
    );
    assert_eq!(drawn.size, [40.0, 24.0]);
    assert_close(
        drawn.tint,
        [1.0, 128.0 / 255.0, 64.0 / 255.0],
        "tint rgb",
    );
    assert!((drawn.alpha - 32.0 / 255.0).abs() < 1e-6, "alpha {}", drawn.alpha);
    assert!(poll(&mailbox, TOKEN).is_empty(), "status unchanged");

    // A source rect reaching past the picture is clipped to its bounds.
    let frame = SubmitBuilder::new()
        .set(1, UiProp::SourceX, 8)
        .set(1, UiProp::SourceY, 6)
        .set(1, UiProp::SourceWidth, 100)
        .set(1, UiProp::SourceHeight, 100)
        .set(1, UiProp::Tint, 0xFFFF_FFFF)
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let _ = render(&mut host, &mut gui, &font, &mailbox);
    let drawn = host.hud().instances()[0];
    assert_close(
        drawn.uv_origin,
        [
            part.entry.uv_origin[0] + 8.0 * per_pixel[0],
            part.entry.uv_origin[1] + 6.0 * per_pixel[1],
        ],
        "clipped uv origin",
    );
    assert_close(drawn.uv_size, [2.0 * per_pixel[0], 2.0 * per_pixel[1]], "clipped uv size");

    // A fully transparent tint draws no quad but keeps the picture cached.
    let frame = SubmitBuilder::new().set(1, UiProp::Tint, 0xFFFF_FF00).build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.nodes, report.instances, report.runs), (1, 0, 0));
    assert_eq!(host.image_status("panel.png"), Some(UiImageStatus::Ready));

    // Clearing Art empties the Gui Art text: the node paints nothing at all.
    let frame = SubmitBuilder::new().set_text(1, UiProp::Art, "").build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.nodes, report.instances, report.runs), (1, 1, 0, 0));
    match gui.get(info.node, Prop::Art) {
        Ok(Some(Value::Text(art))) => assert!(art.is_empty()),
        other => panic!("cleared Art text on the Gui node: {other:?}"),
    }
    // Naming it again (with the tint restored to white) draws the cached
    // picture with no new status event.
    let frame = SubmitBuilder::new()
        .set_text(1, UiProp::Art, "panel.png")
        .set(1, UiProp::Tint, 0xFFFF_FFFF)
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.instances), (1, 1));
    assert!(poll(&mailbox, TOKEN).is_empty());
    assert_eq!(host.hud().runs(), [(Material::Sheet(2), 0..1)]);
}

/// Names that cannot be drawn fail soft: a malformed local name is Invalid,
/// a valid name with no local file is Missing, a found-but-unusable one is
/// Failed, and a name still awaiting the loader is Pending. All draw nothing
/// (no quad, no run) and report their terminal status once; the overlay stays
/// usable and a Reset unloads the epoch's cache.
#[test]
fn invalid_missing_failed_and_pending_pictures_draw_nothing_and_report_status() {
    let font = test_font();
    let (mailbox, mut host, mut gui) = setup();

    // 1. Invalid name (path traversal): the frame applies, no GPU work is
    // queued, nothing draws, status Invalid is reported.
    let frame = SubmitBuilder::new()
        .create(1, 0, UiNodeKind::Image, &image_init(10, 10, 32, 32))
        .set_text(1, UiProp::Art, "../escape.png")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.nodes, report.instances, report.runs), (1, 1, 0, 0));
    assert_eq!(host.image_status("../escape.png"), Some(UiImageStatus::Invalid));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![UiClientEvent::image_status(
            ui_image_name_hash("../escape.png"),
            UI_IMAGE_STATUS_INVALID
        )]
    );
    // An `Image` with no Art yet is valid and simply draws nothing.
    let frame = SubmitBuilder::new()
        .create(2, 0, UiNodeKind::Image, &image_init(50, 10, 16, 16))
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.nodes, report.instances), (1, 2, 0));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // 2. Valid names with no atlas entry yet stay Pending without a loader;
    // the GPU-free no-op loader never claims they are Ready.
    let frame = SubmitBuilder::new()
        .set_text(1, UiProp::Art, "missing.png")
        .set_text(2, UiProp::Art, "broken.png")
        .build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.nodes, report.instances, report.runs), (1, 2, 0, 0));
    assert_eq!(host.image_status("missing.png"), Some(UiImageStatus::Pending));
    assert_eq!(host.image_status("broken.png"), Some(UiImageStatus::Pending));
    assert!(poll(&mailbox, TOKEN).is_empty(), "pending is an internal state");
    // Still pending on the next frame; nothing is drawn.
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.instances), (0, 0));
    assert_eq!(host.image_status("missing.png"), Some(UiImageStatus::Pending));

    // 3. The loader runs and the shared lookup recorded Missing / Failed:
    // statuses become terminal, nothing draws, both are reported in order.
    host.install_test_pictures(UiPictures::with_failures_for_test(
        &["missing.png"],
        &["broken.png"],
    ));
    let report = host.render_frame_at_loaded(
        &mut gui,
        Some(&font),
        &mailbox,
        240,
        120,
        [0.0; 2],
        true,
        |_images, _names| true,
    );
    assert_eq!((report.applied, report.nodes, report.instances, report.runs), (0, 2, 0, 0));
    assert_eq!(host.image_status("missing.png"), Some(UiImageStatus::Missing));
    assert_eq!(host.image_status("broken.png"), Some(UiImageStatus::Failed));
    assert_eq!(
        poll(&mailbox, TOKEN),
        vec![
            UiClientEvent::image_status(ui_image_name_hash("missing.png"), UI_IMAGE_STATUS_MISSING),
            UiClientEvent::image_status(ui_image_name_hash("broken.png"), UI_IMAGE_STATUS_FAILED),
        ]
    );
    // Unchanged frame: still nothing draws, no repeated status events.
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.instances), (0, 0));
    assert!(poll(&mailbox, TOKEN).is_empty());

    // 4. The overlay is still healthy: fixing the art to a ready picture draws
    // it, and a reset unloads the epoch's names, statuses and pending work.
    let good = picture_part(0);
    host.install_test_pictures(known_pictures(&["fixed.png"], good));
    let frame = SubmitBuilder::new().set_text(1, UiProp::Art, "fixed.png").build();
    assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert_eq!((report.applied, report.instances), (1, 1));
    assert_eq!(host.image_status("fixed.png"), Some(UiImageStatus::Ready));
    assert!(host.image_status("missing.png").is_some(), "cached until reset");
    let report = host.render_frame_at_loaded(
        &mut gui,
        Some(&font),
        &mailbox,
        240,
        120,
        [0.0; 2],
        true,
        |_images, _names| true,
    );
    assert!(report.instances >= 1);

    assert_eq!(mailbox.ui_reset(TOKEN), UI_STATUS_OK);
    let report = render(&mut host, &mut gui, &font, &mailbox);
    assert!(report.cleared);
    assert_eq!((report.nodes, report.instances, report.runs), (0, 0, 0));
    assert_eq!(host.image_status("fixed.png"), None);
    assert_eq!(host.image_status("missing.png"), None);
    assert_eq!(host.image_status("broken.png"), None);
    assert!(host.hud().instances().is_empty());
    assert!(poll(&mailbox, TOKEN).is_empty());
}

/// Image-only properties are confined to `Image` nodes: setting `Art`,
/// `Source*` or `Tint` on a Panel/Text/Button or in its Create init rejects
/// the whole frame before any Gui change and quarantines the overlay, as
/// every other invalid Submit does.
#[test]
fn image_properties_on_non_image_nodes_reject_the_frame_without_partial_draw() {
    for (what, frame) in [
        (
            "Art on a Panel",
            SubmitBuilder::new()
                .create(1, 0, UiNodeKind::Panel, &geometry(0, 0, 40, 40))
                .set_text(1, UiProp::Art, "panel.png")
                .build(),
        ),
        (
            "SourceX on a Button",
            SubmitBuilder::new()
                .create(1, 0, UiNodeKind::Button, &button_init(0, 0, 40, 20, true))
                .set(1, UiProp::SourceX, 2)
                .build(),
        ),
        (
            "Tint on a Text",
            SubmitBuilder::new()
                .create(1, 0, UiNodeKind::Text, &geometry(0, 0, 40, 20))
                .set(1, UiProp::Tint, 0xFFFF_FFFF)
                .build(),
        ),
        (
            "SourceWidth in a Panel's Create init",
            SubmitBuilder::new()
                .create(
                    1,
                    0,
                    UiNodeKind::Panel,
                    &[(UiProp::SourceWidth, 4)],
                )
                .build(),
        ),
    ] {
        let font = test_font();
        let (mailbox, mut host, mut gui) = setup();
        assert_eq!(mailbox.ui_submit(TOKEN, &frame), UI_STATUS_OK, "{what}");
        let report = render(&mut host, &mut gui, &font, &mailbox);
        assert_eq!(report.applied, 0, "{what}: frame rejected");
        assert_eq!(report.nodes, 0, "{what}: no partial tree");
        assert_eq!(report.instances, 0, "{what}: no partial draw");
        assert_eq!(host.node_count(), 0, "{what}: sidecar empty");
        assert!(gui.roots(Layer::Extensions).is_empty(), "{what}: Gui empty");
        assert!(mailbox.is_quarantined(), "{what}: overlay quarantined");
        assert_ne!(report.generation, 1, "{what}: generation bumped");
    }
}

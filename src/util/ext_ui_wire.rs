//! Strict reader and event encoder for the VUI1 extension UI bridge.
//!
//! VUI1 is the Phase A bridge wire format (`specs/ui-integration.md` §3.2,
//! `extensions/src/Oreo.Extensions.Sdk/UiBridgeProtocol.cs` / `UiBridgeCodec.cs`).
//! Version 1 stays byte-for-byte unchanged; this module is the Rust native
//! host's validating decoder for extension → host `Submit` frames and its
//! encoder/decoder for host → extension `Events` frames.
//!
//! It has no dependency on the GUI, renderer, simulation or extension host so
//! both `sim::ext_native` (the five Host API callbacks) and the client's
//! `app::ext_ui` host can share it. Untrusted input never sizes an allocation
//! directly and malformed frames fail with [`UiWireError`] — never a panic.

use std::fmt;

/// VUI1 protocol version.
pub const UI_PROTOCOL_VERSION: u16 = 1;

/// Magic (4) + version (2) + frame kind (2) + frame number (8) + record count (4).
pub const UI_FRAME_HEADER_SIZE: usize = 20;

/// Exact size of one encoded [`UiClientEvent`] (Oreo `ClientEventRecord`).
pub const UI_EVENT_RECORD_SIZE: usize = 32;

/// Upper bound on records in any frame (decoder and encoder).
pub const UI_MAX_RECORDS_PER_FRAME: u32 = 65_536;

/// Upper bound on one UTF-8 string's byte length on the wire.
pub const UI_MAX_STRING_BYTES: usize = 64 * 1024;

/// Maximum initial numeric properties on one `Create` op.
pub const UI_MAX_INIT_PROPS: usize = 32;

/// Host-side cap on one whole Submit frame (DESIGN §3.2: <= 64 KiB/frame).
pub const UI_MAX_SUBMIT_FRAME_BYTES: usize = 64 * 1024;

pub const UI_FRAME_KIND_SUBMIT: u16 = 1;
pub const UI_FRAME_KIND_EVENTS: u16 = 2;
pub const UI_FRAME_KIND_PAINT: u16 = 3;

/// Bridge client event kinds (`UiEventKind`). `FocusChanged` is a bridge
/// extension; other numeric kinds may be ignored by the managed dispatcher.
pub const UI_EVENT_CLICK: i32 = 0;
pub const UI_EVENT_HOVER: i32 = 1;
pub const UI_EVENT_FOCUS_CHANGED: i32 = 16;

/// Node handle kind stored in bits 48..52 of an event `reference`
/// (`UiNodeRefs.KindNode` / wasm-ext `REF_KIND_NODE`).
pub const UI_NODE_REF_KIND: i64 = 5;

/// The low 48 bits of an event `reference` carry the bridge serial.
pub const UI_NODE_REF_SERIAL_MASK: i64 = (1_i64 << 48) - 1;

/// Build the event node handle `(5 << 48) | serial`; 0 is not a node handle.
pub const fn ui_node_reference(serial: u32) -> i64 {
    (UI_NODE_REF_KIND << 48) | ((serial as i64) & UI_NODE_REF_SERIAL_MASK)
}

/// Bridge node kinds, numbered in `vera20k_gui::NodeKind` declaration order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum UiNodeKind {
    Panel = 0,
    Dialog = 1,
    Text = 2,
    Button = 3,
    Checkbox = 4,
    Combo = 5,
    List = 6,
    Trackbar = 7,
    Edit = 8,
    ScrollBar = 9,
    Image = 10,
    Bar = 11,
    External = 12,
}

impl UiNodeKind {
    pub const fn from_wire(raw: u16) -> Option<Self> {
        Some(match raw {
            0 => Self::Panel,
            1 => Self::Dialog,
            2 => Self::Text,
            3 => Self::Button,
            4 => Self::Checkbox,
            5 => Self::Combo,
            6 => Self::List,
            7 => Self::Trackbar,
            8 => Self::Edit,
            9 => Self::ScrollBar,
            10 => Self::Image,
            11 => Self::Bar,
            12 => Self::External,
            _ => return None,
        })
    }

    pub const fn wire(self) -> u16 {
        self as u16
    }

    /// Kinds Phase B1 materializes; every other valid VUI1 kind is rejected
    /// as `Unsupported` when the frame is applied, never half-drawn.
    pub const fn is_b1_supported(self) -> bool {
        matches!(self, Self::Panel | Self::Dialog | Self::Text | Self::Button)
    }

    /// Container kinds (the only kinds a child may be parented to).
    pub const fn is_container(self) -> bool {
        matches!(self, Self::Panel | Self::Dialog)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Panel => "Panel",
            Self::Dialog => "Dialog",
            Self::Text => "Text",
            Self::Button => "Button",
            Self::Checkbox => "Checkbox",
            Self::Combo => "Combo",
            Self::List => "List",
            Self::Trackbar => "Trackbar",
            Self::Edit => "Edit",
            Self::ScrollBar => "ScrollBar",
            Self::Image => "Image",
            Self::Bar => "Bar",
            Self::External => "External",
        }
    }
}

/// Bridge v1 property ids (local to the bridge, not wasm-ext `PROPERTIES`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum UiProp {
    X = 1,
    Y = 2,
    Width = 3,
    Height = 4,
    Visible = 5,
    Enabled = 6,
    Clickable = 7,
    Hoverable = 8,
    Focusable = 9,
    Name = 10,
    Label = 11,
}

impl UiProp {
    pub const fn from_wire(raw: u16) -> Option<Self> {
        Some(match raw {
            1 => Self::X,
            2 => Self::Y,
            3 => Self::Width,
            4 => Self::Height,
            5 => Self::Visible,
            6 => Self::Enabled,
            7 => Self::Clickable,
            8 => Self::Hoverable,
            9 => Self::Focusable,
            10 => Self::Name,
            11 => Self::Label,
            _ => return None,
        })
    }

    pub const fn wire(self) -> u16 {
        self as u16
    }

    /// Numeric/bool properties travel as `i64` in `Create` init / `Set`.
    pub const fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::X
                | Self::Y
                | Self::Width
                | Self::Height
                | Self::Visible
                | Self::Enabled
                | Self::Clickable
                | Self::Hoverable
                | Self::Focusable
        )
    }

    /// Text properties travel only in `SetText`.
    pub const fn is_text(self) -> bool {
        matches!(self, Self::Name | Self::Label)
    }

    /// Integer-valued geometry property range is `i32`; bools are 0 or 1.
    pub const fn is_bool(self) -> bool {
        matches!(
            self,
            Self::Visible
                | Self::Enabled
                | Self::Clickable
                | Self::Hoverable
                | Self::Focusable
        )
    }
}

/// One decoded Submit operation, owned (no input bytes outlive decoding).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiSubmitOp {
    Create {
        serial: u32,
        parent: u32,
        kind: UiNodeKind,
        init: Vec<(UiProp, i64)>,
    },
    Set {
        serial: u32,
        prop: UiProp,
        value: i64,
    },
    SetText {
        serial: u32,
        prop: UiProp,
        text: String,
    },
    Remove {
        serial: u32,
    },
}

/// One decoded VUI1 Submit frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiSubmitFrame {
    pub frame: i64,
    pub ops: Vec<UiSubmitOp>,
}

/// One ordered host → extension client event (32-byte `ClientEventRecord`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiClientEvent {
    pub kind: i32,
    pub source: i32,
    pub reference: i64,
    pub id: i32,
    pub value: i32,
}

impl UiClientEvent {
    /// Hover enter (`value = 1`) or leave (`value = 0`) for a node serial.
    pub const fn hover(serial: u32, value: i32) -> Self {
        Self {
            kind: UI_EVENT_HOVER,
            source: 0,
            reference: ui_node_reference(serial),
            id: -1,
            value,
        }
    }

    /// Click on a node serial (release-inside or Enter on the focused node).
    pub const fn click(serial: u32) -> Self {
        Self {
            kind: UI_EVENT_CLICK,
            source: 0,
            reference: ui_node_reference(serial),
            id: -1,
            value: -1,
        }
    }

    /// Bridge extension: focus moved to `serial`, or cleared when `None`.
    pub const fn focus_changed(serial: Option<u32>) -> Self {
        match serial {
            Some(serial) => Self {
                kind: UI_EVENT_FOCUS_CHANGED,
                source: 0,
                reference: ui_node_reference(serial),
                id: -1,
                value: 1,
            },
            None => Self {
                kind: UI_EVENT_FOCUS_CHANGED,
                source: 0,
                reference: 0,
                id: -1,
                value: 0,
            },
        }
    }
}

/// Why a byte buffer is not a valid VUI1 frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiWireError {
    TooShort { have: usize, need: usize },
    BadMagic,
    UnsupportedVersion(u16),
    WrongFrameKind(u16),
    FrameTooLarge(usize),
    CountTooLarge(u32),
    Truncated { needed: usize, offset: usize },
    UnknownOpTag(u16),
    InvalidSerial(u32),
    InvalidParentSerial(u32),
    UnknownNodeKind(u16),
    TooManyInitProps(u16),
    UnknownProperty(u16),
    PropertyTypeMismatch(UiProp),
    ValueOutOfRange { prop: UiProp, value: i64 },
    StringTooLong(u32),
    InvalidUtf8,
    InlineEventData { index: usize, data: i32, data_len: i32 },
    TrailingBytes(usize),
}

impl fmt::Display for UiWireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort { have, need } => {
                write!(f, "truncated frame header: need {need} bytes, have {have}")
            }
            Self::BadMagic => write!(f, "bad magic: expected 'VUI1'"),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported bridge version {version} (expected {UI_PROTOCOL_VERSION})")
            }
            Self::WrongFrameKind(kind) => write!(f, "unexpected frame kind {kind}"),
            Self::FrameTooLarge(len) => {
                write!(f, "frame of {len} bytes exceeds limit {UI_MAX_SUBMIT_FRAME_BYTES}")
            }
            Self::CountTooLarge(count) => write!(
                f,
                "record count {count} exceeds limit {UI_MAX_RECORDS_PER_FRAME}"
            ),
            Self::Truncated { needed, offset } => {
                write!(f, "truncated frame: need {needed} byte(s) at offset {offset}")
            }
            Self::UnknownOpTag(tag) => write!(f, "unknown submit op tag {tag}"),
            Self::InvalidSerial(raw) => write!(f, "node serial {raw} is outside 1..=2147483647"),
            Self::InvalidParentSerial(raw) => {
                write!(f, "parent serial {raw} is outside 0..=2147483647")
            }
            Self::UnknownNodeKind(kind) => write!(f, "unknown node kind {kind}"),
            Self::TooManyInitProps(count) => {
                write!(f, "{count} initial properties exceed limit {UI_MAX_INIT_PROPS}")
            }
            Self::UnknownProperty(id) => write!(f, "unknown property id {id}"),
            Self::PropertyTypeMismatch(prop) => write!(
                f,
                "property {} ({}) has the wrong value type for this op",
                prop.wire(),
                prop_name(*prop)
            ),
            Self::ValueOutOfRange { prop, value } => write!(
                f,
                "value {value} is invalid for property {} ({})",
                prop.wire(),
                prop_name(*prop)
            ),
            Self::StringTooLong(len) => {
                write!(f, "string length {len} exceeds limit {UI_MAX_STRING_BYTES}")
            }
            Self::InvalidUtf8 => write!(f, "string is not valid UTF-8"),
            Self::InlineEventData { index, data, data_len } => write!(
                f,
                "event {index}: inline data is not supported in bridge v1 (data={data}, data_len={data_len})"
            ),
            Self::TrailingBytes(count) => write!(f, "{count} trailing byte(s) after frame payload"),
        }
    }
}

impl std::error::Error for UiWireError {}

fn prop_name(prop: UiProp) -> &'static str {
    match prop {
        UiProp::X => "X",
        UiProp::Y => "Y",
        UiProp::Width => "Width",
        UiProp::Height => "Height",
        UiProp::Visible => "Visible",
        UiProp::Enabled => "Enabled",
        UiProp::Clickable => "Clickable",
        UiProp::Hoverable => "Hoverable",
        UiProp::Focusable => "Focusable",
        UiProp::Name => "Name",
        UiProp::Label => "Label",
    }
}

/// Strict, bounded decoder for one extension → host VUI1 `Submit` frame.
///
/// Mirrors `UiWire.Decode` in `UiBridgeCodec.cs` for frame kind `Submit`: magic,
/// version, frame kind, record count, every op tag, serial and parent ranges,
/// node kind (any valid VUI1 kind decodes; B1 support is a host apply rule),
/// init property count/kinds/ranges, strict UTF-8, string bounds, zero
/// trailing bytes and a 64 KiB whole-frame cap. Never allocates from an
/// untrusted count beyond a small initial capacity.
pub fn decode_submit_frame(bytes: &[u8]) -> Result<UiSubmitFrame, UiWireError> {
    if bytes.len() > UI_MAX_SUBMIT_FRAME_BYTES {
        return Err(UiWireError::FrameTooLarge(bytes.len()));
    }
    if bytes.len() < UI_FRAME_HEADER_SIZE {
        return Err(UiWireError::TooShort {
            have: bytes.len(),
            need: UI_FRAME_HEADER_SIZE,
        });
    }
    let mut r = Reader::new(bytes);
    let magic = r.take(4)?;
    if magic != b"VUI1" {
        return Err(UiWireError::BadMagic);
    }
    let version = r.u16()?;
    if version != UI_PROTOCOL_VERSION {
        return Err(UiWireError::UnsupportedVersion(version));
    }
    let kind = r.u16()?;
    if kind != UI_FRAME_KIND_SUBMIT {
        return Err(UiWireError::WrongFrameKind(kind));
    }
    let frame = r.i64()?;
    let count = r.u32()?;
    if count > UI_MAX_RECORDS_PER_FRAME {
        return Err(UiWireError::CountTooLarge(count));
    }
    let mut ops = Vec::with_capacity((count as usize).min(64));
    for _ in 0..count {
        let tag = r.u16()?;
        let op = match tag {
            1 => {
                let serial = r.serial()?;
                let parent = r.parent_serial()?;
                let raw_kind = r.u16()?;
                let node_kind =
                    UiNodeKind::from_wire(raw_kind).ok_or(UiWireError::UnknownNodeKind(raw_kind))?;
                let init_count = r.u16()?;
                if usize::from(init_count) > UI_MAX_INIT_PROPS {
                    return Err(UiWireError::TooManyInitProps(init_count));
                }
                let mut init = Vec::with_capacity(usize::from(init_count));
                for _ in 0..init_count {
                    let prop = numeric_prop(r.u16()?)?;
                    let value = r.i64()?;
                    validate_numeric_value(prop, value)?;
                    init.push((prop, value));
                }
                UiSubmitOp::Create {
                    serial,
                    parent,
                    kind: node_kind,
                    init,
                }
            }
            2 => {
                let serial = r.serial()?;
                let prop = numeric_prop(r.u16()?)?;
                let value = r.i64()?;
                validate_numeric_value(prop, value)?;
                UiSubmitOp::Set { serial, prop, value }
            }
            3 => {
                let serial = r.serial()?;
                let raw_prop = r.u16()?;
                let prop = UiProp::from_wire(raw_prop).ok_or(UiWireError::UnknownProperty(raw_prop))?;
                if !prop.is_text() {
                    return Err(UiWireError::PropertyTypeMismatch(prop));
                }
                let text = r.string()?;
                UiSubmitOp::SetText { serial, prop, text }
            }
            4 => UiSubmitOp::Remove {
                serial: r.serial()?,
            },
            other => return Err(UiWireError::UnknownOpTag(other)),
        };
        ops.push(op);
    }
    if r.remaining() != 0 {
        return Err(UiWireError::TrailingBytes(r.remaining()));
    }
    Ok(UiSubmitFrame { frame, ops })
}

fn numeric_prop(raw: u16) -> Result<UiProp, UiWireError> {
    let prop = UiProp::from_wire(raw).ok_or(UiWireError::UnknownProperty(raw))?;
    if !prop.is_numeric() {
        return Err(UiWireError::PropertyTypeMismatch(prop));
    }
    Ok(prop)
}

fn validate_numeric_value(prop: UiProp, value: i64) -> Result<(), UiWireError> {
    let ok = if prop.is_bool() {
        value == 0 || value == 1
    } else {
        i32::try_from(value).is_ok()
    };
    if ok {
        Ok(())
    } else {
        Err(UiWireError::ValueOutOfRange { prop, value })
    }
}

/// Encode one host → extension VUI1 `Events` frame (header + 32-byte records).
pub fn encode_events_frame(frame: i64, events: &[UiClientEvent]) -> Result<Vec<u8>, UiWireError> {
    let count = u32::try_from(events.len()).map_err(|_| UiWireError::CountTooLarge(u32::MAX))?;
    if count > UI_MAX_RECORDS_PER_FRAME {
        return Err(UiWireError::CountTooLarge(count));
    }
    let mut out = Vec::with_capacity(UI_FRAME_HEADER_SIZE + events.len() * UI_EVENT_RECORD_SIZE);
    out.extend_from_slice(b"VUI1");
    out.extend_from_slice(&UI_PROTOCOL_VERSION.to_le_bytes());
    out.extend_from_slice(&UI_FRAME_KIND_EVENTS.to_le_bytes());
    out.extend_from_slice(&frame.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    for event in events {
        out.extend_from_slice(&event.kind.to_le_bytes());
        out.extend_from_slice(&event.source.to_le_bytes());
        out.extend_from_slice(&event.reference.to_le_bytes());
        out.extend_from_slice(&event.id.to_le_bytes());
        out.extend_from_slice(&event.value.to_le_bytes());
        out.extend_from_slice(&0_i32.to_le_bytes());
        out.extend_from_slice(&0_i32.to_le_bytes());
    }
    Ok(out)
}

/// Strict decoder for a VUI1 `Events` frame (used by tests and diagnostics).
pub fn decode_events_frame(bytes: &[u8]) -> Result<(i64, Vec<UiClientEvent>), UiWireError> {
    if bytes.len() < UI_FRAME_HEADER_SIZE {
        return Err(UiWireError::TooShort {
            have: bytes.len(),
            need: UI_FRAME_HEADER_SIZE,
        });
    }
    let mut r = Reader::new(bytes);
    if r.take(4)? != b"VUI1" {
        return Err(UiWireError::BadMagic);
    }
    let version = r.u16()?;
    if version != UI_PROTOCOL_VERSION {
        return Err(UiWireError::UnsupportedVersion(version));
    }
    let kind = r.u16()?;
    if kind != UI_FRAME_KIND_EVENTS {
        return Err(UiWireError::WrongFrameKind(kind));
    }
    let frame = r.i64()?;
    let count = r.u32()?;
    if count > UI_MAX_RECORDS_PER_FRAME {
        return Err(UiWireError::CountTooLarge(count));
    }
    let mut events = Vec::with_capacity((count as usize).min(64));
    for index in 0..count as usize {
        let kind = r.i32()?;
        let source = r.i32()?;
        let reference = r.i64()?;
        let id = r.i32()?;
        let value = r.i32()?;
        let data = r.i32()?;
        let data_len = r.i32()?;
        if data != 0 || data_len != 0 {
            return Err(UiWireError::InlineEventData {
                index,
                data,
                data_len,
            });
        }
        events.push(UiClientEvent {
            kind,
            source,
            reference,
            id,
            value,
        });
    }
    if r.remaining() != 0 {
        return Err(UiWireError::TrailingBytes(r.remaining()));
    }
    Ok((frame, events))
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], UiWireError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(UiWireError::Truncated {
                needed: n,
                offset: self.pos,
            })?;
        if end > self.data.len() {
            return Err(UiWireError::Truncated {
                needed: n,
                offset: self.pos,
            });
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u16(&mut self) -> Result<u16, UiWireError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, UiWireError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Result<i32, UiWireError> {
        Ok(self.u32()? as i32)
    }

    fn i64(&mut self) -> Result<i64, UiWireError> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn serial(&mut self) -> Result<u32, UiWireError> {
        let raw = self.u32()?;
        if raw == 0 || raw > i32::MAX as u32 {
            return Err(UiWireError::InvalidSerial(raw));
        }
        Ok(raw)
    }

    fn parent_serial(&mut self) -> Result<u32, UiWireError> {
        let raw = self.u32()?;
        if raw > i32::MAX as u32 {
            return Err(UiWireError::InvalidParentSerial(raw));
        }
        Ok(raw)
    }

    fn string(&mut self) -> Result<String, UiWireError> {
        let len = self.u32()?;
        let len_usize = len as usize;
        if len_usize > UI_MAX_STRING_BYTES {
            return Err(UiWireError::StringTooLong(len));
        }
        if len_usize > self.remaining() {
            return Err(UiWireError::Truncated {
                needed: len_usize,
                offset: self.pos,
            });
        }
        let slice = self.take(len_usize)?;
        let text = std::str::from_utf8(slice).map_err(|_| UiWireError::InvalidUtf8)?;
        Ok(text.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INITIAL: &[u8] = include_bytes!("../../../artifacts/ui-headless/ui-headless-submit-initial.vui");
    const TOGGLED: &[u8] = include_bytes!("../../../artifacts/ui-headless/ui-headless-submit-toggled.vui");
    const MULTI: &[u8] = include_bytes!("../../../artifacts/ui-headless/ui-headless-multi-initial.vui");
    const EVENTS_CLICK: &[u8] = include_bytes!("../../../artifacts/ui-headless/ui-headless-events-click.vui");
    const PAINT_NORMAL: &[u8] = include_bytes!("../../../artifacts/ui-headless/ui-headless-paint-normal.vui");

    fn prop(prop: UiProp, value: i64) -> (UiProp, i64) {
        (prop, value)
    }

    #[test]
    fn decodes_golden_initial_fixture_byte_for_byte() {
        let frame = decode_submit_frame(INITIAL).expect("golden initial fixture decodes");
        assert_eq!(frame.frame, 1);
        assert_eq!(frame.ops.len(), 8);
        assert_eq!(
            frame.ops,
            vec![
                UiSubmitOp::Create {
                    serial: 1,
                    parent: 0,
                    kind: UiNodeKind::Panel,
                    init: vec![
                        prop(UiProp::X, 0),
                        prop(UiProp::Y, 0),
                        prop(UiProp::Width, 240),
                        prop(UiProp::Height, 120),
                        prop(UiProp::Visible, 1),
                        prop(UiProp::Enabled, 1),
                        prop(UiProp::Clickable, 0),
                        prop(UiProp::Hoverable, 0),
                        prop(UiProp::Focusable, 0),
                    ],
                },
                UiSubmitOp::SetText { serial: 1, prop: UiProp::Name, text: "panel".into() },
                UiSubmitOp::Create {
                    serial: 2,
                    parent: 1,
                    kind: UiNodeKind::Text,
                    init: vec![
                        prop(UiProp::X, 20),
                        prop(UiProp::Y, 20),
                        prop(UiProp::Width, 190),
                        prop(UiProp::Height, 24),
                        prop(UiProp::Visible, 1),
                        prop(UiProp::Enabled, 1),
                        prop(UiProp::Clickable, 0),
                        prop(UiProp::Hoverable, 0),
                        prop(UiProp::Focusable, 0),
                    ],
                },
                UiSubmitOp::SetText { serial: 2, prop: UiProp::Name, text: "title".into() },
                UiSubmitOp::SetText { serial: 2, prop: UiProp::Label, text: "Shield".into() },
                UiSubmitOp::Create {
                    serial: 3,
                    parent: 1,
                    kind: UiNodeKind::Button,
                    init: vec![
                        prop(UiProp::X, 20),
                        prop(UiProp::Y, 52),
                        prop(UiProp::Width, 100),
                        prop(UiProp::Height, 32),
                        prop(UiProp::Visible, 1),
                        prop(UiProp::Enabled, 1),
                        prop(UiProp::Clickable, 1),
                        prop(UiProp::Hoverable, 1),
                        prop(UiProp::Focusable, 1),
                    ],
                },
                UiSubmitOp::SetText { serial: 3, prop: UiProp::Name, text: "button".into() },
                UiSubmitOp::SetText { serial: 3, prop: UiProp::Label, text: "Toggle".into() },
            ]
        );
    }

    #[test]
    fn decodes_golden_toggled_and_multi_fixtures() {
        let toggled = decode_submit_frame(TOGGLED).expect("toggled fixture");
        assert_eq!(toggled.frame, 2);
        assert_eq!(
            toggled.ops,
            vec![UiSubmitOp::SetText {
                serial: 3,
                prop: UiProp::Label,
                text: "Toggled".into()
            }]
        );

        let multi = decode_submit_frame(MULTI).expect("multi fixture");
        assert_eq!(multi.frame, 1);
        assert_eq!(multi.ops.len(), 11);
        let creates: Vec<(u32, u32, UiNodeKind)> = multi
            .ops
            .iter()
            .filter_map(|op| match op {
                UiSubmitOp::Create { serial, parent, kind, .. } => Some((*serial, *parent, *kind)),
                _ => None,
            })
            .collect();
        assert_eq!(
            creates,
            vec![
                (1, 0, UiNodeKind::Panel),
                (2, 1, UiNodeKind::Text),
                (3, 1, UiNodeKind::Button),
                (4, 1, UiNodeKind::Button),
            ]
        );
        let labels: Vec<(u32, &str)> = multi
            .ops
            .iter()
            .filter_map(|op| match op {
                UiSubmitOp::SetText { serial, prop: UiProp::Label, text } => Some((*serial, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(labels, vec![(2, "Shield"), (3, "Toggle"), (4, "HOLD")]);
    }

    #[test]
    fn rejects_non_submit_frames() {
        assert_eq!(decode_submit_frame(EVENTS_CLICK), Err(UiWireError::WrongFrameKind(2)));
        assert_eq!(decode_submit_frame(PAINT_NORMAL), Err(UiWireError::WrongFrameKind(3)));
    }

    #[test]
    fn rejects_malformed_magic_version_kind_and_count() {
        assert_eq!(decode_submit_frame(&[]), Err(UiWireError::TooShort { have: 0, need: 20 }));
        assert_eq!(decode_submit_frame(&INITIAL[..19]), Err(UiWireError::TooShort { have: 19, need: 20 }));
        let mut bad = INITIAL.to_vec();
        bad[0] = b'X';
        assert_eq!(decode_submit_frame(&bad), Err(UiWireError::BadMagic));
        let mut bad = INITIAL.to_vec();
        bad[4..6].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(decode_submit_frame(&bad), Err(UiWireError::UnsupportedVersion(2)));
        let mut bad = INITIAL.to_vec();
        bad[6..8].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(decode_submit_frame(&bad), Err(UiWireError::WrongFrameKind(9)));
        let mut bad = INITIAL.to_vec();
        bad[16..20].copy_from_slice(&(UI_MAX_RECORDS_PER_FRAME + 1).to_le_bytes());
        assert_eq!(
            decode_submit_frame(&bad),
            Err(UiWireError::CountTooLarge(UI_MAX_RECORDS_PER_FRAME + 1))
        );
        // One byte short of the full frame: the last string is truncated.
        let truncated = decode_submit_frame(&INITIAL[..INITIAL.len() - 1]).unwrap_err();
        assert!(matches!(truncated, UiWireError::Truncated { .. }), "{truncated:?}");
        // A count smaller than the payload leaves trailing bytes.
        let mut fewer = INITIAL.to_vec();
        fewer[16..20].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(decode_submit_frame(&fewer), Err(UiWireError::TrailingBytes(18)));
    }

    #[test]
    fn every_truncated_prefix_is_rejected_without_panic() {
        for len in 0..INITIAL.len() {
            let result = decode_submit_frame(&INITIAL[..len]);
            assert!(result.is_err(), "prefix of {len} bytes unexpectedly decoded");
        }
        let mut trailing = INITIAL.to_vec();
        trailing.push(0);
        assert_eq!(decode_submit_frame(&trailing), Err(UiWireError::TrailingBytes(1)));
    }

    /// Builds one-op Set frame bytes for decoder mutation tests.
    fn set_frame(serial: u32, prop: u16, value: i64) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"VUI1");
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&7i64.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&2u16.to_le_bytes());
        b.extend_from_slice(&serial.to_le_bytes());
        b.extend_from_slice(&prop.to_le_bytes());
        b.extend_from_slice(&value.to_le_bytes());
        b
    }

    #[test]
    fn rejects_unknown_op_serials_kinds_and_prop_types() {
        let good = set_frame(3, UiProp::X as u16, 42);
        assert_eq!(
            decode_submit_frame(&good).unwrap().ops,
            vec![UiSubmitOp::Set { serial: 3, prop: UiProp::X, value: 42 }]
        );
        let mut bad_tag = good.clone();
        bad_tag[20..22].copy_from_slice(&5u16.to_le_bytes());
        assert_eq!(decode_submit_frame(&bad_tag), Err(UiWireError::UnknownOpTag(5)));
        assert_eq!(
            decode_submit_frame(&set_frame(0, 1, 0)),
            Err(UiWireError::InvalidSerial(0))
        );
        assert_eq!(
            decode_submit_frame(&set_frame(0x8000_0000, 1, 0)),
            Err(UiWireError::InvalidSerial(0x8000_0000))
        );
        assert_eq!(
            decode_submit_frame(&set_frame(1, 12, 0)),
            Err(UiWireError::UnknownProperty(12))
        );
        assert_eq!(
            decode_submit_frame(&set_frame(1, UiProp::Label as u16, 0)),
            Err(UiWireError::PropertyTypeMismatch(UiProp::Label))
        );
        assert_eq!(
            decode_submit_frame(&set_frame(1, UiProp::Visible as u16, 2)),
            Err(UiWireError::ValueOutOfRange { prop: UiProp::Visible, value: 2 })
        );
        assert_eq!(
            decode_submit_frame(&set_frame(1, UiProp::X as u16, 3_000_000_000)),
            Err(UiWireError::ValueOutOfRange { prop: UiProp::X, value: 3_000_000_000 })
        );
        // Negative coordinate still fits Int32.
        assert!(decode_submit_frame(&set_frame(1, UiProp::X as u16, -7)).is_ok());
    }

    fn create_frame(parent: u32, kind: u16, init_count: u16, init_bytes: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"VUI1");
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&5i64.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&9u32.to_le_bytes());
        b.extend_from_slice(&parent.to_le_bytes());
        b.extend_from_slice(&kind.to_le_bytes());
        b.extend_from_slice(&init_count.to_le_bytes());
        b.extend_from_slice(init_bytes);
        b
    }

    #[test]
    fn validates_create_init_and_parent_serial() {
        let mut init = Vec::new();
        init.extend_from_slice(&(UiProp::Width as u16).to_le_bytes());
        init.extend_from_slice(&100i64.to_le_bytes());
        assert!(decode_submit_frame(&create_frame(1, 3, 1, &init)).is_ok());
        assert_eq!(
            decode_submit_frame(&create_frame(0xFFFF_FFFF, 3, 0, &[])),
            Err(UiWireError::InvalidParentSerial(0xFFFF_FFFF))
        );
        assert_eq!(
            decode_submit_frame(&create_frame(0, 13, 0, &[])),
            Err(UiWireError::UnknownNodeKind(13))
        );
        assert_eq!(
            decode_submit_frame(&create_frame(0, 3, 33, &[])),
            Err(UiWireError::TooManyInitProps(33))
        );
        let mut bad_prop = Vec::new();
        bad_prop.extend_from_slice(&(UiProp::Name as u16).to_le_bytes());
        bad_prop.extend_from_slice(&0i64.to_le_bytes());
        assert_eq!(
            decode_submit_frame(&create_frame(0, 2, 1, &bad_prop)),
            Err(UiWireError::PropertyTypeMismatch(UiProp::Name))
        );
        // Valid VUI1 kinds outside Phase B1 still decode at the wire layer.
        assert!(decode_submit_frame(&create_frame(0, 4, 0, &[])).is_ok());
    }

    fn set_text_frame(serial: u32, prop: u16, text_bytes: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"VUI1");
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&6i64.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&3u16.to_le_bytes());
        b.extend_from_slice(&serial.to_le_bytes());
        b.extend_from_slice(&prop.to_le_bytes());
        b.extend_from_slice(&(text_bytes.len() as u32).to_le_bytes());
        b.extend_from_slice(text_bytes);
        b
    }

    #[test]
    fn validates_text_encoding_and_length_bounds() {
        let ok = decode_submit_frame(&set_text_frame(2, UiProp::Label as u16, "Shield".as_bytes())).unwrap();
        assert_eq!(
            ok.ops,
            vec![UiSubmitOp::SetText { serial: 2, prop: UiProp::Label, text: "Shield".into() }]
        );
        // Empty label is valid (clears the caption).
        let empty = decode_submit_frame(&set_text_frame(3, UiProp::Label as u16, b"")).unwrap();
        assert_eq!(
            empty.ops,
            vec![UiSubmitOp::SetText { serial: 3, prop: UiProp::Label, text: String::new() }]
        );
        // Multi-byte UTF-8 is valid.
        let utf8 = decode_submit_frame(&set_text_frame(3, UiProp::Label as u16, "守る".as_bytes())).unwrap();
        assert!(matches!(&utf8.ops[0], UiSubmitOp::SetText { text, .. } if text == "守る"));
        assert_eq!(
            decode_submit_frame(&set_text_frame(1, UiProp::X as u16, b"x")),
            Err(UiWireError::PropertyTypeMismatch(UiProp::X))
        );
        assert_eq!(
            decode_submit_frame(&set_text_frame(1, 12, b"x")),
            Err(UiWireError::UnknownProperty(12))
        );
        assert_eq!(
            decode_submit_frame(&set_text_frame(1, UiProp::Label as u16, &[0xFF, 0xFE])),
            Err(UiWireError::InvalidUtf8)
        );
        // Overlong / surrogate UTF-8 is rejected by Rust's strict UTF-8 check.
        assert_eq!(
            decode_submit_frame(&set_text_frame(1, UiProp::Label as u16, &[0xC0, 0xAF])),
            Err(UiWireError::InvalidUtf8)
        );
        assert_eq!(
            decode_submit_frame(&set_text_frame(1, UiProp::Label as u16, &[0xED, 0xA0, 0x80])),
            Err(UiWireError::InvalidUtf8)
        );
        // A declared length past the frame fails as truncation, not allocation.
        let mut lied = set_text_frame(1, UiProp::Label as u16, b"abc");
        let len_at = 20 + 2 + 4 + 2;
        lied[len_at..len_at + 4].copy_from_slice(&1_000_000u32.to_le_bytes());
        assert!(matches!(
            decode_submit_frame(&lied),
            Err(UiWireError::StringTooLong(1_000_000))
        ));
        let mut short = set_text_frame(1, UiProp::Label as u16, b"abcdef");
        short.truncate(short.len() - 1);
        assert!(matches!(
            decode_submit_frame(&short),
            Err(UiWireError::Truncated { .. })
        ));
        // The largest legal string inside a 64 KiB whole-frame cap is the cap
        // minus the 20-byte header and 12-byte SetText prefix.
        let legal_len = UI_MAX_SUBMIT_FRAME_BYTES - 32;
        let legal = vec![b'a'; legal_len];
        let framed = set_text_frame(1, UiProp::Label as u16, &legal);
        assert_eq!(framed.len(), UI_MAX_SUBMIT_FRAME_BYTES);
        let decoded = decode_submit_frame(&framed).unwrap();
        assert!(matches!(&decoded.ops[0], UiSubmitOp::SetText { text, .. } if text.len() == legal_len));
        let too_big = vec![0u8; UI_MAX_SUBMIT_FRAME_BYTES + 1];
        assert_eq!(
            decode_submit_frame(&too_big),
            Err(UiWireError::FrameTooLarge(UI_MAX_SUBMIT_FRAME_BYTES + 1))
        );
    }

    #[test]
    fn remove_op_matches_wire_shape() {
        let mut b = Vec::new();
        b.extend_from_slice(b"VUI1");
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&9i64.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            decode_submit_frame(&b).unwrap().ops,
            vec![UiSubmitOp::Remove { serial: 4 }]
        );
        let mut zero = b;
        let len = zero.len();
        // Removing serial 0 is malformed even though the tag is valid.
        zero[len - 4..].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(decode_submit_frame(&zero), Err(UiWireError::InvalidSerial(0)));
    }

    #[test]
    fn event_frame_round_trips_golden_click_shape() {
        // The Phase A events-click fixture: one Click on node handle (5<<48)|3.
        let (frame, events) = decode_events_frame(EVENTS_CLICK).expect("events fixture decodes");
        assert_eq!(frame, 4);
        assert_eq!(
            events,
            vec![UiClientEvent {
                kind: UI_EVENT_CLICK,
                source: 0,
                reference: ui_node_reference(3),
                id: -1,
                value: -1
            }]
        );
        assert_eq!(ui_node_reference(3), 0x0005_0000_0000_0003);
        let encoded = encode_events_frame(frame, &events).unwrap();
        assert_eq!(encoded, EVENTS_CLICK);

        let batch = [
            UiClientEvent::hover(3, 1),
            UiClientEvent::focus_changed(Some(3)),
            UiClientEvent::click(3),
            UiClientEvent::focus_changed(None),
        ];
        let bytes = encode_events_frame(11, &batch).unwrap();
        assert_eq!(bytes.len(), 20 + 4 * 32);
        assert_eq!(bytes[..4], *b"VUI1");
        assert_eq!(u16::from_le_bytes([bytes[4], bytes[5]]), 1);
        assert_eq!(u16::from_le_bytes([bytes[6], bytes[7]]), 2);
        assert_eq!(i64::from_le_bytes(bytes[8..16].try_into().unwrap()), 11);
        assert_eq!(u32::from_le_bytes(bytes[16..20].try_into().unwrap()), 4);
        let (decoded_frame, decoded_events) = decode_events_frame(&bytes).unwrap();
        assert_eq!(decoded_frame, 11);
        assert_eq!(decoded_events, batch);
        // Inline data fields are the last two i32 of every record and must be zero.
        assert_eq!(&bytes[bytes.len() - 8..], &[0u8; 8]);
        // Truncated and trailing variants are rejected.
        for cut in 0..bytes.len() {
            assert!(decode_events_frame(&bytes[..cut]).is_err(), "cut {cut} decoded");
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert_eq!(decode_events_frame(&trailing), Err(UiWireError::TrailingBytes(1)));
        let mut nonzero = bytes.clone();
        let data_at = nonzero.len() - 8;
        nonzero[data_at..data_at + 4].copy_from_slice(&1i32.to_le_bytes());
        assert_eq!(
            decode_events_frame(&nonzero),
            Err(UiWireError::InlineEventData { index: 3, data: 1, data_len: 0 })
        );
        let mut wrong_kind = bytes.clone();
        wrong_kind[6..8].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(decode_events_frame(&wrong_kind), Err(UiWireError::WrongFrameKind(1)));
    }

    #[test]
    fn error_messages_are_stable_and_total() {
        let samples = [
            UiWireError::TooShort { have: 1, need: 20 },
            UiWireError::BadMagic,
            UiWireError::UnsupportedVersion(9),
            UiWireError::WrongFrameKind(3),
            UiWireError::FrameTooLarge(70000),
            UiWireError::CountTooLarge(70000),
            UiWireError::Truncated { needed: 4, offset: 20 },
            UiWireError::UnknownOpTag(9),
            UiWireError::InvalidSerial(0),
            UiWireError::InvalidParentSerial(0xFFFF_FFFF),
            UiWireError::UnknownNodeKind(13),
            UiWireError::TooManyInitProps(33),
            UiWireError::UnknownProperty(99),
            UiWireError::PropertyTypeMismatch(UiProp::Label),
            UiWireError::ValueOutOfRange { prop: UiProp::X, value: 1 << 40 },
            UiWireError::StringTooLong(70000),
            UiWireError::InvalidUtf8,
            UiWireError::InlineEventData { index: 0, data: 1, data_len: 0 },
            UiWireError::TrailingBytes(2),
        ];
        for error in samples {
            assert!(!error.to_string().is_empty());
        }
    }
}

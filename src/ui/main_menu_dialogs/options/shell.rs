//! Physical-pixel layout and input for launcher resource 0xD5.
//!
//! Retail RT_DIALOG/0xD5/1033 provides the DLU rectangles; common setup
//! 0x00608CD0/0x00609730 anchors the rail, and 0x0060B950 adjusts its title.
//! The right-hand column picks a category; its page lays the settings table's
//! rows out in one column at the places retail's first band uses. Each laid-out
//! control is a node of a `vera20k-gui` tree, which owns its hit tests,
//! captures, hover and the open list; the host paints the tree with the
//! shared widget painter. The values stay the retained `OptionsDialogState`'s.

use super::{
    Category, HAS_MODS, HAS_SET_WINDOW_SIZE, LauncherButton, LauncherCheckboxId, LauncherComboId,
    LauncherOptionsEvent, LauncherParentResult, LauncherTrackbarId, OptionsDialogState, Setting,
};
#[cfg(test)]
use super::Zoom;
use std::borrow::Cow;

use vera20k_gui::{
    DialogKind, Gui, InputEvent, MouseButton, NodeId, NodeKind, NodeSpec, Prop, Value,
};

use crate::i18n::tr;
use crate::ui::shell::descriptor::DialogResourceId;
use crate::ui::shell::geom::ShellAlign;
use crate::ui::shell::geom::{
    RectPx, ShellScale, center_offset, child_window, dlu_rect, right_panel_rects,
};
use crate::ui::shell::in_game_shell;
use crate::ui::shell::menu_page::{self, MenuPageButtonSpec, MenuPageSpec};
use crate::ui::shell::modal::{FOOTER_TEMPLATE, template_on};
use crate::ui::shell::page::{self, PageCue, PageEvent};
use crate::ui::skirmish_shell::COMBO_FACE_H;

mod launcher_pages;

/// Something on a page, as the node standing for it in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Control {
    Label(PageLabel),
    Setting(Setting),
    Button(LauncherButton),
}

/// A caption the page paints, by what it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageLabel {
    /// The category's name, in a retail band heading's place.
    Heading,
    Section(Category),
    /// A list's or slider's caption, over its face or track.
    Caption(Setting),
    /// One of VERA's translation keys.
    Localized(&'static str),
    /// The step a plaque-less slider stands at, right-aligned over the
    /// track's end as retail prints Visual Details'.
    Step(LauncherTrackbarId),
    /// Static `GUI:Blank` at the status line's template place.
    Blank,
}

/// The page's controls on a `vera20k-gui` tree, which owns their values on
/// screen, hit tests, the press and capture of buttons and sliders, hover
/// and the open list. A node's `Prop::Id` is its index in `built`; a layout
/// that lists other controls (a page switch) builds the tree again.
pub(super) struct ShellGui {
    gui: Gui,
    /// The nodes' parent, which the host paints from.
    panel: NodeId,
    built: Vec<(Control, NodeId)>,
    /// Status help last written by a dialog hit test (`0x00622CCB`).
    status_help: Option<String>,
    /// The tree's UI clock starts here.
    epoch: crate::util::time::Instant,
}

impl Default for ShellGui {
    fn default() -> Self {
        let mut gui = Gui::new(256);
        let root = gui.create(NodeKind::Dialog, None).expect("an empty tree");
        let panel = gui.create(NodeKind::Panel, Some(root)).expect("budget");
        gui.push_dialog(root, DialogKind::Page)
            .expect("a Dialog root");
        Self {
            gui,
            panel,
            built: Vec::new(),
            status_help: None,
            epoch: crate::util::time::Instant::now(),
        }
    }
}

impl std::fmt::Debug for ShellGui {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellGui")
            .field("controls", &self.built.len())
            .field("status_help", &self.status_help)
            .finish()
    }
}

impl ShellGui {
    /// One input for the tree, on its clock.
    fn input(&mut self, event: InputEvent) {
        let now = crate::util::time::Instant::now().saturating_duration_since(self.epoch);
        self.gui.input(event, now.as_millis() as u64);
    }

    /// The control whose node has id `id`.
    fn control(&self, id: u16) -> Option<Control> {
        self.built.get(usize::from(id)).map(|(control, _)| *control)
    }

    fn control_of(&self, node: NodeId) -> Option<Control> {
        self.control(u16::try_from(self.gui.id_of(node)?).ok()?)
    }

    /// The slider holding the mouse since a press on it.
    fn held_slider(&self) -> Option<LauncherTrackbarId> {
        match self.gui.pressed().and_then(|node| self.control_of(node)) {
            Some(Control::Setting(Setting::Slider(id))) => Some(id),
            _ => None,
        }
    }

    /// Drops every control, and with them a held slider or button and an
    /// open list; the status help stays.
    pub(super) fn clear(&mut self) {
        for (_, node) in self.built.drain(..) {
            let _ = self.gui.remove(node);
        }
    }

    /// Make the tree hold `wanted`, in order, each node with its spec's
    /// props. Nodes that stay keep their hover and capture.
    fn sync(&mut self, wanted: Vec<(Control, NodeSpec)>, scale: ShellScale) {
        let same = wanted
            .iter()
            .map(|(control, _)| control)
            .eq(self.built.iter().map(|(control, _)| control));
        if !same {
            self.clear();
            for (id, (control, spec)) in wanted.iter().enumerate() {
                let node = self
                    .gui
                    .create(spec.kind, Some(self.panel))
                    .expect("a page stays far below the node budget");
                let _ = self.gui.set(node, Prop::Id, Value::Int(id as i32));
                self.built.push((*control, node));
            }
        }
        for ((_, node), (_, spec)) in self.built.iter().zip(wanted) {
            for (prop, value) in spec.props {
                let _ = self.gui.set(*node, prop, value);
            }
        }
        if let Some(dialog) = self.gui.top_dialog() {
            self.gui.set_dialog_scale(dialog, scale);
        }
    }
}

pub(crate) const KEYBOARD_BUTTON: u16 = 0x05CE;
pub(crate) const MAIN_MENU_BUTTON: u16 = 0x0686;
/// VERA's category button slots under Keyboard. The launcher uses three;
/// the Options column uses the leading slots in [`Category::ALL`]'s order.
const CATEGORY_BUTTONS: [u16; 3] = [0x7FF0, 0x7FF1, 0x7FF2];
const _: () = assert!(CATEGORY_BUTTONS.len() >= Category::ALL.len());
/// VERA's Mods button, on the tile between the last category and Main Menu.
const MODS_BUTTON: u16 = 0x7FF6;

/// A category's button: the stacked tops go on 27 DLUs at a time from
/// Keyboard's, as the family pages' do, so each lands on the next tile.
/// Its caption is the category's name and its help [`Category::help`].
const fn category_button(index: usize) -> MenuPageButtonSpec {
    MenuPageButtonSpec::new(CATEGORY_BUTTONS[index], 149 + 27 * index as i32, "", "")
}

/// The column above Main Menu, Mods last.
const COLUMN: &[MenuPageButtonSpec] = &[
    MenuPageButtonSpec::new(
        KEYBOARD_BUTTON,
        122,
        "GUI:Keyboard",
        "STT:MainOptButtonKeyboard",
    ),
    category_button(0),
    category_button(1),
    category_button(2),
    MenuPageButtonSpec::new(MODS_BUTTON, 149 + 27 * CATEGORY_BUTTONS.len() as i32, "", ""),
];

/// `0xD5` as a family page (Session `+0x30D8` clear at the main menu): the
/// right-panel column is Keyboard and Network (`0x006092CB`), then Main Menu
/// (`0x0060982C`); the heading and status line sit at the family places.
/// VERA leaves Network (`0x5CD`) out: it opens the IPX settings page `0xD7`,
/// and VERA's LAN runs on IPv4 UDP. VERA's category buttons take the three
/// tiles under Keyboard, and VERA's Mods the one after them, where the build
/// has mods ([`HAS_MODS`]). Button captions come from the dialog's own labels.
pub(crate) const OPTIONS_PAGE: MenuPageSpec = MenuPageSpec {
    dialog: DialogResourceId(0x00D5),
    title_key: "GUI:OptionsMenu",
    stacked: if HAS_MODS {
        COLUMN
    } else {
        COLUMN.split_at(COLUMN.len() - 1).0
    },
    back: MenuPageButtonSpec::new(
        MAIN_MENU_BUTTON,
        346,
        "GUI:MainMenu",
        "STT:MainOptButtonBack",
    )
    .returning(0x05CB),
};

/// The launcher page's slide column: its top buttons, and whether a button
/// stands on the tile above Back. None for a page the launcher reaches only
/// through the older column.
pub(crate) fn launcher_slide_column(category: Category) -> Option<(u32, bool)> {
    match category {
        Category::LauncherMain => Some((4, HAS_MODS)),
        Category::Enhancements | Category::Experimental | Category::Extensions => Some((0, false)),
        _ => None,
    }
}

/// Whether both the authored controls and the retail panel column can fit
/// without scaling. Smaller windows use the fitted 800x600 Options page.
pub(crate) fn retail_column_fits(width: i32, height: i32) -> bool {
    width >= 800
        && height >= 600
        && right_panel_rects(width, height).tile_count > OPTIONS_PAGE.stacked.len() as i32
}

// A page in DLUs: the category's name in the first retail band heading's
// place (`GUI:DisplayOptions` at 20,18), then one column of rows from the
// Visual Details caption's place (89,38). Boxes keep the UI Options boxes' x
// and 15-DLU pitch. A slider's track sits 15 DLUs under its caption, as
// Visual Details' does, and the next row starts 9 DLUs under the track: at
// 640x480's 0.8 fit, 8 puts a stacked slider's edge where it maps back a
// pixel off, and that slider loses its frame art. A list's face hangs 16 px
// under its caption's top, as VERA's lists did on main's page, and the next
// row starts 4 px under the face.
const HEADING: (i32, i32) = (20, 18);
const ROW_X: i32 = 89;
const BOX_X: i32 = 93;
const FIRST_ROW: i32 = 38;
const BOX_PITCH: i32 = 15;
const SLIDER_PITCH: i32 = 37;
const LIST_PITCH: i32 = 27;
/// A box's width. Retail's are 130 DLUs, where VERA's longer captions, such as
/// "Custom End Game Banner", wrap, and a caption that wraps loses its second
/// line to the 10-DLU height.
const BOX_W: i32 = 160;
/// Width of the retail resolution list's face in the chrome atlas.
const OPTIONS_COMBO_W: i32 = 180;
const ESC_MENU_COLUMN_GAP: i32 = 18;
/// Retail's status help for the in-game Game Options Keyboard button, which
/// the in-game menu shows for its own (`app::input::pause_menu`).
pub(crate) const IN_GAME_KEYBOARD_HELP: &str = "STT:IGGameOptButtonKeyboard";
/// What a greyed control says on the in-game menu: a setting the next game
/// starts with ([`LauncherTrackbarId::fixed_in_match`]), or Check for Updates.
const NOT_IN_MATCH_HELP: &str = "VERA:NotInMatchHelp";
/// The HD art list's help while no HD art pack runs: what it needs.
const HD_LOOK_NEEDS_PACK_HELP: &str = "VERA:HdLookNeedsPack";
const SET_WINDOW_SIZE_LABEL: &str = "VERA:SetWindowSize";
/// The in-game page's first row. 8 DLUs below the main menu's to clear the
/// frame's top edge at 640x480, and a multiple of 8 so its sliders round to the
/// same authored heights ([`dlu_rect`] is `y * 13 / 8`).
const IN_GAME_FIRST_ROW: i32 = FIRST_ROW + 8;
/// The Game Controls page's first row on FF, under the internet controls
/// there (`PauseMenuLayout::raise_internet_group`).
const IN_GAME_FIRST_ROW_UNDER_FF_GROUP: i32 = IN_GAME_FIRST_ROW + 80;
/// Three display controls fit above the switches even below the Internet group.
const IN_GAME_DISPLAY_PITCH: i32 = 34;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OptionsSurface {
    Launcher,
    InGame,
    /// The settings area above the Esc menu's footer, in device pixels.
    EscMenu(RectPx),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LauncherOptionsLayout {
    /// The category whose page this is.
    pub(crate) category: Category,
    pub(crate) title: RectPx,
    pub(crate) warning: RectPx,
    /// Status line `0x695`.
    pub(crate) status_help: RectPx,
    /// Every control in hit and paint order: the column's buttons top to
    /// bottom (on the in-game menu, the ones it gives the column's rows),
    /// then the page's captions, settings and own buttons.
    pub(crate) controls: Vec<(Control, RectPx)>,
    /// The mapping the rects are in: `RETAIL_SCALE` centres the
    /// authored dialog in the window, otherwise the authored dialog is
    /// scaled to fit it, centred. Control sub-rects and art fits key on this.
    pub(crate) scale: ShellScale,
    /// The window, which a match shares: the zoom list depends on it.
    screen: (u32, u32),
    surface: OptionsSurface,
}

/// The rows of `settings` from `first_row` DLUs down, each authored rect put
/// on screen by `px`; returns where a further row would start, in DLUs.
fn page_rows(
    out: &mut Vec<(Control, RectPx)>,
    settings: &[Setting],
    first_row: i32,
    px: impl Fn(RectPx) -> RectPx,
) -> i32 {
    let dlu = |x, y, w, h| px(dlu_rect(x, y, w, h));
    let mut top = first_row;
    for &setting in settings {
        let caption = Control::Label(PageLabel::Caption(setting));
        let control = Control::Setting(setting);
        match setting {
            Setting::List(_) => {
                out.push((caption, dlu(ROW_X, top, 120, 10)));
                // The chrome atlas keys combo faces on their pixel size:
                // 180 is the retail resolution list's face.
                let at = dlu_rect(ROW_X, top, 0, 0);
                let face = RectPx::new(at.x, at.y + 16, OPTIONS_COMBO_W, COMBO_FACE_H);
                out.push((control, px(face)));
                top += LIST_PITCH;
            }
            // Trackbar art exists for retail's windows only: 150 DLUs with
            // a value plaque (Generate Map's), 120 without (Visual Details').
            // The sliders run one pixel wider and taller than the template
            // (retail stills: 181x22 and 129x22).
            Setting::Slider(id) => {
                let width = if id.plaque_reserve() > 0 { 150 } else { 120 };
                if width == 150 {
                    out.push((caption, dlu(ROW_X, top, 150, 10)));
                } else {
                    // A level number needs a narrow box; a step name, such
                    // as Visual Details' "Medium", half the track.
                    let step_w = match id {
                        LauncherTrackbarId::HouseColorStrength => 20,
                        LauncherTrackbarId::BattlefieldZoom => 28,
                        id if id.is_in_game_scale() => 28,
                        _ => 60,
                    };
                    out.push((caption, dlu(ROW_X, top, 120 - step_w, 10)));
                    let step = Control::Label(PageLabel::Step(id));
                    out.push((step, dlu(ROW_X + 120 - step_w, top, step_w, 10)));
                }
                out.push((control, px(child_window(ROW_X, top + 15, width, 13))));
                top += SLIDER_PITCH;
            }
            Setting::Checkbox(_) => {
                out.push((control, dlu(BOX_X, top, BOX_W, 10)));
                top += BOX_PITCH;
            }
        }
    }
    top
}

impl LauncherOptionsLayout {
    /// Gamemd's centred `0xD5`: the authored dialog placed in the window at
    /// `RETAIL_SCALE`, or fitted where the panel is too short for the
    /// column ([`retail_column_fits`]).
    pub(crate) fn new(width: i32, height: i32, category: Category) -> Self {
        let scale = if retail_column_fits(width, height) {
            crate::ui::shell::geom::RETAIL_SCALE
        } else {
            crate::ui::shell::geom::shell_scale(width, height)
        };
        Self::build(width, height, scale, category)
    }

    /// VERA's wide launcher page (`[VERA] WideMainMenu=`): the right panel at
    /// the window's right edge and the main page's settings in three columns
    /// beside it. Enhancements, Experimental and Extensions keep their rows
    /// where the 4:3 page has them, the middle of that space, so only the
    /// panel moves. All four pages go wide together. None in a window that
    /// cannot hold the columns, and for a page the launcher does not show.
    pub(crate) fn wide(width: i32, height: i32, category: Category) -> Option<Self> {
        launcher_slide_column(category)?;
        let scale = crate::ui::shell::geom::shell_scale(width, height).anchored_right();
        let docked = scale.dialog_rect().x;
        let spare = (docked as f32 / scale.factor()).floor() as i32;
        let columns = launcher_pages::WideColumns::new(spare)?;
        // Whole authored pixels, so every control keeps its authored size.
        let dx = match category {
            Category::LauncherMain => 0,
            _ => -(spare / 2),
        };
        let panel = menu_page::compute_layout_on(&OPTIONS_PAGE, scale);
        let controls = launcher_pages::controls(category, &panel, Some(&columns), |rect| {
            scale.scale_rect(rect.translate(dx, 0))
        })?;
        let size = (width.max(0) as u32, height.max(0) as u32);
        Some(Self {
            category,
            title: panel.title,
            warning: panel.warning_monitor,
            status_help: panel.status_help.translate(-docked, 0),
            controls,
            scale,
            screen: size,
            surface: OptionsSurface::Launcher,
        })
    }

    /// Whether this is [`Self::wide`]'s: no other page stands off centre.
    pub(crate) fn is_wide(&self) -> bool {
        self.scale.is_anchored_right()
    }

    /// Where the wide main page rules a line under each section's heading.
    pub(crate) fn wide_heading_lines(&self) -> impl Iterator<Item = RectPx> + '_ {
        let px = |authored: f32| (authored * self.scale.factor()).round().max(1.0) as i32;
        let thick = px(1.0);
        let gap = px(4.0);
        self.controls
            .iter()
            .filter(|(control, _)| {
                self.is_wide() && matches!(control, Control::Label(PageLabel::Section(_)))
            })
            .map(move |&(_, rect)| RectPx::new(rect.x, rect.y + rect.h + gap, rect.w, thick))
    }

    /// The same dialog scaled to fit the window.
    pub(crate) fn responsive(width: i32, height: i32, category: Category) -> Self {
        let scale = crate::ui::shell::geom::shell_scale(width, height);
        Self::build(width, height, scale, category)
    }

    fn build(width: i32, height: i32, scale: ShellScale, category: Category) -> Self {
        // The scale centres a scaled page itself, so it takes no centring
        // offset of its own and every authored rect goes through the one scale.
        let stretch = !scale.is_unscaled();
        let (offset_x, offset_y) = if stretch {
            (0, 0)
        } else {
            (center_offset(width, 800), center_offset(height, 600))
        };
        let px = |rect: RectPx| scale.scale_rect(rect.translate(offset_x, offset_y));
        // The right-panel children follow the panel, not the dialog centring.
        let panel = if stretch {
            menu_page::compute_responsive_layout(&OPTIONS_PAGE, width as u32, height as u32)
        } else {
            menu_page::compute_layout(&OPTIONS_PAGE, width as u32, height as u32)
        };
        if let Some(controls) = launcher_pages::controls(category, &panel, None, px) {
            let size = (width.max(0) as u32, height.max(0) as u32);
            return Self {
                category,
                title: panel.title,
                warning: panel.warning_monitor,
                status_help: panel.status_help,
                controls,
                scale,
                screen: size,
                surface: OptionsSurface::Launcher,
            };
        }
        let keyboard = (
            KEYBOARD_BUTTON,
            LauncherButton::Exit(LauncherParentResult::Keyboard),
        );
        let column = std::iter::once(keyboard)
            .chain(
                CATEGORY_BUTTONS
                    .into_iter()
                    .zip(Category::ALL.map(LauncherButton::Category)),
            )
            .chain([
                (
                    MODS_BUTTON,
                    LauncherButton::Exit(LauncherParentResult::Mods),
                ),
                (
                    MAIN_MENU_BUTTON,
                    LauncherButton::Exit(LauncherParentResult::Back),
                ),
            ]);
        let mut controls: Vec<_> = column
            .filter_map(|(id, button)| Some((Control::Button(button), panel.button_rect(id)?)))
            .collect();
        controls.push((
            Control::Label(PageLabel::Heading),
            px(dlu_rect(HEADING.0, HEADING.1, 298, 10)),
        ));
        controls.push((
            Control::Label(PageLabel::Blank),
            px(dlu_rect(2, 355, 303, 12)),
        ));
        page_rows(&mut controls, &category.settings(), FIRST_ROW, px);
        let size = (width.max(0) as u32, height.max(0) as u32);
        Self {
            category,
            title: panel.title,
            warning: panel.warning_monitor,
            status_help: panel.status_help,
            controls,
            scale,
            screen: size,
            surface: OptionsSurface::Launcher,
        }
    }

    /// The ESC menu's Game Controls. Sliders and toggle switches have their
    /// own aligned columns, clear of the sidebar and the old Internet group.
    pub(crate) fn in_game(
        (width, height): (i32, i32),
        ff_group: bool,
        game_speed: bool,
        keyboard: bool,
        window: (u32, u32),
    ) -> Self {
        let px = |rect: RectPx| in_game_shell::ordinary_child_rect(rect, width, height);
        let first_row = if ff_group {
            IN_GAME_FIRST_ROW_UNDER_FF_GROUP
        } else {
            IN_GAME_FIRST_ROW
        };
        let (sliders, checks): (Vec<_>, Vec<_>) = Category::GameControls
            .settings()
            .into_iter()
            .filter(|setting| {
                *setting != Setting::Slider(LauncherTrackbarId::GameSpeed) || (game_speed && !ff_group)
            })
            .partition(|setting| matches!(setting, Setting::Slider(_)));
        let (display, original): (Vec<_>, Vec<_>) = sliders.into_iter().partition(
            |setting| matches!(setting, Setting::Slider(id)
                if id.is_in_game_scale() || *id == LauncherTrackbarId::BattlefieldZoom),
        );
        let (left_checks, right_checks): (Vec<_>, Vec<_>) = checks.into_iter().partition(|setting| {
            matches!(setting, Setting::Checkbox(LauncherCheckboxId::LockCursor | LauncherCheckboxId::PerformanceStats))
        });
        let mut controls = Vec::new();
        let left_end = page_rows(&mut controls, &original, first_row, |rect| {
            px(rect.translate(-32, 0))
        });
        let left_end = page_rows(&mut controls, &left_checks, left_end - 3, |rect| {
            let mut rect = px(rect.translate(-32, 0));
            rect.w = rect.w.min(208);
            rect
        });
        let mut right_row = first_row;
        for setting in display {
            page_rows(&mut controls, &[setting], right_row, |rect| px(rect.translate(210, 0)));
            right_row += IN_GAME_DISPLAY_PITCH;
        }
        page_rows(&mut controls, &right_checks, right_row, |rect| {
            let mut rect = px(rect.translate(210, 0));
            rect.w = rect.w.min((width - 180 - rect.x).max(0));
            rect
        });
        if keyboard {
            let rect = dlu_rect(ROW_X, left_end + 1, 83, 15).translate(-32, 0);
            controls.push((Control::Button(LauncherButton::InGameKeyboard), px(rect)));
        }

        let nothing = RectPx::new(0, 0, 0, 0);
        Self {
            category: Category::GameControls,
            title: nothing,
            warning: nothing,
            status_help: in_game_shell::status_line_rect(height),
            controls,
            scale: crate::ui::shell::geom::RETAIL_SCALE,
            screen: window,
            surface: OptionsSurface::InGame,
        }
    }

    /// Fit the settings between the top of the Allied box and its action row.
    /// The footer supplies the side margins and the native button dimensions.
    pub(crate) fn esc_menu(
        width: i32,
        height: i32,
        scale: ShellScale,
        text_width: impl Fn(&str) -> u32,
    ) -> Self {
        let modal = template_on(FOOTER_TEMPLATE, width, height, scale);
        let dialog = scale.base_rect(modal.dialog);
        let action = scale.base_rect(modal.button(0));
        let top = dialog.y + (action.y - dialog.y - action.h) / 2;
        let mut controls = Vec::new();
        let caption_w = (text_width(&tr(SET_WINDOW_SIZE_LABEL)) as i32)
            .min((dialog.w - 2 * (action.x - dialog.x) - ESC_MENU_COLUMN_GAP - action.w).max(0));
        let value_x = action.x + caption_w + ESC_MENU_COLUMN_GAP;
        let body = RectPx::new(
            action.x,
            dialog.y + 8,
            value_x + action.w - action.x,
            action.y - dialog.y - 16,
        );
        if HAS_SET_WINDOW_SIZE {
            controls.push((
                Control::Label(PageLabel::Localized(SET_WINDOW_SIZE_LABEL)),
                scale.scale_rect(RectPx::new(action.x, top + (action.h - 17) / 2, caption_w, 17)),
            ));
            controls.push((
                Control::Button(LauncherButton::SetWindowSize),
                scale.scale_rect(RectPx::new(value_x, top, action.w, action.h)),
            ));
        }
        let nothing = RectPx::new(0, 0, 0, 0);
        let size = (width.max(0) as u32, height.max(0) as u32);
        Self {
            category: Category::ALL[0],
            title: nothing,
            warning: nothing,
            status_help: nothing,
            controls,
            scale,
            screen: size,
            surface: OptionsSurface::EscMenu(scale.scale_rect(body)),
        }
    }

    /// `control`'s rect when this page has it.
    pub(crate) fn rect(&self, control: Control) -> Option<RectPx> {
        self.controls
            .iter()
            .find(|(candidate, _)| *candidate == control)
            .map(|(_, rect)| *rect)
    }

    /// The page's buttons, the column's first.
    #[cfg(all(test, tests_ui))]
    pub(crate) fn buttons(&self) -> impl Iterator<Item = (LauncherButton, RectPx)> + '_ {
        self.controls
            .iter()
            .filter_map(|&(control, rect)| match control {
                Control::Button(id) => Some((id, rect)),
                _ => None,
            })
    }

    /// The page's settings, top to bottom.
    #[cfg(test)]
    pub(crate) fn settings(&self) -> impl Iterator<Item = (Setting, RectPx)> + '_ {
        self.controls
            .iter()
            .filter_map(|&(control, rect)| match control {
                Control::Setting(setting) => Some((setting, rect)),
                _ => None,
            })
    }

    pub(crate) fn button_rect(&self, id: LauncherButton) -> Option<RectPx> {
        self.rect(Control::Button(id))
    }

    #[cfg(test)]
    pub(crate) fn trackbar_rect(&self, id: LauncherTrackbarId) -> Option<RectPx> {
        self.rect(Control::Setting(Setting::Slider(id)))
    }

    #[cfg(test)]
    pub(crate) fn checkbox_rect(&self, id: LauncherCheckboxId) -> Option<RectPx> {
        self.rect(Control::Setting(Setting::Checkbox(id)))
    }

    #[cfg(test)]
    pub(crate) fn combo_rect(&self, id: LauncherComboId) -> Option<RectPx> {
        self.rect(Control::Setting(Setting::List(id)))
    }
}

/// A list's rows on a layout, the row and text its face shows, and what a pick
/// of each row publishes.
pub(crate) struct LauncherList {
    pub(crate) rows: Vec<String>,
    pub(crate) shown: Option<usize>,
    pub(crate) face: String,
    picks: Vec<LauncherOptionsEvent>,
}

impl LauncherList {
    /// `choices` with `shown` on the face.
    fn new<T: PartialEq>(
        choices: Vec<T>,
        shown: &T,
        label: impl Fn(&T) -> String,
        pick: fn(T) -> LauncherOptionsEvent,
    ) -> Self {
        Self {
            rows: choices.iter().map(&label).collect(),
            shown: choices.iter().position(|choice| choice == shown),
            face: label(shown),
            picks: choices.into_iter().map(pick).collect(),
        }
    }
}

impl OptionsDialogState {
    /// Native61E3AF..61E44E drops held/drag state once MK_LBUTTON is absent.
    /// Focus loss is the host's authoritative lost-gesture boundary; an open
    /// list stays.
    pub(crate) fn shell_cancel_pointer_gesture(&mut self) {
        self.shell.gui.cancel_pointer();
    }

    /// Whether an open list or a held slider has the pointer, so nothing
    /// outside the dialog should answer it.
    pub(crate) fn shell_pointer_taken(&self) -> bool {
        self.shell_list_open() || self.shell.held_slider().is_some()
    }

    /// Whether a list is open.
    pub(crate) fn shell_list_open(&self) -> bool {
        self.shell.gui.popup().is_some()
    }

    /// Close the open list with its close sound. False when none was open.
    pub(crate) fn shell_close_list(&mut self) -> bool {
        let closed = self.shell.gui.close_popup();
        if closed {
            self.pending_cues.push(PageCue::ComboClose);
        }
        closed
    }

    /// The tree the page paints from, and the nodes' parent.
    pub(crate) fn shell_gui(&self) -> (&Gui, NodeId) {
        (&self.shell.gui, self.shell.panel)
    }

    /// The control whose node has `Prop::Id` `id`.
    pub(crate) fn shell_control(&self, id: i32) -> Option<Control> {
        self.shell.control(u16::try_from(id).ok()?)
    }

    /// Where the open list hangs, on the tree's geometry: under the painted
    /// face, its rows on this window's dropdown device metrics. Unlike the
    /// template's 74-DLU drop allocation (ComboDropWin `0x006180CF..0x00618205`,
    /// five whole rows), it grows with the choices, so it never scrolls.
    pub(crate) fn shell_popup_rect(&self) -> Option<RectPx> {
        let node = self.shell.gui.popup()?;
        Some(self.shell.gui.combo_drop_down(node)?.popup.rect)
    }

    /// The launcher volume captions center over their tracks on the 4:3
    /// page, where they stand side by side. Slider step
    /// names align to the right, and other labels align to the left.
    fn page_label(
        &self,
        layout: &LauncherOptionsLayout,
        label: PageLabel,
    ) -> (Cow<'_, str>, ShellAlign) {
        let text = match label {
            PageLabel::Heading => self.text(layout.category.heading()),
            PageLabel::Section(category) => self.text(category.heading()),
            PageLabel::Caption(Setting::Slider(LauncherTrackbarId::GameSpeed)) => {
                self.game_speed_caption.as_str().into()
            }
            PageLabel::Caption(setting @ Setting::Slider(id))
                if layout.category == Category::LauncherMain
                    && !layout.is_wide()
                    && id.is_audio() =>
            {
                return (self.text(setting.text().0), ShellAlign::H_CENTER);
            }
            PageLabel::Caption(setting) => self.text(setting.text().0),
            PageLabel::Localized(key) => tr(key).into(),
            PageLabel::Step(id) => return (self.slider_step(id), ShellAlign::H_RIGHT),
            PageLabel::Blank => self.labels.get("GUI:Blank").into(),
        };
        (text, ShellAlign::NONE)
    }

    /// The step name a plaque-less slider prints; a plaque slider shows its
    /// value on the plaque instead. VERA's Team Color Strength prints the
    /// level its position stands for, so the player never sees a 0 for
    /// gamemd's own colours.
    fn slider_step(&self, id: LauncherTrackbarId) -> Cow<'_, str> {
        let position = usize::from(self.trackbar_position(id));
        Cow::Borrowed(match id {
            LauncherTrackbarId::BattlefieldZoom => {
                return Cow::Owned(format!("{}%", self.battlefield_zoom_percent));
            }
            id if id.is_in_game_scale() => {
                return Cow::Owned((position + 1).to_string());
            }
            LauncherTrackbarId::GameSpeed | LauncherTrackbarId::Scroll => {
                crate::ui::shell::game_speed::level_caption(position as i32)
            }
            LauncherTrackbarId::HouseColorStrength => {
                return Cow::Owned(self.house_color_strength().to_string());
            }
            _ => id
                .steps()
                .get(position)
                .map_or("", |key| self.labels.get(key)),
        })
    }

    /// A box's text: its caption, or in the Esc menu's two columns, where the
    /// setting is already named on the left, Yes or No.
    pub(super) fn shell_checkbox_face_text(
        &self,
        layout: &LauncherOptionsLayout,
        id: LauncherCheckboxId,
    ) -> Cow<'_, str> {
        match layout.surface {
            OptionsSurface::EscMenu(_) => {
                let checked = self.shell_checkbox_checked(id);
                self.labels
                    .get(if checked { "GUI:Yes" } else { "GUI:No" })
                    .into()
            }
            _ => self.text(Setting::Checkbox(id).text().0),
        }
    }

    pub(crate) fn shell_button_label(&self, id: LauncherButton) -> Cow<'_, str> {
        self.text(match id {
            LauncherButton::Exit(LauncherParentResult::Keyboard)
            | LauncherButton::InGameKeyboard => "GUI:Keyboard",
            LauncherButton::Exit(LauncherParentResult::Back) => "GUI:MainMenu",
            LauncherButton::Exit(LauncherParentResult::Mods) => crate::ui::mods_shell::TITLE_KEY,
            LauncherButton::Exit(LauncherParentResult::Terminal) => return Cow::Borrowed(""),
            LauncherButton::Category(Category::LauncherMain) => "VERA:Previous",
            LauncherButton::Category(category) => category.heading(),
            LauncherButton::SetWindowSize => {
                let (width, height) = self.launch_window_size;
                return Cow::Owned(format!("{width}x{height}"));
            }
        })
    }

    /// Whether `id` is the column button of the page that shows.
    pub(crate) fn shell_button_selected(&self, id: LauncherButton) -> bool {
        id == LauncherButton::Category(self.category)
    }

    /// The dialog's heading, the same on every page.
    pub(crate) fn shell_title_text(&self) -> &str {
        self.labels.get("GUI:OptionsMenu")
    }

    fn shell_list(&self, combo: LauncherComboId) -> LauncherList {
        use LauncherOptionsEvent as E;
        let v = &self.values;
        match combo {
            LauncherComboId::Antialiasing => LauncherList::new(
                crate::ui::main_menu_dialogs::options::Antialiasing::choices(),
                &v.antialiasing,
                |mode| mode.label(),
                E::AntialiasingSelected,
            ),
            LauncherComboId::HdLook if !v.hd_look_available => LauncherList::new(
                super::HdLook::choices_without_pack(),
                &super::HdLook::Off,
                |look| look.label(),
                E::HdLookSelected,
            ),
            LauncherComboId::HdLook => LauncherList::new(
                super::HdLook::choices(),
                &v.hd_look,
                |look| look.label(),
                E::HdLookSelected,
            ),
            LauncherComboId::Language => {
                let tags = self
                    .languages
                    .iter()
                    .map(|choice| choice.tag.clone())
                    .collect();
                let label = |tag: &String| {
                    self.languages
                        .iter()
                        .find(|choice| &choice.tag == tag)
                        .map_or_else(|| tag.clone(), |choice| choice.name.clone())
                };
                LauncherList::new(tags, &self.language, label, E::LanguageSelected)
            }
        }
    }

    /// The status help the line shows, a string-table or `VERA:` key: what
    /// the last dialog hit test wrote. While a slider or button holds the
    /// mouse capture, or a list is open, the dialog gets no hit test and the
    /// text stays.
    pub(crate) fn shell_status_help(&self) -> Option<&str> {
        self.shell.status_help.as_deref()
    }

    /// Status help (`0x00604729..0x00604838`) for `control`.
    fn control_help(
        &self,
        control: Control,
        layout: &LauncherOptionsLayout,
    ) -> Option<&'static str> {
        let id = match control {
            Control::Label(_) => return None,
            // A slider greyed for want of sound keeps its own help.
            Control::Setting(Setting::Slider(id)) if self.in_match && id.fixed_in_match() => {
                return Some(NOT_IN_MATCH_HELP);
            }
            // Without an HD art pack the HD art list says what it needs.
            Control::Setting(Setting::List(LauncherComboId::HdLook))
                if !self.values.hd_look_available =>
            {
                return Some(HD_LOOK_NEEDS_PACK_HELP);
            }
            Control::Setting(setting) => return Some(setting.text().1),
            Control::Button(id) => id,
        };
        let in_game = layout.surface == OptionsSurface::InGame;
        Some(match id {
            LauncherButton::Category(category) => return category.help(),
            LauncherButton::Exit(LauncherParentResult::Mods) => {
                crate::ui::mods_shell::BUTTON_HELP_KEY
            }
            // The main menu's Esc box has no status line; the in-game
            // menu has.
            LauncherButton::SetWindowSize => return in_game.then_some("VERA:SetWindowSizeHelp"),
            // Retail's strings for the in-game Game Options buttons.
            LauncherButton::InGameKeyboard => IN_GAME_KEYBOARD_HELP,
            LauncherButton::Exit(LauncherParentResult::Keyboard) if in_game => {
                IN_GAME_KEYBOARD_HELP
            }
            LauncherButton::Exit(LauncherParentResult::Keyboard) => COLUMN[0].tooltip_key,
            LauncherButton::Exit(LauncherParentResult::Back | LauncherParentResult::Terminal) => {
                OPTIONS_PAGE.back.tooltip_key
            }
        })
    }

    /// The layout's controls as nodes: their rects, values, texts, enabled
    /// states and help.
    fn shell_wanted(&self, layout: &LauncherOptionsLayout) -> Vec<(Control, NodeSpec)> {
        let esc_menu = match layout.surface {
            OptionsSurface::EscMenu(body) => Some(body),
            _ => None,
        };
        let control_spec = |control: Control, rect: RectPx| {
            let kind = match control {
                Control::Label(_) => NodeKind::Text,
                Control::Setting(Setting::Slider(_)) => NodeKind::Trackbar,
                Control::Setting(Setting::Checkbox(_)) => NodeKind::Checkbox,
                Control::Setting(Setting::List(_)) => NodeKind::Combo,
                Control::Button(_) => NodeKind::Button,
            };
            let mut node = NodeSpec::new(kind).with(Prop::Rect, Value::Rect(rect));
            if let Some(help) = self.control_help(control, layout) {
                node = node.tooltip(help);
            }
            match control {
                Control::Label(label) => {
                    let (caption, align) = self.page_label(layout, label);
                    node.with(Prop::Text, Value::Text(caption.into_owned()))
                        .with(Prop::Align, Value::Int(i32::from(align.0)))
                }
                Control::Setting(Setting::Slider(id)) => {
                    let base = id.value_base();
                    let position = self.trackbar_position(id);
                    let maximum = self.trackbar_maximum(id);
                    node.with(Prop::Min, Value::Int(base))
                        .with(Prop::Max, Value::Int(base + i32::from(maximum)))
                        .with(Prop::Step, Value::Int(1))
                        .with(Prop::Pos, Value::Int(base + i32::from(position)))
                        .with(
                            Prop::ShowValue,
                            Value::Bool(
                                if layout.category == Category::Enhancements
                                    && layout.surface == OptionsSurface::Launcher
                                {
                                    launcher_pages::shows_value(id)
                                } else {
                                    id.plaque_reserve() > 0
                                },
                            ),
                        )
                        .with(Prop::Enabled, Value::Bool(self.trackbar_enabled(id)))
                }
                // The boxes toggle on the press (`0x006163A0`).
                Control::Setting(Setting::Checkbox(id)) => {
                    node = node
                        .with(Prop::Checked, Value::Bool(self.shell_checkbox_checked(id)))
                        .with(
                            Prop::Text,
                            Value::Text(self.shell_checkbox_face_text(layout, id).into_owned()),
                        );
                    match esc_menu {
                        // The label and the Yes/No value are both part of this row.
                        Some(body) => node.with(
                            Prop::HitRect,
                            Value::Rect(RectPx {
                                x: body.x,
                                w: body.w,
                                ..rect
                            }),
                        ),
                        None => node,
                    }
                }
                // VERA's lists open from anywhere on their face; a pick
                // publishes even the row the face shows.
                Control::Setting(Setting::List(combo)) => {
                    let list = self.shell_list(combo);
                    node = node
                        .with(Prop::Selected, Value::Int(list.shown.unwrap_or(0) as i32))
                        .with(Prop::Text, Value::Text(list.face))
                        .with(Prop::Items, Value::Items(list.rows))
                        // The face's text 3 px in, clear of the arrow.
                        .with(Prop::TextInset, Value::Rect(RectPx::new(3, 0, 20, 0)))
                        .with(Prop::OpenAnywhere, Value::Bool(true));
                    match esc_menu {
                        // Keep the list in the control column and lift it just
                        // enough to clear the footer. Extra installed languages
                        // can use the window above the panel as well.
                        Some(body) => node.with(Prop::PopupBottom, Value::Int(body.y + body.h)),
                        None => node,
                    }
                }
                // A disabled button takes the press and does nothing. The page
                // that shows keeps its column button lit (612B70 record+C5).
                Control::Button(id) => node
                    .with(Prop::Enabled, Value::Bool(true))
                    .with(
                        Prop::Text,
                        Value::Text(self.shell_button_label(id).into_owned()),
                    )
                    .with(Prop::Toggled, Value::Bool(self.shell_button_selected(id))),
            }
        };
        layout
            .controls
            .iter()
            .map(|&(control, rect)| (control, control_spec(control, rect)))
            .collect()
    }

    /// Bring the tree in line with `layout` and the values. Every pointer
    /// message does first; the hosts do before they paint.
    pub(crate) fn shell_sync(&mut self, layout: &LauncherOptionsLayout) {
        let wanted = self.shell_wanted(layout);
        self.shell.sync(wanted, layout.scale);
    }

    /// A move: the tree updates hover, a held slider and the open list's hot
    /// row; the status line follows the hit test unless a press holds the
    /// mouse or a list is open.
    fn shell_pointer_moved(&mut self, x: i32, y: i32) {
        let held = self.shell.gui.pressed().is_some() || self.shell_list_open();
        self.shell.input(InputEvent::PointerMove { x, y });
        if !held {
            self.shell.status_help = page::hovered_help(&self.shell.gui, self.shell.gui.hovered());
        }
    }

    /// The caller routes all pointer messages here while this parent is topmost.
    pub(crate) fn shell_mouse_down(&mut self, x: i32, y: i32, layout: &LauncherOptionsLayout) {
        self.shell_sync(layout);
        let down = InputEvent::PointerDown {
            x,
            y,
            button: MouseButton::Left,
        };
        if self.shell_list_open() {
            // ComboDropWin 0x0060E4E9..0x0060E500 plays Rules+0x1A8
            // (GUIComboCloseSound) before selection or outside dismissal.
            self.shell.input(down);
            self.shell_events();
            self.shell.status_help = None;
            return;
        }
        if self.shell.held_slider().is_some() {
            return;
        }
        self.shell_pointer_moved(x, y);
        self.shell.input(down);
        self.shell_events();
    }

    pub(crate) fn shell_mouse_move(&mut self, x: i32, y: i32, layout: &LauncherOptionsLayout) {
        self.shell_sync(layout);
        self.shell_pointer_moved(x, y);
        self.shell_events();
    }

    pub(crate) fn shell_mouse_up(&mut self, x: i32, y: i32, layout: &LauncherOptionsLayout) {
        self.shell_sync(layout);
        let up = InputEvent::PointerUp {
            x,
            y,
            button: MouseButton::Left,
        };
        // A slider lets go before the hit test runs again; a button's release
        // still sees its own capture.
        let held = self.shell.held_slider();
        if held.is_some() {
            self.shell.input(up);
            self.shell_pointer_moved(x, y);
        } else {
            self.shell_pointer_moved(x, y);
            self.shell.input(up);
        }
        self.shell_events();
        // Moving this slider changes the menu's coordinate space. Keep its
        // geometry fixed until the pointer releases it.
        if let Some(id @ LauncherTrackbarId::InGameUiScale) = held {
            let percent = id.scale_percent(self.trackbar_position(id));
            self.pending_events
                .push(LauncherOptionsEvent::InGameUiScaleChanged(percent));
        }
    }

    /// What the tree's widgets did, in order ([`page::page_events`]): their
    /// cues wait for the host, and the dialog acts on the rest. gamemd-derived:
    /// ordinary `0xD5` owner-draw buttons emit `GUIMainButtonSound` on
    /// admitted primary mouse-down; `OptionsClass__ShowLauncherDialog @
    /// 0x0055FC80` observes the distinct Back/Keyboard result only on the
    /// later activation release. Like gamemd's combo owner `0x00617250`, a
    /// press on a list emits GUIComboOpen first.
    fn shell_events(&mut self) {
        let raw = self.shell.gui.drain_events();
        for event in page::page_events(&self.shell.gui, raw) {
            let id = match event {
                PageEvent::Cue(cue) => {
                    self.pending_cues.push(cue);
                    continue;
                }
                PageEvent::Toggled(id, _)
                | PageEvent::Picked(id, _)
                | PageEvent::Slid { id, .. }
                | PageEvent::Activated(id) => id,
                _ => continue,
            };
            // A page switch earlier in the batch leaves no control here.
            let Some(control) = self.shell.control(id) else {
                continue;
            };
            match (event, control) {
                (PageEvent::Toggled(_, on), Control::Setting(Setting::Checkbox(id))) => {
                    self.set_checkbox(id, on)
                }
                (PageEvent::Slid { value, .. }, Control::Setting(Setting::Slider(id))) => {
                    if let Ok(position) = u8::try_from(value - id.value_base()) {
                        self.set_trackbar_position(id, position);
                    }
                }
                (PageEvent::Picked(_, row), Control::Setting(Setting::List(combo))) => {
                    let picks = self.shell_list(combo).picks;
                    let row = usize::try_from(row).ok();
                    if let Some(pick) = row.and_then(|row| picks.into_iter().nth(row)) {
                        self.publish(pick);
                    }
                }
                (PageEvent::Activated(_), Control::Button(id)) => self.activate_button(id),
                _ => {}
            }
        }
    }

    /// A button's release over itself.
    fn activate_button(&mut self, id: LauncherButton) {
        let event = match id {
            LauncherButton::Exit(result) => return self.request_result(result),
            LauncherButton::Category(category) => return self.select_category(category),
            LauncherButton::SetWindowSize => LauncherOptionsEvent::SetWindowSizeRequested,
            LauncherButton::InGameKeyboard => LauncherOptionsEvent::InGameKeyboardRequested,
        };
        self.pending_events.push(event);
    }
}

/// An open list, for tests: one row per choice, in order.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LauncherComboPopup {
    pub(crate) combo: LauncherComboId,
    pub(crate) rect: RectPx,
    pub(crate) row_height: i32,
    pub(crate) rows: usize,
    pub(crate) selected: usize,
    pub(crate) hovered: Option<usize>,
}

#[cfg(test)]
impl LauncherComboPopup {
    pub(crate) fn row_rect(self, row: usize) -> RectPx {
        let y = self.rect.y + row as i32 * self.row_height;
        RectPx::new(self.rect.x, y, self.rect.w, self.row_height)
    }
}

#[cfg(test)]
impl OptionsDialogState {
    pub(crate) fn shell_trackbar_thumb_left(
        &self,
        id: LauncherTrackbarId,
        window: RectPx,
        scale: ShellScale,
    ) -> i32 {
        let range = vera20k_gui::shell::trackbar::TrackbarRange {
            reserve: id.plaque_reserve(),
            ..vera20k_gui::shell::trackbar::TrackbarRange::new(
                0,
                i32::from(self.trackbar_maximum(id)),
                1,
            )
        };
        range.thumb_left_in(i32::from(self.trackbar_position(id)), window, scale)
    }

    /// The slider holding the mouse, and whether it follows the pointer.
    #[cfg(test)]
    pub(crate) fn shell_trackbar_hold(&self) -> Option<(LauncherTrackbarId, bool)> {
        self.shell
            .held_slider()
            .map(|id| (id, self.shell.gui.dragging()))
    }

    /// The open list as the tree hangs it, and the row its face showed.
    pub(crate) fn shell_popup(&self, _: &LauncherOptionsLayout) -> Option<LauncherComboPopup> {
        let node = self.shell.gui.popup()?;
        let Some(Control::Setting(Setting::List(combo))) = self.shell.control_of(node) else {
            return None;
        };
        let open = self.shell.gui.combo_drop_down(node)?;
        let selected = match self.shell.gui.get(node, Prop::Selected) {
            Ok(Some(Value::Int(row))) => *row as usize,
            _ => 0,
        };
        Some(LauncherComboPopup {
            combo,
            rect: open.popup.rect,
            row_height: open.popup.row_height,
            rows: open.popup.total,
            selected,
            hovered: open.hot_row,
        })
    }
}

#[cfg(all(test, tests_ui))]
mod tests {
    use super::*;
    use crate::ui::main_menu_dialogs::options::{
        DisplayChoice, DisplayTarget, LauncherOptionsLabels, LauncherOptionsValues,
    };
    use crate::ui::shell::pause_menu::{PauseMenuLayout, PauseMenuTemplate, pause_menu_layout};

    fn state() -> OptionsDialogState {
        OptionsDialogState::new(
            LauncherOptionsLabels::resolve(&|_| None),
            LauncherOptionsValues::default(),
            Zoom::Auto,
            true,
            vec![
                DisplayChoice {
                    id: "\\\\.\\DISPLAY1".to_owned(),
                    width: 1920,
                    height: 1080,
                    refresh_millihertz: Some(60_000),
                },
                DisplayChoice {
                    id: "\\\\.\\DISPLAY2".to_owned(),
                    width: 2560,
                    height: 1440,
                    refresh_millihertz: Some(144_000),
                },
            ],
            DisplayTarget::Auto,
        )
    }

    /// A category's page in the retail 800x600 window.
    fn page(category: Category) -> LauncherOptionsLayout {
        LauncherOptionsLayout::new(800, 600, category)
    }

    fn button(layout: &LauncherOptionsLayout, id: LauncherButton) -> RectPx {
        layout
            .button_rect(id)
            .unwrap_or_else(|| panic!("{id:?} on the {:?} page", layout.category))
    }

    fn trackbars(layout: &LauncherOptionsLayout) -> Vec<(LauncherTrackbarId, RectPx)> {
        let slider = |(setting, rect)| match setting {
            Setting::Slider(id) => Some((id, rect)),
            _ => None,
        };
        layout.settings().filter_map(slider).collect()
    }

    fn combos(layout: &LauncherOptionsLayout) -> Vec<(LauncherComboId, RectPx)> {
        let list = |(setting, rect)| match setting {
            Setting::List(id) => Some((id, rect)),
            _ => None,
        };
        layout.settings().filter_map(list).collect()
    }

    fn labels(layout: &LauncherOptionsLayout) -> Vec<(RectPx, PageLabel)> {
        let label = |&(control, rect): &(Control, RectPx)| match control {
            Control::Label(label) => Some((rect, label)),
            _ => None,
        };
        layout.controls.iter().filter_map(label).collect()
    }

    /// The status help after the pointer moves to `(x, y)`.
    fn help_at(
        state: &mut OptionsDialogState,
        x: i32,
        y: i32,
        layout: &LauncherOptionsLayout,
    ) -> Option<String> {
        state.shell_mouse_move(x, y, layout);
        state.shell_status_help().map(str::to_owned)
    }

    fn disjoint(a: RectPx, b: RectPx) -> bool {
        a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y
    }

    /// The launcher page's Mods stands on the tile right above Main Menu,
    /// and a press there opens Mods.
    #[test]
    fn launcher_mods_slot_and_gui_hit_rect_are_next_to_main_menu() {
        for (w, h) in [(640, 480), (800, 600), (1536, 1152)] {
            let layout = LauncherOptionsLayout::responsive(w, h, Category::LauncherMain);
            let mods = LauncherButton::Exit(LauncherParentResult::Mods);
            assert_eq!(layout.button_rect(mods).is_some(), HAS_MODS);
            if let Some(rect) = layout.button_rect(mods) {
                let back = button(&layout, LauncherButton::Exit(LauncherParentResult::Back));
                assert_eq!((rect.x, rect.y + rect.h, rect.w), (back.x, back.y, back.w));
                let mut dialog = state();
                dialog.shell_mouse_down(rect.x + 4, rect.y + 4, &layout);
                dialog.shell_mouse_up(rect.x + 4, rect.y + 4, &layout);
                assert_eq!(
                    dialog.drain_output().result,
                    Some(LauncherParentResult::Mods)
                );
            }
        }
    }

    #[test]
    fn launcher_main_centers_the_volume_captions() {
        use LauncherCheckboxId as Check;
        use LauncherTrackbarId as Slider;

        for (w, h) in [(640, 480), (800, 600), (1600, 1200)] {
            let layout = LauncherOptionsLayout::new(w, h, Category::LauncherMain);
            let mut dialog = state();
            dialog.select_category(Category::LauncherMain);
            assert!(layout.checkbox_rect(Check::LockCursor).is_some());
            assert_client_display_controls_absent(&layout);
            let labels = labels(&layout);
            let wanted = dialog.shell_wanted(&layout);
            let [score, sound, voice] = [Slider::Score, Slider::Sound, Slider::Voice].map(|id| {
                let setting = Setting::Slider(id);
                let label = PageLabel::Caption(setting);
                let track = layout.trackbar_rect(id).unwrap();
                let caption = labels.iter().find(|(_, l)| *l == label).unwrap().0;
                assert_eq!((caption.x, caption.w), (track.x, track.w));
                assert_eq!(dialog.page_label(&layout, label).1, ShellAlign::H_CENTER);
                let (_, node) = wanted
                    .iter()
                    .find(|(control, _)| *control == Control::Setting(setting))
                    .unwrap();
                assert!(node.props.contains(&(Prop::ShowValue, Value::Bool(true))));
                track
            });
            assert_eq!((score.w, score.y), (sound.w, sound.y));
            assert_eq!((score.w, score.y), (voice.w, voice.y));
            assert_eq!(sound.x - score.x, voice.x - sound.x);
            let thumb = dialog.shell_trackbar_thumb_left(Slider::Sound, sound, layout.scale);
            dialog.shell_mouse_down(sound.x + thumb + 5, sound.y + sound.h - 3, &layout);
            assert_eq!(dialog.shell_trackbar_hold(), Some((Slider::Sound, true)));
            dialog.shell_mouse_up(sound.x + thumb + 5, sound.y + sound.h - 3, &layout);
        }
    }

    #[test]
    fn launcher_extensions_keep_only_the_vera_controls() {
        use LauncherComboId::HdLook;

        for (width, height) in [(800, 600), (1920, 1080)] {
            let layout = LauncherOptionsLayout::responsive(width, height, Category::Extensions);
            let hd = layout.combo_rect(HdLook).unwrap();
            let checks: Vec<_> = layout
                .settings()
                .filter_map(|(setting, rect)| match setting {
                    Setting::Checkbox(_) => Some(rect),
                    Setting::List(id) => {
                        assert_eq!(id, HdLook);
                        None
                    }
                    _ => panic!("unexpected setting on Extensions: {setting:?}"),
                })
                .collect();
            assert_eq!(checks.len(), 4 + usize::from(cfg!(target_os = "android")));
            for rect in checks {
                assert_eq!((rect.x, rect.w), (hd.x, hd.w));
                assert!(rect.y + rect.h < hd.y);
            }

            let mut dialog = state();
            dialog.select_category(Category::Extensions);
            dialog.values.hd_look_available = true;
            dialog.shell_mouse_down(hd.x + hd.w / 2, hd.y + hd.h / 2, &layout);
            let popup = dialog.shell_popup(&layout).unwrap();
            assert_eq!(popup.combo, HdLook);
            assert!(popup.rect.y + popup.rect.h <= layout.status_help.y);
            let first = popup.row_rect(0);
            dialog.shell_mouse_down(first.x + 2, first.y + 2, &layout);
            assert!(dialog.shell_popup(&layout).is_none());
            assert_eq!(dialog.drain_output().events.len(), 1);
        }
    }

    #[test]
    fn enhancements_antialiasing_menu_selects_smaa_and_fxaa() {
        use crate::ui::main_menu_dialogs::options::Antialiasing;

        for (width, height) in [(640, 480), (1920, 1080)] {
            let layout = LauncherOptionsLayout::responsive(width, height, Category::Enhancements);
            let face = layout.combo_rect(LauncherComboId::Antialiasing).unwrap();
            assert!(face.y + face.h <= layout.status_help.y);
            let mut dialog = state();
            dialog.select_category(Category::Enhancements);
            for (row, mode) in [(2, Antialiasing::Smaa1x), (1, Antialiasing::Fxaa)] {
                dialog.shell_mouse_down(face.x + face.w / 2, face.y + face.h / 2, &layout);
                let popup = dialog.shell_popup(&layout).unwrap();
                assert_eq!(popup.combo, LauncherComboId::Antialiasing);
                let row = popup.row_rect(row);
                dialog.shell_mouse_down(row.x + 2, row.y + row.h / 2, &layout);
                assert_eq!(dialog.values.antialiasing, mode);
                assert_eq!(
                    dialog.drain_output().events,
                    [LauncherOptionsEvent::AntialiasingSelected(mode)]
                );
            }
        }
    }

    #[test]
    fn esc_menu_places_live_sliders_and_switches_in_two_columns() {
        use crate::render::skirmish_shell_chrome::trackbar_frame_slot;
        use LauncherCheckboxId as Check;
        for (size, internet) in [
            ((640, 480), false),
            ((640, 480), true),
            ((800, 600), false),
            ((1920, 1080), true),
        ] {
            let (width, height) = size;
            let mut menu = pause_menu_layout(
                width, height, in_game_shell::allied_fixture_layout(width, height), [125, 25],
                if internet { PauseMenuTemplate::Internet } else { PauseMenuTemplate::Offline },
            );
            menu.raise_internet_group();
            let layout = LauncherOptionsLayout::in_game(size, internet, true, false, (800, 600));
            assert!(layout.buttons().next().is_none());
            assert_eq!(layout.trackbar_rect(LauncherTrackbarId::GameSpeed).is_some(), !internet);
            for id in [
                LauncherTrackbarId::Scroll, LauncherTrackbarId::Score,
                LauncherTrackbarId::Sound, LauncherTrackbarId::Voice,
                LauncherTrackbarId::InGameUiScale, LauncherTrackbarId::InGameTextScale,
                LauncherTrackbarId::BattlefieldZoom,
            ] {
                assert!(layout.trackbar_rect(id).is_some(), "{id:?}");
            }
            for id in [
                Check::TargetLines, Check::ShowHidden, Check::Tooltips, Check::RightClickOrders,
                Check::MinimapBeacons, Check::LockCursor, Check::PerformanceStats,
                Check::MouseWheelZoom,
            ] {
                assert!(layout.checkbox_rect(id).is_some(), "{id:?}");
            }
            let zoom = layout.trackbar_rect(LauncherTrackbarId::BattlefieldZoom).unwrap();
            let wheel = layout.checkbox_rect(Check::MouseWheelZoom).unwrap();
            assert!(wheel.x >= zoom.x && wheel.y - (zoom.y + zoom.h) <= 12);
            for (id, rect) in trackbars(&layout) {
                assert!(trackbar_frame_slot(id.plaque_reserve() > 0, rect.w, rect.h).is_some());
            }
            let mut rects: Vec<_> = layout.controls.iter().map(|(_, rect)| *rect).collect();
            rects.extend(menu.internet.map(|group| group.group));
            for (index, a) in rects.iter().enumerate() {
                assert!(a.x >= 0 && a.y >= 0 && a.x + a.w <= width - 168
                    && a.y + a.h <= layout.status_help.y, "{size:?}: {a:?}");
                for b in &rects[index + 1..] {
                    assert!(disjoint(*a, *b), "{size:?}: {a:?} overlaps {b:?}");
                }
            }
            let fallback = LauncherOptionsLayout::in_game(size, internet, true, true, (800, 600));
            let keyboard = fallback.button_rect(LauncherButton::InGameKeyboard).unwrap();
            assert!(keyboard.y + keyboard.h <= fallback.status_help.y);
            assert!(rects.iter().all(|&r| disjoint(r, keyboard)));
        }
    }

    #[test]
    fn esc_display_controls_apply_at_their_own_pointer_events() {
        use LauncherOptionsEvent as Event;
        use LauncherTrackbarId as Slider;
        let layout = LauncherOptionsLayout::in_game((800, 600), false, true, false, (800, 600));
        let mut dialog = state();
        dialog.select_category(Category::GameControls);
        for (id, initial_level, event) in [
            (Slider::InGameUiScale, "2", Event::InGameUiScaleChanged(300)),
            (Slider::InGameTextScale, "1", Event::InGameTextScaleChanged(400)),
        ] {
            assert_eq!(dialog.trackbar_maximum(id), 9);
            assert_eq!(dialog.slider_step(id), initial_level);
            let rect = layout.trackbar_rect(id).unwrap();
            let y = rect.y + rect.h - 3;
            let thumb = dialog.shell_trackbar_thumb_left(id, rect, layout.scale);
            dialog.shell_mouse_down(rect.x + thumb + 5, y, &layout);
            dialog.shell_mouse_move(rect.x + rect.w + 10, y, &layout);
            let drag = dialog.drain_output().events;
            assert_eq!(dialog.slider_step(id), "10");
            dialog.shell_mouse_up(rect.x + rect.w + 10, y, &layout);
            let release = dialog.drain_output().events;
            if id == Slider::InGameUiScale {
                assert!(drag.is_empty());
                assert_eq!(release, [event]);
            } else {
                assert_eq!(drag, [event]);
                assert!(release.is_empty());
            }
        }
        let id = LauncherCheckboxId::MouseWheelZoom;
        let rect = layout.checkbox_rect(id).unwrap();
        dialog.shell_mouse_down(rect.x + 5, rect.y + 5, &layout);
        dialog.shell_mouse_up(rect.x + 5, rect.y + 5, &layout);
        assert_eq!(dialog.drain_output().events, [Event::Toggled(id, true)]);
    }

    #[test]
    fn game_and_scroll_speed_show_eight_levels_and_keep_their_own_values() {
        use LauncherTrackbarId as Slider;
        let mut dialog = state();
        assert!(dialog.shell_checkbox_checked(LauncherCheckboxId::LockCursor));
        for position in 0..=7 {
            dialog.set_in_game_controls(String::new(), 7, position);
            dialog.set_trackbar_position(Slider::Scroll, position);
            let caption = (position + 1).to_string();
            assert_eq!(dialog.slider_step(Slider::GameSpeed), caption);
            assert_eq!(dialog.slider_step(Slider::Scroll), caption);
            let stored = if position == 7 { 7 } else { 6 - i32::from(position) };
            assert_eq!(dialog.pack().scroll_rate, stored);
        }
    }

    #[test]
    fn battlefield_zoom_slider_follows_the_live_scale_and_changes_it_with_wheel_off() {
        use LauncherOptionsEvent as Event;
        use LauncherTrackbarId::BattlefieldZoom;
        let layout = LauncherOptionsLayout::in_game((800, 600), false, true, false, (800, 600));
        let mut dialog = state();
        dialog.select_category(Category::GameControls);
        assert!(!dialog.shell_checkbox_checked(LauncherCheckboxId::MouseWheelZoom));
        dialog.sync_battlefield_zoom(0.25_f32.exp2());
        assert_eq!(dialog.slider_step(BattlefieldZoom), "119%");
        assert!(dialog.drain_output().events.is_empty());

        let rect = layout.trackbar_rect(BattlefieldZoom).unwrap();
        let y = rect.y + rect.h - 3;
        let thumb = dialog.shell_trackbar_thumb_left(BattlefieldZoom, rect, layout.scale);
        dialog.shell_mouse_down(rect.x + thumb + 5, y, &layout);
        dialog.shell_mouse_move(rect.x + rect.w + 10, y, &layout);
        assert_eq!(dialog.slider_step(BattlefieldZoom), "400%");
        assert_eq!(dialog.drain_output().events, [Event::BattlefieldZoomChanged(400)]);
        dialog.shell_mouse_up(rect.x + rect.w + 10, y, &layout);
        dialog.sync_battlefield_zoom(1.0);
        assert_eq!(dialog.slider_step(BattlefieldZoom), "100%");
        assert!(dialog.drain_output().events.is_empty());
    }

    fn assert_client_display_controls_absent(layout: &LauncherOptionsLayout) {
        use LauncherCheckboxId as Check;
        use LauncherComboId as Combo;
        for (id, _) in combos(layout) {
            assert!(matches!(id, Combo::Antialiasing | Combo::HdLook | Combo::Language));
        }
        for id in [
            Check::FullScreen,
            Check::VSync,
            Check::HighRefreshRateInBattle,
            Check::OriginalShape,
        ] {
            assert!(layout.checkbox_rect(id).is_none(), "{id:?}");
        }
        assert!(layout.trackbar_rect(LauncherTrackbarId::Detail).is_none());
    }

    #[test]
    fn display_controls_are_absent_from_the_game_menus() {
        let size = (800, 600);
        for category in [Category::Enhancements, Category::Experimental] {
            assert_client_display_controls_absent(&page(category));
        }
        assert_client_display_controls_absent(
            &LauncherOptionsLayout::in_game(size, false, true, false, (800, 600)),
        );
        let esc = LauncherOptionsLayout::esc_menu(
            800,
            600,
            crate::ui::shell::geom::RETAIL_SCALE,
            |_| 94,
        );
        assert_client_display_controls_absent(&esc);
    }
}

//! Retained model for the launcher Options dialog `0xD5` and VERA's settings.
//!
//! Every setting is one row of [`ROWS`]: its control, the page it sits on,
//! its caption and its status help. The `shell` child builds a page's nodes
//! from those rows, keeps them in step with [`LauncherOptionsValues`] and
//! turns what the player does into ordered effects; the app paints the nodes
//! with the shared widget painter. The model owns no profile, filesystem,
//! audio device, window or child-dialog callback.

pub(crate) mod shell;

use crate::ui::field_layout::{DEFAULT_BATTLEFIELD_ZOOM_PERCENT, ZOOM_MAX_PERCENT, ZOOM_MIN_PERCENT};
use crate::ui::shell::in_game_options_state::{SCROLL_RATE_EXTRA_FAST, scroll_rate_from_position};
use crate::ui::shell::page::PageCue;
use std::ops::{Index, IndexMut};

/// gamemd-derived: launcher owner `OptionsClass__ShowLauncherDialog @
/// 0x0055FC80` and its primary-proc slice `0x0055FDB0..0x0056047A` bind the
/// RT_DIALOG `0xD5` controls to these launcher-local CSF keys/fallbacks. The
/// template's slider captions (`GUI:HigherDetail`, `GUI:Harder`,
/// `GUI:Faster`) never show: the init renames them by position. The combo's
/// own caption, `GUI:SetResolution`, left with the resolution list: the combo
/// is VERA's [`Zoom`] list now. The last four are captions `0xD5` itself never
/// shows: the in-game menu's Back and Game Controls page, and the Yes and No
/// beside the boxes of VERA's Esc menu.
pub(crate) const LAUNCHER_LABEL_SPECS: &[(&str, &str)] = &[
    ("GUI:OptionsMenu", "Options"),
    ("GUI:MainMenu", "Main Menu"),
    ("GUI:Keyboard", "Keyboard"),
    ("GUI:DisplayOptions", "Display Options"),
    ("GUI:GameOptions", "Game Options"),
    ("GUI:UIOptions", "UI Options"),
    ("GUI:AudioOptions", "Audio Options"),
    ("GUI:VisualDetails", "Visual Details"),
    ("GUI:Difficulty", "Difficulty"),
    ("GUI:Tooltips", "Tooltips"),
    ("GUI:ScrollRate", "Scroll Rate"),
    ("GUI:TargetLines", "Target Lines"),
    ("GUI:ShowHidden", "See Hidden Objects"),
    ("GUI:MusicVolume", "Music Volume"),
    ("GUI:SoundVolume", "Sound Volume"),
    ("GUI:VoiceVolume", "Voice Volume"),
    ("GUI:Blank", ""),
    ("TXT_LOW", "Low"),
    ("TXT_HIGH", "High"),
    ("TXT_EASY", "Easy"),
    ("TXT_NORMAL", "Normal"),
    ("TXT_HARD", "Hard"),
    ("TXT_SLOWEST", "Slowest"),
    ("TXT_SLOWER", "Slower"),
    ("TXT_SLOW", "Slow"),
    ("TXT_MEDIUM", "Medium"),
    ("TXT_FAST", "Fast"),
    ("TXT_FASTER", "Faster"),
    ("TXT_FASTEST", "Fastest"),
    ("GUI:Back", "Back"),
    ("GUI:GameControls", "Game Controls"),
    ("GUI:Yes", "Yes"),
    ("GUI:No", "No"),
];

const BROWSER: bool = cfg!(all(target_arch = "wasm32", target_os = "unknown"));
/// The Display page's VSync (`GpuContext::set_vsync`). The browser presents
/// with the page's own refresh, so its build has no box.
pub(crate) const HAS_VSYNC: bool = !BROWSER;
/// The General page's HD Map Previews (`app::map_picture`). The browser
/// build cannot start the hidden run that draws a map's picture.
pub(crate) const HAS_HD_MAP_PREVIEWS: bool = !BROWSER;
/// The General page's Check for Updates: the desktop updater
/// (`app::updater`) checks once the dialog has slid out. The browser build
/// has no updater, and the in-game menu shows it greyed: no slide-out
/// happens there.
/// The column's Mods button, which opens VERA's Mods page
/// (`ui::mods_shell`). The browser build has no Mods folder.
pub(crate) const HAS_MODS: bool = !BROWSER;
/// The Esc menu's Set Window Size button. A browser tab's canvas takes its size
/// from the page and an Android window fills the screen, so those builds have
/// none.
pub(crate) const HAS_SET_WINDOW_SIZE: bool = !BROWSER && !cfg!(target_os = "android");

/// Ares policy text for network compatibility diagnostics.
pub(crate) fn ares_label(setting: crate::util::ares_launch::AresSetting) -> String {
    use crate::util::ares_launch::AresSetting;
    crate::i18n::tr(match setting {
        AresSetting::Auto => "VERA:AresSettingAuto",
        AresSetting::On => "VERA:AresSettingOn",
        AresSetting::Off => "VERA:AresSettingOff",
    })
}

/// A Zoom row: the zoom and the battle's size in game pixels in this window,
/// what `App::sync_zoom_pass` will give the match.
pub(crate) fn zoom_label(zoom: Zoom, (width, height): (u32, u32), original_shape: bool) -> String {
    let shape = if original_shape {
        FrameShape::Original
    } else {
        FrameShape::Window
    };
    let geometry = ZoomGeometry::new(width, height, zoom.percent(width, height), shape);
    let (width, height) = (&geometry.src_width, &geometry.src_height);
    match zoom {
        Zoom::Auto => {
            crate::i18n::tr_fill("VERA:ZoomAuto", &[("width", width), ("height", height)])
        }
        Zoom::Percent(percent) => crate::i18n::tr_fill(
            "VERA:ZoomPercent",
            &[("percent", &percent), ("width", width), ("height", height)],
        ),
    }
}

/// A button of the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LauncherButton {
    /// Keyboard, Mods or Main Menu: one of gamemd's parent exits.
    Exit(LauncherParentResult),
    /// A category in the right-hand column: shows that category's page.
    Category(Category),
    /// The Esc menu's Set Window Size: the window goes back to how a launch opens it.
    SetWindowSize,
    /// The in-game menu's Keyboard, which opens gamemd's in-game `0xA3`.
    InGameKeyboard,
}

impl LauncherButton {
    /// Whether it sits among the page's own controls, rather than being one
    /// of the right-hand column's.
    pub(crate) const fn on_page(self) -> bool {
        matches!(self, Self::SetWindowSize | Self::InGameKeyboard)
    }
}

/// VERA's battle zoom: the Options combo that took the place of gamemd's
/// resolution list (`0x005601A0..0x00560270`). The window keeps the size the
/// player gives it, and a zoomed match draws its whole frame (battlefield,
/// sidebar, cursor) at the window size divided by the zoom, then scales it up.
/// A whole multiple of 100% scales by whole pixels and stays sharp; the steps
/// between blend neighbouring pixels. The menus fit the window on their own.
/// Saved as `[VERA] Zoom` in VERA.INI, a section gamemd never reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Zoom {
    /// The largest sharp zoom that still shows the original 800x600 view.
    #[default]
    Auto,
    /// A fixed zoom in percent: a multiple of [`Zoom::STEP`], at least 100.
    Percent(u32),
}

impl Zoom {
    /// The gap between the fixed choices.
    pub(crate) const STEP: u32 = 50;

    /// The combo's rows for a window of `width` x `height`, top to bottom:
    /// Auto, then every step from 100% to the largest this window allows.
    pub(crate) fn choices(width: u32, height: u32) -> Vec<Self> {
        std::iter::once(Self::Auto)
            .chain(
                (100..=Self::largest_percent(width, height))
                    .step_by(Self::STEP as usize)
                    .map(Self::Percent),
            )
            .collect()
    }

    /// The largest step that still shows gamemd's smallest mode, 640x480.
    fn largest_percent(width: u32, height: u32) -> u32 {
        let fits = (width * 100 / 640).min(height * 100 / 480);
        (fits / Self::STEP * Self::STEP).max(100)
    }

    /// The zoom in effect for a window of `width` x `height`, in percent. A
    /// fixed choice gives way only where it would cut the view below 640x480.
    pub(crate) fn percent(self, width: u32, height: u32) -> u32 {
        match self {
            Self::Auto => (width / 800).min(height / 600).max(1) * 100,
            Self::Percent(percent) => percent.clamp(100, Self::largest_percent(width, height)),
        }
    }

    /// The `[VERA] Zoom` value: 0 for Auto, otherwise the percent.
    pub(crate) const fn ini_value(self) -> i32 {
        match self {
            Self::Auto => 0,
            Self::Percent(percent) => percent as i32,
        }
    }

    /// 1 to 3 are the whole factors the first release saved. Any other value
    /// this build doesn't know reads as Auto.
    pub(crate) fn from_ini_value(value: i32) -> Self {
        match u32::try_from(value) {
            Ok(factor @ 1..=3) => Self::Percent(factor * 100),
            Ok(percent @ 100..=10_000) if percent % Self::STEP == 0 => Self::Percent(percent),
            _ => Self::Auto,
        }
    }
}

/// The match frame's shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameShape {
    /// The window's own: a wider window shows more battlefield.
    #[default]
    Window,
    /// gamemd's 4:3 screen, with black bars on a window of any other shape.
    Original,
}

/// Where a zoomed frame sits in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoomGeometry {
    /// Window pixels per 100 source pixels, on each axis; at least 100.
    pub percent: u32,
    pub src_width: u32,
    pub src_height: u32,
    /// The window pixel where source pixel (0, 0) lands.
    pub origin: (u32, u32),
}

impl ZoomGeometry {
    pub fn new(window_width: u32, window_height: u32, percent: u32, shape: FrameShape) -> Self {
        let percent = percent.max(100);
        let mut src_width = (window_width * 100 / percent).max(1);
        let mut src_height = (window_height * 100 / percent).max(1);
        if shape == FrameShape::Original {
            if src_width * 3 > src_height * 4 {
                src_width = (src_height * 4 / 3).max(1);
            } else {
                src_height = (src_width * 3 / 4).max(1);
            }
        }
        let zoom = Self {
            percent,
            src_width,
            src_height,
            origin: (0, 0),
        };
        let (frame_width, frame_height) = zoom.frame_size();
        Self {
            origin: (
                window_width.saturating_sub(frame_width) / 2,
                window_height.saturating_sub(frame_height) / 2,
            ),
            ..zoom
        }
    }

    /// Fit a fullscreen source into the current display, keeping its aspect ratio.
    /// If the requested mode exceeds the display, use the display's native frame.
    pub(crate) fn for_fullscreen_resolution(
        width: u32,
        height: u32,
        size: crate::app::frontend::startup_options::ScreenSize,
    ) -> Self {
        if size.width > width || size.height > height {
            return Self::new(width, height, 100, FrameShape::Window);
        }
        let percent = (width * 100 / size.width).min(height * 100 / size.height);
        let ideal = Self {
            percent,
            src_width: size.width,
            src_height: size.height,
            origin: (0, 0),
        };
        let (frame_width, frame_height) = ideal.frame_size();
        Self {
            origin: ((width - frame_width) / 2, (height - frame_height) / 2),
            ..ideal
        }
    }

    /// Window pixels per source pixel.
    pub fn scale(self) -> f32 {
        self.percent as f32 / 100.0
    }

    /// Whether every source pixel is a whole block of window pixels.
    pub fn is_sharp(self) -> bool {
        self.percent.is_multiple_of(100)
    }

    /// The scaled frame, in whole window pixels.
    pub fn frame_size(self) -> (u32, u32) {
        (
            self.src_width * self.percent / 100,
            self.src_height * self.percent / 100,
        )
    }

    /// Whether the frame is the whole window, unscaled: no pass is needed.
    pub fn is_whole_window(self, window_width: u32, window_height: u32) -> bool {
        self.percent == 100 && (self.src_width, self.src_height) == (window_width, window_height)
    }

    /// A window point in source pixels. The border clamps to the frame's edge.
    pub fn window_to_source(self, x: f32, y: f32) -> (f32, f32) {
        let scale = self.scale();
        (
            ((x - self.origin.0 as f32) / scale).clamp(0.0, (self.src_width - 1) as f32),
            ((y - self.origin.1 as f32) / scale).clamp(0.0, (self.src_height - 1) as f32),
        )
    }

    /// A source point in window pixels.
    pub fn source_to_window(self, x: f32, y: f32) -> (f32, f32) {
        let scale = self.scale();
        (
            x * scale + self.origin.0 as f32,
            y * scale + self.origin.1 as f32,
        )
    }
}

/// VERA's sidebar size: how big a battle draws its sidebar, on top of the
/// zoom; the battlefield takes the rest of the frame. Like the zoom, a size
/// never leaves less than gamemd's smallest mode: it needs a battle frame of
/// at least 640x480 at that size. Player matches use Normal; diagnostic
/// captures can specify a scale in their presentation profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum SidebarSize {
    #[default]
    Normal,
    Large,
    ExtraLarge,
}

impl SidebarSize {
    /// The available capture scales, from the smallest to the largest.
    const ALL: [Self; 3] = [Self::Normal, Self::Large, Self::ExtraLarge];

    /// Frame pixels per 100 sidebar pixels.
    const fn requested_percent(self) -> u32 {
        100 + 50 * self as u32
    }

    fn fits(self, frame_width: u32, frame_height: u32) -> bool {
        let percent = self.requested_percent();
        percent == 100
            || (frame_width * 100 >= 640 * percent && frame_height * 100 >= 480 * percent)
    }

    /// The size in effect: one the frame has no room for gives way to the
    /// largest that fits.
    pub(crate) fn in_effect(self, frame_width: u32, frame_height: u32) -> Self {
        Self::ALL
            .into_iter()
            .rev()
            .find(|size| *size <= self && size.fits(frame_width, frame_height))
            .unwrap_or(Self::Normal)
    }

    /// The sidebar's scale in effect, in percent.
    pub(crate) fn percent(self, frame_width: u32, frame_height: u32) -> u32 {
        self.in_effect(frame_width, frame_height)
            .requested_percent()
    }

    /// The capture profile's sidebar scale as a percentage.
    pub(crate) const fn ini_value(self) -> i32 {
        self.requested_percent() as i32
    }

    /// Any value this build doesn't know reads as Normal.
    pub(crate) const fn from_ini_value(value: i32) -> Self {
        match value {
            150 => Self::Large,
            200 => Self::ExtraLarge,
            _ => Self::Normal,
        }
    }
}

/// The row of `all` a saved `index` names; one this build does not know reads
/// as the first, the original's.
fn saved_row<T: Copy>(all: &[T], index: i32) -> T {
    *usize::try_from(index)
        .ok()
        .and_then(|index| all.get(index))
        .unwrap_or(&all[0])
}

/// VERA's `[VERA] SidebarColumns=`: how many build pictures a sidebar row
/// holds.
///
/// 2 is gamemd's own (GetVisibleSlotCount `0x006AC430` counts `2 * rows`).
/// 3 to 5 share the span the original's two columns take between smaller
/// cells, so the sidebar keeps its width and only its inside changes.
/// Presentation only: it never reaches simulation state or the rules online
/// players compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SidebarColumns {
    #[default]
    Two,
    Three,
    Four,
    Five,
}

impl SidebarColumns {
    /// The list's rows, top to bottom; the first is the default.
    const ALL: [Self; 4] = [Self::Two, Self::Three, Self::Four, Self::Five];

    /// The columns the grid lays.
    pub(crate) const fn count(self) -> usize {
        self as usize + 2
    }

    /// The `[VERA] SidebarColumns` value.
    pub(crate) const fn ini_value(self) -> i32 {
        self.count() as i32
    }

    /// A value this build does not know reads as the original's two.
    pub(crate) fn from_ini_value(value: i32) -> Self {
        saved_row(&Self::ALL, value - 2)
    }
}

/// VERA's `[VERA] HealthBars=` health-strip policy: which objects draw a
/// health strip.
///
/// gamemd draws a strip for the selected object and a bracket only when it is
/// selected, so [`Self::Vanilla`] is the native rule. The other arms are VERA
/// presentation extensions: they widen the same strip to the objects the local
/// player can see. Nothing here reaches simulation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HealthBarMode {
    /// gamemd: selected objects draw the strip and bracket, the hovered object
    /// draws a bare strip, everything else draws nothing.
    #[default]
    Vanilla,
    /// [`Self::Vanilla`], plus a bare strip on every other object the local
    /// player can see on a revealed cell. Neutral/Special passive houses are
    /// scenery and get no automatic strip.
    Always,
    /// [`Self::Vanilla`], plus a bare strip on every other object the local
    /// player can see on a revealed cell that is below full health. Same
    /// passive-house exclusion as [`Self::Always`].
    AlwaysExceptFull,
}

impl HealthBarMode {
    /// The list's rows, top to bottom; the first is the default.
    const ALL: [Self; 3] = [Self::Vanilla, Self::Always, Self::AlwaysExceptFull];

    /// The `[VERA] HealthBars` value: the row.
    pub(crate) const fn ini_value(self) -> i32 {
        self as i32
    }

    /// A value this build does not know reads as the native rule, so a
    /// hand-edited INI never hides the original strip.
    pub(crate) fn from_ini_value(value: i32) -> Self {
        saved_row(&Self::ALL, value)
    }
}

/// The HD art list (`render::hd_switch`, `[VERA] HdArt=`): Off, the original
/// picture, or On, the HD art over the world and the HD sidebar. The HD art
/// key (Page Up) flips the same setting in a match. Presentation only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HdLook {
    #[default]
    Off,
    On,
}

impl HdLook {
    const ALL: [Self; 2] = [Self::Off, Self::On];

    /// The list's rows, top to bottom; the first is the default.
    pub(crate) fn choices() -> Vec<Self> {
        Self::ALL.to_vec()
    }

    /// Whether the row turns HD art on.
    pub(crate) const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    /// The row for the switch's state.
    pub(crate) const fn from_on(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }

    pub(crate) fn label(self) -> String {
        crate::i18n::tr(match self {
            Self::Off => "VERA:HdLookOff",
            Self::On => "VERA:HdLookOn",
        })
    }

    /// The rows while no HD art pack runs: Off alone.
    pub(crate) fn choices_without_pack() -> Vec<Self> {
        vec![Self::Off]
    }
}

/// VERA's `[VERA] ColorVisionMode=` whole-viewport colour-vision filter.
///
/// gamemd has no equivalent: this is a presentation-only final-frame pass
/// (`render::color_vision`), never simulation state. `Generic` and
/// `Deuteranopia` are the same correction matrix; the former is just a label
/// for players who cannot name their deficiency. The matrices themselves live
/// in `render/`, so `ui/` owns only the enum and its strings and the app frame
/// maps a mode to a matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ColorVisionMode {
    /// The retail image; the pass is skipped entirely.
    #[default]
    Off,
    /// "Not sure? Use this": the common red-green correction.
    Generic,
    /// Red-green, green-cone.
    Deuteranopia,
    /// Red-green, red-cone.
    Protanopia,
    /// Blue-yellow; the rarest and least reliable model.
    Tritanopia,
}

/// The client's spatial filter for the composed battlefield.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Antialiasing {
    #[default]
    Off,
    Fxaa,
    Smaa1x,
}

impl Antialiasing {
    const ALL: [Self; 3] = [Self::Off, Self::Fxaa, Self::Smaa1x];

    pub(crate) fn choices() -> Vec<Self> {
        Self::ALL.to_vec()
    }

    pub(crate) fn label(self) -> String {
        match self {
            Self::Off => crate::i18n::tr("VERA:ColorVisionOff"),
            Self::Fxaa => "FXAA".to_owned(),
            Self::Smaa1x => "SMAA 1x".to_owned(),
        }
    }

    pub(crate) const fn ini_value(self) -> i32 {
        self as i32
    }

    pub(crate) fn from_ini_value(value: i32) -> Self {
        saved_row(&Self::ALL, value)
    }
}

impl ColorVisionMode {
    /// The list's rows, top to bottom; the first is the default.
    const ALL: [Self; 5] = [
        Self::Off,
        Self::Generic,
        Self::Deuteranopia,
        Self::Protanopia,
        Self::Tritanopia,
    ];

    /// The row's text.
    pub(crate) fn label(self) -> String {
        crate::i18n::tr(
            [
                "VERA:ColorVisionOff",
                "VERA:ColorVisionGeneric",
                "VERA:ColorVisionDeuteranopia",
                "VERA:ColorVisionProtanopia",
                "VERA:ColorVisionTritanopia",
            ][self as usize],
        )
    }

    /// The list's rows, top to bottom.
    pub(crate) fn choices() -> Vec<Self> {
        Self::ALL.to_vec()
    }

    /// The `[VERA] ColorVisionMode` value: the row.
    pub(crate) const fn ini_value(self) -> i32 {
        self as i32
    }

    /// A value this build does not know reads as `Off`, so a hand-edited INI
    /// never enables a filter the build has no matrix for.
    pub(crate) fn from_ini_value(value: i32) -> Self {
        saved_row(&Self::ALL, value)
    }
}

/// One screen the Display list offers, as the window layer reported it when the
/// page opened. VERA's own data: no profile or native code names a monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DisplayChoice {
    /// The window system's own name, `[VERA] Display=`'s value. Windows answers
    /// `\\.\DISPLAY1`; the list shows the part after the last backslash.
    pub(crate) id: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The mode's refresh rate, when the window system reports one.
    pub(crate) refresh_millihertz: Option<u32>,
}

impl DisplayChoice {
    /// The row's text for the `number`th screen of the list (1-based),
    /// `Screen 1: 1920x1080 60Hz`. The window system's own name is not shown:
    /// macOS answers `Monitor #<model number>`, which means nothing to a
    /// player and is the same for two identical monitors. A screen that
    /// reports no refresh rate leaves it out instead of guessing one.
    pub(crate) fn label(&self, number: usize) -> String {
        let (width, height) = (&self.width, &self.height);
        match self.refresh_millihertz {
            // A rate the backend does not know, and the zero some virtual
            // adapters report for a mode they do not drive, are both left out
            // rather than shown as a refresh rate of zero.
            Some(millihertz) if millihertz > 0 => crate::i18n::tr_fill(
                "VERA:DisplayScreenRate",
                &[
                    ("number", &number),
                    ("width", width),
                    ("height", height),
                    ("rate", &(millihertz / 1000)),
                ],
            ),
            _ => crate::i18n::tr_fill(
                "VERA:DisplayScreen",
                &[("number", &number), ("width", width), ("height", height)],
            ),
        }
    }
}

/// Which screen the game opens on: the player's pick, or the window system's.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum DisplayTarget {
    /// `[VERA] Display=` absent or empty: no screen is named and the window
    /// is never moved, so it opens wherever the window system puts it, as in
    /// every build before this option.
    #[default]
    Auto,
    /// A [`DisplayChoice::id`]. A screen that is gone at the next launch leaves
    /// the id here and opens on the system's choice, like the deleted `Zoom`
    /// steps below.
    Fixed(String),
}

impl DisplayTarget {
    /// The `[VERA] Display=` value: empty for Auto, otherwise the id.
    pub(crate) fn ini_value(&self) -> &str {
        match self {
            Self::Auto => "",
            Self::Fixed(id) => id,
        }
    }
    /// An empty or absent key reads as Auto; any other value names a screen,
    /// whether or not it is attached now.
    pub(crate) fn from_ini_value(value: &str) -> Self {
        if value.is_empty() {
            Self::Auto
        } else {
            Self::Fixed(value.to_owned())
        }
    }
}

/// The page's lists. Each list's rows, face and picks come from
/// `OptionsDialogState::shell_list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LauncherComboId {
    Antialiasing,
    /// HD art, Off or On (`[VERA] HdArt=`).
    HdLook,
    /// VERA's interface language. Its rows are each language's own name for
    /// itself, so they need no translation.
    Language,
}

/// The retail captions of [`LAUNCHER_LABEL_SPECS`], read from the string table
/// when the dialog opens and again after a language change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LauncherOptionsLabels(Vec<(&'static str, String)>);

impl LauncherOptionsLabels {
    pub(crate) fn resolve(csf: &dyn Fn(&str) -> Option<String>) -> Self {
        Self(
            LAUNCHER_LABEL_SPECS
                .iter()
                .map(|&(key, fallback)| (key, csf(key).unwrap_or_else(|| fallback.to_owned())))
                .collect(),
        )
    }

    /// `key`'s text; empty for a key the table doesn't hold.
    pub(crate) fn get(&self, key: &str) -> &str {
        self.0
            .iter()
            .find(|(k, _)| *k == key)
            .map_or("", |(_, text)| text)
    }

    /// Show `text` for `key`: VERA's Esc menu opens Options over a page, and
    /// its Main Menu button returns there as Back.
    pub(crate) fn set(&mut self, key: &str, text: String) {
        if let Some(entry) = self.0.iter_mut().find(|(k, _)| *k == key) {
            entry.1 = text;
        }
    }
}

/// The sliders, in [`LauncherOptionsValues::positions`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LauncherTrackbarId {
    Detail,
    Difficulty,
    Scroll,
    Score,
    Sound,
    Voice,
    /// How strongly the `[Colors]` team-colour bands are boosted, on the
    /// [`crate::rules::house_colors`] scale: position 0 is the retail strength.
    HouseColorStrength,
    /// The in-game menu's Game Speed, the slider of gamemd's Game Controls
    /// (`0xBBB` control `0x529`). The profile pack leaves it out: the menu
    /// sets it up with [`OptionsDialogState::set_in_game_controls`] and
    /// applies it on close.
    GameSpeed,
    InGameUiScale,
    InGameTextScale,
    BattlefieldZoom,
}

const BATTLEFIELD_ZOOM_STEP: u16 = 5;
pub(crate) const DEFAULT_IN_GAME_UI_SCALE_POSITION: u8 = 1;

impl LauncherTrackbarId {
    pub(crate) const COUNT: usize = Self::BattlefieldZoom as usize + 1;

    /// The names a plaque-less slider prints for its positions. The 0x497
    /// init sets each trackbar's range and position; every change sends
    /// WM_HSCROLL (0x0061E609..0x0061E6AF), whose handler (0x0055FF68) names
    /// the position (tables 0x0082A248, of which Detail shows entries 0 and
    /// 2, 0x0082A254 and 0x0082A260), so the resource captions never show.
    const fn steps(self) -> &'static [&'static str] {
        match self {
            Self::Detail => &["TXT_LOW", "TXT_HIGH"],
            Self::Difficulty => &["TXT_EASY", "TXT_NORMAL", "TXT_HARD"],
            _ => &[],
        }
    }

    const fn maximum(self) -> u8 {
        match self {
            Self::Score | Self::Sound | Self::Voice => 10,
            Self::Scroll => SCROLL_RATE_EXTRA_FAST as u8,
            Self::InGameUiScale | Self::InGameTextScale => (self.scale_levels().len() - 1) as u8,
            Self::BattlefieldZoom => ((ZOOM_MAX_PERCENT - ZOOM_MIN_PERCENT) / BATTLEFIELD_ZOOM_STEP) as u8,
            Self::GameSpeed => crate::ui::shell::game_speed::MAX_POSITION as u8,
            Self::HouseColorStrength => {
                crate::rules::house_colors::STRENGTH_MAX - crate::rules::house_colors::STRENGTH_MIN
            }
            _ => self.steps().len() as u8 - 1,
        }
    }

    /// The slider's value at position 0. VERA's strength slider runs on the
    /// levels it stands for, so its plaque reads the level.
    const fn value_base(self) -> i32 {
        match self {
            Self::HouseColorStrength => crate::rules::house_colors::STRENGTH_MIN as i32,
            _ => 0,
        }
    }

    /// The value plaque's reserve; Detail, Difficulty and Scroll turn the
    /// plaque off (`0x4AC` with 0).
    pub(crate) const fn plaque_reserve(self) -> i32 {
        match self {
            Self::Score | Self::Sound | Self::Voice => 50,
            _ => 0,
        }
    }

    pub(crate) const fn is_in_game_scale(self) -> bool {
        matches!(self, Self::InGameUiScale | Self::InGameTextScale)
    }

    /// Percentages at levels 1 through 10, rounded from evenly spaced steps.
    const fn scale_levels(self) -> &'static [i32; 10] {
        match self {
            Self::InGameUiScale => &[150, 167, 183, 200, 217, 233, 250, 267, 283, 300],
            Self::InGameTextScale => &[150, 178, 206, 233, 261, 289, 317, 344, 372, 400],
            _ => panic!("expected an in-game scale slider"),
        }
    }

    pub(crate) const fn scale_percent(self, position: u8) -> i32 {
        self.scale_levels()[position as usize]
    }

    pub(crate) fn scale_position(self, percent: i32) -> u8 {
        // Existing profiles store percentages, so read the nearest level.
        (0..=self.maximum())
            .min_by_key(|&position| self.scale_percent(position).abs_diff(percent))
            .unwrap_or(0)
    }

    const fn is_audio(self) -> bool {
        matches!(self, Self::Score | Self::Sound | Self::Voice)
    }

    /// Whether a running match keeps it as the match began: the campaign
    /// difficulty is taken when a game starts, and the team colour strength is
    /// baked into a battle's colour tables when it loads, so the in-game menu
    /// shows them greyed. gamemd's in-game menu has no Difficulty either, so a
    /// mission's restart keeps its own.
    pub(crate) const fn fixed_in_match(self) -> bool {
        matches!(self, Self::Difficulty | Self::HouseColorStrength)
    }
}

/// The boxes, in [`LauncherOptionsValues::checks`] order. Retail's first
/// three apply with the accepted pack; VERA's take effect as they change
/// (`app::persistence::options::launcher`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LauncherCheckboxId {
    Tooltips,
    TargetLines,
    ShowHidden,
    /// The window fills the screen: the window's own state, never the pack.
    FullScreen,
    /// Battles keep gamemd's 4:3 screen shape instead of the window's.
    OriginalShape,
    /// The startup splash, the menu movie, the offline Skirmish background
    /// and the LAN/WOL lobby backgrounds use Yuri's Revenge's art instead of
    /// Red Alert 2's.
    ///
    /// User-set scope: this box switches only those surfaces. Every other
    /// shell screen follows gamemd's ordinary asset lookup (see
    /// `render::skirmish_shell_chrome`), whatever the box says. Widening it
    /// needs the user's explicit request.
    YrOriginalStyle,
    /// The wheel changes battle view distance.
    MouseWheelZoom,
    /// Android's battles play with touch buttons in place of the sidebar and
    /// the command bar, from the next battle (`[VERA] TouchControls=`).
    #[cfg(target_os = "android")]
    TouchControls,
    /// Alternative controls: left selects, right commands.
    RightClickOrders,
    /// In Place Beacon mode a left click on the radar places the beacon there.
    MinimapBeacons,
    /// The pointer stays inside the game window.
    LockCursor,
    /// The window, taskbar and Dock show VERA's artwork instead of the red star.
    VeraIcon,
    /// The online client's enlarged art draws lightly smoothed.
    SmoothOnlineMenus,
    /// The main menu, Single Player, Movies & Credits, Skirmish and Options
    /// fill a wide window.
    WideMainMenu,
    VSync,
    /// Moving tanks draw between two committed simulation poses.
    /// Battles draw at the monitor's refresh rate where draw time allows
    /// (`[VERA] HighRefreshRateInBattle=`), with either VSync setting.
    HighRefreshRateInBattle,
    /// The setup screens' map preview shows VERA's drawing of the whole map.
    HdMapPreviews,
    /// The window's FPS readout: live state no profile stores.
    PerformanceStats,
    /// The next launch skips `Init_Game`'s logo movie (`0x0052C5E2`).
    SkipIntro,
    /// Arms Ctrl+Alt+K, which switches every label between its text and its key.
    ShowStringKeys,
    /// VERA's `[EndGameScreens]` stages, each read when a match ends: the
    /// score page's picture, its music, and waiting for a beaten commander's
    /// losing clip.
    CustomEndGameBanner,
    CustomEndGameScore,
    CustomEndGameMovie,
    /// A structure PRODUCE queues behind a running or completed building: a
    /// rule switch the next offline scenario reads (`rules::personal_rules`).
    BuildingProductionQueue,
    /// VERA improvement: computer players play the original game's AI in
    /// place of VERA AI, a rule switch the next offline scenario reads
    /// (`rules::personal_rules`, docs/en/vera-ai.md).
    OriginalAi,
}

impl LauncherCheckboxId {
    pub(crate) const COUNT: usize = Self::OriginalAi as usize + 1;

    /// Whether a toggle publishes: retail's three apply with the accepted
    /// pack (`0x0055FAA0`); VERA's publish each change.
    const fn publishes(self) -> bool {
        !matches!(self, Self::Tooltips | Self::TargetLines | Self::ShowHidden)
    }
}

/// One control of a page, named by the id its value and events go through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting {
    List(LauncherComboId),
    Slider(LauncherTrackbarId),
    Checkbox(LauncherCheckboxId),
}

impl Setting {
    /// The setting's caption and status help (`0x00604729..0x00604838` for
    /// retail's).
    pub(crate) fn text(self) -> (&'static str, &'static str) {
        if self == Self::Slider(LauncherTrackbarId::HouseColorStrength) {
            return ("VERA:HouseColorStrength", "VERA:HouseColorStrengthHelp");
        }
        ROWS.iter()
            .find(|row| row.setting == self)
            .map_or(("", ""), |row| (row.caption, row.help))
    }

    /// Whether this build has it: the browser's has no VSync, High Refresh
    /// Rate or HD Map Previews.
    const fn available(self) -> bool {
        match self {
            Self::Checkbox(
                LauncherCheckboxId::VSync | LauncherCheckboxId::HighRefreshRateInBattle,
            ) => HAS_VSYNC,
            Self::Checkbox(LauncherCheckboxId::HdMapPreviews) => HAS_HD_MAP_PREVIEWS,
            _ => true,
        }
    }
}

/// A row of the settings table: a setting, the page it sits on, its caption
/// and its status help, retail's string-table keys or VERA's own labels.
pub(crate) struct Row {
    pub(crate) setting: Setting,
    pub(crate) page: Category,
    pub(crate) caption: &'static str,
    pub(crate) help: &'static str,
}

/// A row; one named by `"Name"` alone takes VERA's `VERA:Name` caption and
/// `VERA:NameHelp` help. `$kind` names both the [`Setting`] and its id enum.
macro_rules! row {
    ($page:ident, $kind:ident($id:ident), $name:literal) => {
        row!(
            $page,
            $kind($id),
            concat!("VERA:", $name),
            concat!("VERA:", $name, "Help")
        )
    };
    ($page:ident, $kind:ident($id:ident), $caption:expr, $help:expr) => {
        Row {
            setting: Setting::$kind($kind::$id),
            page: Category::$page,
            caption: $caption,
            help: $help,
        }
    };
}

/// Settings arranged by their in-game page.
pub(crate) const ROWS: &[Row] = {
    use LauncherCheckboxId as Checkbox;
    use LauncherComboId as List;
    use LauncherTrackbarId as Slider;
    &[
        row!(Enhancements, List(Antialiasing), "Antialiasing"),
        row!(
            Gameplay,
            Slider(Difficulty),
            "GUI:Difficulty",
            "STT:MainOptSliderDifficulty"
        ),
        row!(
            Gameplay,
            Checkbox(BuildingProductionQueue),
            "BuildingProductionQueue"
        ),
        row!(Gameplay, Checkbox(OriginalAi), "OriginalAI"),
        row!(
            Gameplay,
            Checkbox(CustomEndGameBanner),
            "CustomEndGameBanner"
        ),
        row!(Gameplay, Checkbox(CustomEndGameScore), "CustomEndGameScore"),
        row!(Gameplay, Checkbox(CustomEndGameMovie), "CustomEndGameMovie"),
        row!(
            Interface,
            Checkbox(Tooltips),
            "GUI:Tooltips",
            "STT:MainOptCBoxTooltips"
        ),
        row!(
            Interface,
            Checkbox(TargetLines),
            "GUI:TargetLines",
            "STT:MainOptCBoxTargetLines"
        ),
        row!(
            Interface,
            Checkbox(ShowHidden),
            "GUI:ShowHidden",
            "STT:MainOptCBoxHidden"
        ),
        row!(
            Audio,
            Slider(Score),
            "GUI:MusicVolume",
            "STT:MainOptSliderMusic"
        ),
        row!(
            Audio,
            Slider(Sound),
            "GUI:SoundVolume",
            "STT:MainOptSliderSound"
        ),
        row!(
            Audio,
            Slider(Voice),
            "GUI:VoiceVolume",
            "STT:MainOptSliderVoice"
        ),
        row!(
            Controls,
            Slider(Scroll),
            "GUI:ScrollRate",
            "STT:MainOptSliderScroll"
        ),
        row!(Controls, Checkbox(RightClickOrders), "RightClickOrders"),
        row!(Controls, Checkbox(MinimapBeacons), "MinimapBeacons"),
        row!(Controls, Checkbox(MouseWheelZoom), "MouseWheelZoom"),
        #[cfg(target_os = "android")]
        row!(Controls, Checkbox(TouchControls), "TouchControls"),
        row!(Controls, Checkbox(LockCursor), "LockCursor"),
        row!(General, List(Language), "Language"),
        // VERA's HD art switch; Display is full at 640x480.
        row!(General, List(HdLook), "HdLook"),
        row!(General, Checkbox(HdMapPreviews), "HdMapPreviews"),
        row!(GameControls, Checkbox(PerformanceStats), "PerformanceStats"),
        row!(GameControls, Slider(InGameUiScale), "InGameUiScale"),
        row!(GameControls, Slider(InGameTextScale), "InGameTextScale"),
        row!(GameControls, Slider(BattlefieldZoom), "BattlefieldZoom"),
        // The caption is the in-game menu's own; the help retail's for the Game
        // Options speed slider.
        row!(
            GameControls,
            Slider(GameSpeed),
            "",
            "STT:GameOptSliderSpeed"
        ),
    ]
};

/// The in-game menu's Game Controls page: gamemd's `0xBBB` settings and the
/// three volumes of its Sound child.
const GAME_CONTROLS: [Setting; 16] = {
    use LauncherCheckboxId as Check;
    use LauncherTrackbarId as Slider;
    [
        Setting::Slider(Slider::GameSpeed),
        Setting::Slider(Slider::Scroll),
        Setting::Slider(Slider::Score),
        Setting::Slider(Slider::Sound),
        Setting::Slider(Slider::Voice),
        Setting::Slider(Slider::InGameUiScale),
        Setting::Slider(Slider::InGameTextScale),
        Setting::Slider(Slider::BattlefieldZoom),
        Setting::Checkbox(Check::MouseWheelZoom),
        Setting::Checkbox(Check::TargetLines),
        Setting::Checkbox(Check::ShowHidden),
        Setting::Checkbox(Check::Tooltips),
        Setting::Checkbox(Check::RightClickOrders),
        Setting::Checkbox(Check::MinimapBeacons),
        Setting::Checkbox(Check::LockCursor),
        Setting::Checkbox(Check::PerformanceStats),
    ]
};

/// The dialog's pages, top to bottom in the right-hand column under retail's
/// Keyboard. Picking a page swaps the controls in place; one set of values
/// covers them all, and the in-game menu shows the same pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// The main options screen's gameplay section heading.
    Gameplay,
    Interface,
    Audio,
    Controls,
    General,
    LauncherMain,
    Enhancements,
    /// VERA's Experimental page, beside Enhancements under the main menu's Options.
    Experimental,
    Extensions,
    /// The in-game menu's first page, which its own Game Controls button
    /// shows ([`GAME_CONTROLS`]). No column button.
    GameControls,
}

impl Category {
    /// Every page of the column, in its order.
    pub(crate) const ALL: [Self; 2] = [Self::Controls, Self::General];

    /// The page's controls, top to bottom: the build's own.
    pub(crate) fn settings(self) -> Vec<Setting> {
        let rows = ROWS
            .iter()
            .filter(|row| row.page == self && self != Self::GameControls)
            .map(|row| row.setting);
        let game_controls = GAME_CONTROLS
            .into_iter()
            .filter(|_| self == Self::GameControls);
        rows.chain(game_controls)
            .filter(|setting| setting.available())
            .collect()
    }

    /// The page's name: retail's band heading for the four bands `0xD5` has,
    /// VERA's own for Controls and General, and the in-game menu's own button
    /// for Game Controls.
    pub(crate) const fn heading(self) -> &'static str {
        match self {
            Self::Gameplay => "GUI:GameOptions",
            Self::Interface => "GUI:UIOptions",
            Self::Audio => "GUI:AudioOptions",
            Self::Controls => "VERA:Controls",
            Self::General => "VERA:General",
            Self::LauncherMain => "GUI:OptionsMenu",
            Self::Enhancements => "VERA:Enhancements",
            Self::Experimental => "VERA:Experimental",
            Self::Extensions => "VERA:ExtensionsOptions",
            Self::GameControls => "GUI:GameControls",
        }
    }

    /// The status help for the page's column button: what the page is for.
    /// Game Controls has no column button.
    pub(crate) const fn help(self) -> Option<&'static str> {
        match self {
            Self::Controls => Some("VERA:ControlsPageHelp"),
            Self::General => Some("VERA:GeneralPageHelp"),
            Self::Enhancements => Some("VERA:EnhancementsHelp"),
            Self::Experimental => Some("VERA:ExperimentalHelp"),
            Self::Extensions => Some("VERA:ExtensionsOptionsHelp"),
            Self::Gameplay | Self::Interface | Self::Audio | Self::LauncherMain | Self::GameControls => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
/// gamemd-derived: notification order in launcher primary-proc slice
/// `0x0055FDB0..0x0056047A`; owner `OptionsClass__ShowLauncherDialog @
/// 0x0055FC80` consumes these before any parent-result teardown. A list's pick
/// and a VERA box's change publish at once; see their ids for what each does.
pub(crate) enum LauncherOptionsEvent {
    ZoomSelected(Zoom),
    ColorVisionModeSelected(ColorVisionMode),
    AntialiasingSelected(Antialiasing),
    /// The HD art list's pick, applied to the next frame.
    HdLookSelected(HdLook),
    DisplaySelected(DisplayTarget),
    /// The Output Device list's pick: a device id, empty for the system
    /// default. Both outputs move to it at once.
    /// A language tag.
    LanguageSelected(String),
    /// A VERA box's new state ([`LauncherCheckboxId::publishes`]).
    Toggled(LauncherCheckboxId, bool),
    /// The Esc menu's Set Window Size button, applied to the window at once.
    SetWindowSizeRequested,
    /// VERA's team-colour strength, as the level the profile stores.
    HouseColorStrengthChanged(u8),
    InGameUiScaleChanged(i32),
    InGameTextScaleChanged(i32),
    BattlefieldZoomChanged(u16),
    ScorePreview(f32),
    SoundPreview(f32),
    VoicePreview(f32),
    /// The in-game menu's Keyboard and Sound buttons, which that menu routes
    /// (`app::input::pause_menu`).
    InGameKeyboardRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// gamemd-derived: the distinct exits owned by
/// `OptionsClass__ShowLauncherDialog @ 0x0055FC80`; every accepted result first
/// projects through `OptionsClass__ApplyFromLauncherDialog @ 0x0055FAA0`.
pub(crate) enum LauncherParentResult {
    Back,
    Keyboard,
    /// VERA's own: the Mods page, a child of the dialog as Keyboard is. The
    /// profile is written before it opens, since Use This Mod leaves the game
    /// from there.
    Mods,
    Terminal,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LauncherOptionsFrameOutput {
    /// The controls' sounds, which play before the events run.
    pub(crate) cues: Vec<PageCue>,
    pub(crate) events: Vec<LauncherOptionsEvent>,
    pub(crate) result: Option<LauncherParentResult>,
}

/// The dialog's values: a state per box and a position per slider, indexed by
/// their ids, and the lists' choices. Zoom, Display and Language live on the
/// dialog, which knows their choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LauncherOptionsValues {
    pub(crate) checks: [bool; LauncherCheckboxId::COUNT],
    /// VERA's team-colour strength stands at its level less
    /// [`crate::rules::house_colors::STRENGTH_MIN`]: position 0 is gamemd's
    /// own bands.
    pub(crate) positions: [u8; LauncherTrackbarId::COUNT],
    /// The Graphics API list's choice; it applies from the next start.
    pub(crate) color_vision: ColorVisionMode,
    pub(crate) antialiasing: Antialiasing,
    /// Whether HD art is on.
    pub(crate) hd_look: HdLook,
    /// Whether the running mod brings an HD art pack: without one the list
    /// offers only Off and its help names what it needs.
    pub(crate) hd_look_available: bool,
}

impl Default for LauncherOptionsValues {
    fn default() -> Self {
        use LauncherCheckboxId as C;
        let mut checks = [false; C::COUNT];
        for on in [
            C::Tooltips,
            C::TargetLines,
            C::ShowHidden,
            C::VSync,
            C::LockCursor,
            C::HdMapPreviews,
            #[cfg(target_os = "android")]
            C::TouchControls,
        ] {
            checks[on as usize] = true;
        }
        Self {
            checks,
            positions: [
                1, 1, 3, 4, 7, 7, 0, 0, DEFAULT_IN_GAME_UI_SCALE_POSITION, 0,
                ((DEFAULT_BATTLEFIELD_ZOOM_PERCENT - ZOOM_MIN_PERCENT) / BATTLEFIELD_ZOOM_STEP) as u8,
            ],
            color_vision: ColorVisionMode::default(),
            antialiasing: Default::default(),
            hd_look: HdLook::default(),
            hd_look_available: false,
        }
    }
}

impl Index<LauncherCheckboxId> for LauncherOptionsValues {
    type Output = bool;
    fn index(&self, id: LauncherCheckboxId) -> &bool {
        &self.checks[id as usize]
    }
}

impl IndexMut<LauncherCheckboxId> for LauncherOptionsValues {
    fn index_mut(&mut self, id: LauncherCheckboxId) -> &mut bool {
        &mut self.checks[id as usize]
    }
}

impl Index<LauncherTrackbarId> for LauncherOptionsValues {
    type Output = u8;
    fn index(&self, id: LauncherTrackbarId) -> &u8 {
        &self.positions[id as usize]
    }
}

impl IndexMut<LauncherTrackbarId> for LauncherOptionsValues {
    fn index_mut(&mut self, id: LauncherTrackbarId) -> &mut u8 {
        &mut self.positions[id as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LauncherOptionsPacked {
    pub(crate) detail_level: i32,
    pub(crate) difficulty: i32,
    pub(crate) unit_action_lines: bool,
    pub(crate) show_hidden: bool,
    pub(crate) tooltips: bool,
    pub(crate) scroll_rate: i32,
    pub(crate) score_volume: f32,
    pub(crate) sound_volume: f32,
    pub(crate) voice_volume: f32,
}

/// gamemd-derived: the fresh launcher trackbars created by primary-proc slice
/// `0x0055FDB0..0x0056047A` reject an out-of-range set-position request and
/// retain constructor position zero rather than clamping it.
pub(crate) fn admitted_initial_position(requested: i64, maximum: u8) -> u8 {
    u8::try_from(requested)
        .ok()
        .filter(|value| *value <= maximum)
        .unwrap_or(0)
}

/// gamemd-derived: launcher volume setup in primary-proc slice
/// `0x0055FDB0..0x0056047A`, fed by setters `0x005FA4A0/0x005FA510/0x005FA590`,
/// forms the x87 request `trunc(volume * 10 + 0.5)` before range admission.
pub(crate) fn admitted_volume_position(volume: f32) -> u8 {
    let request = f64::from(volume) * 10.0 + 0.5;
    if !request.is_finite() {
        return 0;
    }
    admitted_initial_position(request.trunc() as i64, 10)
}

#[derive(Debug)]
pub(crate) struct OptionsDialogState {
    labels: LauncherOptionsLabels,
    values: LauncherOptionsValues,
    zoom: Zoom,
    /// The screens the Display list offers, as the window layer reported them
    /// when this dialog was built, and the list's pick.
    displays: Vec<DisplayChoice>,
    display: DisplayTarget,
    /// The languages the Language list offers, and the tag of the one in
    /// use. Set by [`Self::set_languages`]; empty until then.
    languages: Vec<crate::i18n::LanguageChoice>,
    language: String,
    /// The size this launch opened the window at, which the Esc menu's Set
    /// Window Size button names.
    launch_window_size: (u32, u32),
    /// The Game Speed caption and fastest position available in this match.
    game_speed_caption: String,
    game_speed_maximum: u8,
    /// The real camera percentage; the rail itself uses five-point steps.
    battlefield_zoom_percent: u16,
    /// Whether the dialog is the in-game menu's: a running match greys what
    /// it keeps as it began.
    in_match: bool,
    launcher_audio_available: bool,
    pending_cues: Vec<PageCue>,
    pending_events: Vec<LauncherOptionsEvent>,
    pending_result: Option<LauncherParentResult>,
    /// The category whose page shows.
    category: Category,
    /// The controls on the GUI tree: hit tests, captures, hover, the open
    /// list and the status help.
    shell: shell::ShellGui,
}

impl Default for OptionsDialogState {
    fn default() -> Self {
        let labels = LauncherOptionsLabels::resolve(&|_| None);
        Self::new(
            labels,
            LauncherOptionsValues::default(),
            Zoom::Auto,
            false,
            Vec::new(),
            DisplayTarget::Auto,
        )
    }
}

impl OptionsDialogState {
    /// gamemd-derived: `OptionsClass__ShowLauncherDialog @ 0x0055FC80`
    /// creates each fresh `0xD5` parent, while primary-proc slice
    /// `0x0055FDB0..0x0056047A` admits initial positions; the sliders name
    /// their positions from the start. `displays` and `display` are VERA's own
    /// Display list, which gamemd's `0xD5` has no control for.
    pub(crate) fn new(
        labels: LauncherOptionsLabels,
        mut values: LauncherOptionsValues,
        zoom: Zoom,
        launcher_audio_available: bool,
        displays: Vec<DisplayChoice>,
        display: DisplayTarget,
    ) -> Self {
        use LauncherTrackbarId as Slider;
        for id in [
            Slider::Detail,
            Slider::Difficulty,
            Slider::Scroll,
            Slider::Score,
            Slider::Sound,
            Slider::Voice,
        ] {
            values[id] = admitted_initial_position(i64::from(values[id]), id.maximum());
        }
        // VERA's own slider takes the top level for a position past its range:
        // there is no boost above it to ask for.
        let strength = Slider::HouseColorStrength;
        values[strength] = values[strength].min(strength.maximum());
        Self {
            labels,
            values,
            zoom,
            displays,
            display,
            languages: Vec::new(),
            language: String::new(),
            launch_window_size: (0, 0),
            game_speed_caption: String::new(),
            game_speed_maximum: LauncherTrackbarId::GameSpeed.maximum(),
            battlefield_zoom_percent: DEFAULT_BATTLEFIELD_ZOOM_PERCENT,
            in_match: false,
            launcher_audio_available,
            pending_cues: Vec::new(),
            pending_events: Vec::new(),
            pending_result: None,
            category: Category::ALL[0],
            shell: shell::ShellGui::default(),
        }
    }

    /// What the Language list offers, and the tag of the language in use.
    pub(crate) fn set_languages(
        &mut self,
        languages: Vec<crate::i18n::LanguageChoice>,
        language: String,
    ) {
        self.languages = languages;
        self.language = language;
    }

    /// The size this launch opened the window at, width then height.
    pub(crate) fn set_launch_window_size(&mut self, size: (u32, u32)) {
        self.launch_window_size = size;
    }

    /// After a language change: the retail captions read from the string
    /// table again, and the slider steps they name with them.
    pub(crate) fn set_labels(&mut self, labels: LauncherOptionsLabels) {
        self.labels = labels;
    }

    /// A caption: VERA's (`VERA:`) from its language files, retail's from
    /// the labels the dialog holds.
    fn text(&self, key: &str) -> std::borrow::Cow<'_, str> {
        if key.starts_with("VERA:") {
            crate::i18n::tr(key).into()
        } else {
            self.labels.get(key).into()
        }
    }

    /// Whether a trackbar window is enabled: `0x00560361..0x00560467` (as
    /// `0x6B6300` does for its own three) enables the audio ones only with an
    /// output device (`Audio__HasOutputDevice @ 0x00407000`). VERA's in-game
    /// menu also greys the ones a match keeps as it began.
    pub(crate) const fn trackbar_enabled(&self, id: LauncherTrackbarId) -> bool {
        (!id.is_audio() || self.launcher_audio_available) && !(self.in_match && id.fixed_in_match())
    }

    /// gamemd-derived: the parent snapshot consumed by
    /// `OptionsClass__ApplyFromLauncherDialog @ 0x0055FAA0` maps the six
    /// positions and three normalized checkboxes exactly as below.
    pub(crate) fn pack(&self) -> LauncherOptionsPacked {
        use LauncherCheckboxId as C;
        use LauncherTrackbarId as S;
        let v = &self.values;
        LauncherOptionsPacked {
            detail_level: if v[S::Detail] == 0 { 0 } else { 2 },
            difficulty: i32::from(v[S::Difficulty]),
            unit_action_lines: v[C::TargetLines],
            show_hidden: v[C::ShowHidden],
            tooltips: v[C::Tooltips],
            scroll_rate: scroll_rate_from_position(v[S::Scroll]),
            score_volume: f32::from(v[S::Score]) * 0.1,
            sound_volume: f32::from(v[S::Sound]) * 0.1,
            voice_volume: f32::from(v[S::Voice]) * 0.1,
        }
    }

    /// Set the Game Speed slider's caption, range and current position.
    /// A position past the end shows as the first.
    pub(crate) fn set_in_game_controls(
        &mut self,
        speed_caption: String,
        fastest_position: u8,
        speed_position: u8,
    ) {
        let speed = LauncherTrackbarId::GameSpeed;
        self.game_speed_caption = speed_caption;
        self.game_speed_maximum = fastest_position.min(speed.maximum());
        self.values[speed] =
            admitted_initial_position(speed_position.into(), self.trackbar_maximum(speed));
        self.in_match = true;
    }

    /// Follow the rendered camera without feeding a slider event back to it.
    pub(crate) fn sync_battlefield_zoom(&mut self, zoom: f32) {
        let percent = ((zoom * 100.0).round() as u16).clamp(ZOOM_MIN_PERCENT, ZOOM_MAX_PERCENT);
        self.battlefield_zoom_percent = percent;
        self.values[LauncherTrackbarId::BattlefieldZoom] =
            ((percent - ZOOM_MIN_PERCENT + BATTLEFIELD_ZOOM_STEP / 2) / BATTLEFIELD_ZOOM_STEP) as u8;
    }

    /// The slider's last position. VERA: the in-game Game Speed slider ends
    /// at its last named speed, which under the relay's clock is the lobby's
    /// (`app::input::in_game_options`).
    fn trackbar_maximum(&self, id: LauncherTrackbarId) -> u8 {
        match id {
            LauncherTrackbarId::GameSpeed => self.game_speed_maximum,
            _ => id.maximum(),
        }
    }

    pub(crate) fn trackbar_position(&self, id: LauncherTrackbarId) -> u8 {
        self.values[id]
    }

    /// gamemd-derived: primary-proc slice `0x0055FDB0..0x0056047A` changes
    /// captions and queues preview/cue work only after the integer position
    /// actually changes; the accepted projection remains owned by `0x0055FAA0`.
    fn set_trackbar_position(&mut self, id: LauncherTrackbarId, position: u8) {
        if position > self.trackbar_maximum(id)
            || !self.trackbar_enabled(id)
            || self.trackbar_position(id) == position
        {
            return;
        }
        self.values[id] = position;
        let volume = f32::from(position) * 0.1;
        // The audio sliders preview instead of the notch click.
        let event = match id {
            LauncherTrackbarId::Score => LauncherOptionsEvent::ScorePreview(volume),
            LauncherTrackbarId::Sound => LauncherOptionsEvent::SoundPreview(volume),
            LauncherTrackbarId::Voice => LauncherOptionsEvent::VoicePreview(volume),
            LauncherTrackbarId::InGameTextScale => {
                self.pending_cues.push(PageCue::ListClick);
                LauncherOptionsEvent::InGameTextScaleChanged(id.scale_percent(position))
            }
            LauncherTrackbarId::BattlefieldZoom => {
                self.battlefield_zoom_percent = ZOOM_MIN_PERCENT + u16::from(position) * BATTLEFIELD_ZOOM_STEP;
                self.pending_cues.push(PageCue::ListClick);
                LauncherOptionsEvent::BattlefieldZoomChanged(self.battlefield_zoom_percent)
            }
            // 61E609..61E6DD: a changed position plays the cue. Game Speed
            // applies when the menu closes. The strength is a once-per-drag
            // setting rather than a live preview: the battle it applies to
            // loads later, and the accept writes it out.
            id => {
                self.pending_cues.push(PageCue::ListClick);
                if id != LauncherTrackbarId::HouseColorStrength {
                    return;
                }
                LauncherOptionsEvent::HouseColorStrengthChanged(
                    position + crate::rules::house_colors::STRENGTH_MIN,
                )
            }
        };
        self.pending_events.push(event);
    }

    pub(crate) fn shell_checkbox_checked(&self, id: LauncherCheckboxId) -> bool {
        self.values[id]
    }

    fn set_checkbox(&mut self, id: LauncherCheckboxId, checked: bool) {
        self.values[id] = checked;
        if id.publishes() {
            self.pending_events
                .push(LauncherOptionsEvent::Toggled(id, checked));
        }
    }

    /// Follow a full-screen change the page didn't make (the window's own
    /// title-bar button), so the box shows what the window is.
    pub(crate) fn sync_full_screen(&mut self, full_screen: bool) {
        self.values[LauncherCheckboxId::FullScreen] = full_screen;
    }

    /// Follow Ctrl+Alt+F while the page is open, so the box shows the readout.
    pub(crate) fn sync_performance_stats(&mut self, shown: bool) {
        self.values[LauncherCheckboxId::PerformanceStats] = shown;
    }

    /// A list's pick, published at once: like gamemd's resolution row
    /// (primary-proc slice `0x0055FDB0..0x0056047A`), the accepted projection
    /// `0x0055FAA0` never owns it. The window moves to a picked screen and a
    /// picked language reads from the next frame, so picking the screen or
    /// language already in use changes nothing.
    fn publish(&mut self, event: LauncherOptionsEvent) {
        use LauncherOptionsEvent as E;
        let v = &mut self.values;
        match &event {
            E::ZoomSelected(zoom) => self.zoom = *zoom,
            E::ColorVisionModeSelected(mode) => v.color_vision = *mode,
            E::AntialiasingSelected(mode) => v.antialiasing = *mode,
            E::HdLookSelected(look) => v.hd_look = *look,
            E::DisplaySelected(display) if *display == self.display => return,
            E::DisplaySelected(display) => self.display = display.clone(),
            E::LanguageSelected(tag) if *tag == self.language => return,
            E::LanguageSelected(tag) => self.language = tag.clone(),
            _ => {}
        }
        self.pending_events.push(event);
    }

    /// The Display list's rows, top to bottom: Auto, then every screen the
    /// window layer reported. Auto is first so a profile whose saved screen is
    /// gone still shows a picked row.
    pub(crate) fn display_choices(&self) -> Vec<DisplayTarget> {
        std::iter::once(DisplayTarget::Auto)
            .chain(
                self.displays
                    .iter()
                    .map(|choice| DisplayTarget::Fixed(choice.id.clone())),
            )
            .collect()
    }

    /// gamemd-derived: `OptionsClass__ShowLauncherDialog @ 0x0055FC80` gives
    /// Back, Keyboard, and terminal completion distinct parent results; the
    /// first admitted result owns the frame's teardown path.
    pub(crate) fn request_result(&mut self, result: LauncherParentResult) {
        if self.pending_result.is_none() {
            self.pending_result = Some(result);
        }
    }

    pub(crate) const fn category(&self) -> Category {
        self.category
    }

    /// Show `category`'s page in place: no slide, and nothing is applied or
    /// saved. A held slider, an open list and a pressed button don't carry
    /// over to the new page. A dialog rebuilt after Keyboard closes reopens
    /// on the page the player left the same way.
    pub(crate) fn select_category(&mut self, category: Category) {
        if self.category == category {
            return;
        }
        self.category = category;
        self.shell.clear();
    }

    /// gamemd-derived: primary-proc slice `0x0055FDB0..0x0056047A` observes
    /// control notifications in order before owner `0x0055FC80` dispatches a
    /// parent result through accepted projection `0x0055FAA0`.
    pub(crate) fn drain_output(&mut self) -> LauncherOptionsFrameOutput {
        LauncherOptionsFrameOutput {
            cues: std::mem::take(&mut self.pending_cues),
            events: std::mem::take(&mut self.pending_events),
            result: self.pending_result.take(),
        }
    }

    /// VERA's team-colour strength as the level the profile stores: the
    /// slider's position lifted onto the [`crate::rules::house_colors`] scale.
    pub(crate) fn house_color_strength(&self) -> u8 {
        self.values[LauncherTrackbarId::HouseColorStrength]
            + crate::rules::house_colors::STRENGTH_MIN
    }
}

#[cfg(test)]
impl OptionsDialogState {
    /// The screens the Display list offers, in the window layer's order.
    pub(crate) fn displays(&self) -> &[DisplayChoice] {
        &self.displays
    }
}

#[cfg(all(test, tests_ui))]
mod tests {
    use super::*;
    use crate::ui::main_menu_dialogs::options::shell::LauncherOptionsLayout;
    use crate::ui::shell::geom::RectPx;

    /// The frame's cues and events.
    fn drained(state: &mut OptionsDialogState) -> (Vec<PageCue>, Vec<LauncherOptionsEvent>) {
        let output = state.drain_output();
        (output.cues, output.events)
    }

    fn labels() -> LauncherOptionsLabels {
        LauncherOptionsLabels::resolve(&|_| None)
    }

    fn state(audio: bool) -> OptionsDialogState {
        OptionsDialogState::new(
            labels(),
            LauncherOptionsValues::default(),
            Zoom::Percent(200),
            audio,
            Vec::new(),
            DisplayTarget::Auto,
        )
    }

    /// A category's page in the retail 800x600 window.
    fn page(category: Category) -> LauncherOptionsLayout {
        LauncherOptionsLayout::new(800, 600, category)
    }

    fn checkbox(layout: &LauncherOptionsLayout, id: LauncherCheckboxId) -> RectPx {
        layout.checkbox_rect(id).unwrap()
    }

    #[test]
    fn initial_control_requests_reject_out_of_range_and_nonfinite_volume() {
        assert_eq!(admitted_initial_position(-1, 6), 0);
        assert_eq!(admitted_initial_position(7, 6), 0);
        assert_eq!(admitted_initial_position(6, 6), 6);
        assert_eq!(admitted_volume_position(0.74), 7);
        assert_eq!(admitted_volume_position(0.75), 8);
        assert_eq!(admitted_volume_position(-0.2), 0);
        assert_eq!(admitted_volume_position(1.1), 0);
        assert_eq!(admitted_volume_position(f32::NAN), 0);
        assert_eq!(admitted_volume_position(f32::INFINITY), 0);
    }

    #[test]
    fn thumb_down_captures_without_jump_and_captured_motion_is_x_only() {
        let mut state = state(true);
        let layout = page(Category::LauncherMain);
        let id = LauncherTrackbarId::Difficulty;
        let rect = layout.trackbar_rect(id).unwrap();
        let before = state.trackbar_position(id);
        let left = state.shell_trackbar_thumb_left(id, rect, layout.scale);
        let y = rect.y + rect.h - 1;
        state.shell_mouse_down(rect.x + left + 5, y, &layout);
        assert_eq!(state.trackbar_position(id), before);
        assert_eq!(state.shell_trackbar_hold(), Some((id, true)));
        state.shell_mouse_move(rect.x + rect.w - 1, y - 400, &layout);
        assert_eq!(state.trackbar_position(id), 2);
        state.shell_mouse_up(rect.x + rect.w - 1, y - 400, &layout);
        assert_eq!(state.shell_trackbar_hold(), None);
    }

    #[test]
    fn checkbox_hit_is_strict_icon_square_and_cue_follows_toggle() {
        let mut state = state(true);
        let layout = page(Category::LauncherMain);
        let rect = checkbox(&layout, LauncherCheckboxId::Tooltips);
        let click = |state: &mut OptionsDialogState, x, y| {
            state.shell_mouse_down(rect.x + x, rect.y + y, &layout);
            state.shell_mouse_up(rect.x + x, rect.y + y, &layout);
        };
        assert!(state.values[LauncherCheckboxId::Tooltips]);
        click(&mut state, 17, rect.h - 1);
        assert!(!state.values[LauncherCheckboxId::Tooltips]);
        assert_eq!(drained(&mut state), (vec![PageCue::Checkbox], vec![]));
        click(&mut state, 18, 5);
        click(&mut state, 80, 5);
        assert!(!state.values[LauncherCheckboxId::Tooltips]);
        assert_eq!(drained(&mut state), (vec![], vec![]));
    }

    #[test]
    fn escape_is_no_event_and_first_parent_result_wins_one_frame() {
        let mut state = state(true);
        assert!(state.drain_output().events.is_empty());
        state.request_result(LauncherParentResult::Keyboard);
        state.request_result(LauncherParentResult::Back);
        assert_eq!(
            state.drain_output().result,
            Some(LauncherParentResult::Keyboard)
        );
        assert_eq!(state.drain_output().result, None);
    }

    fn display_settings() -> Vec<DisplayChoice> {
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
                refresh_millihertz: Some(143_999),
            },
            DisplayChoice {
                id: "\\\\.\\DISPLAY3".to_owned(),
                width: 800,
                height: 600,
                refresh_millihertz: None,
            },
        ]
    }

    #[test]
    fn display_target_round_trips_through_its_ini_value() {
        assert_eq!(DisplayTarget::Auto.ini_value(), "");
        assert_eq!(DisplayTarget::from_ini_value(""), DisplayTarget::Auto);
        // A name the machine no longer has is kept: unplugging a screen must
        // not silently rewrite the player's choice.
        let named = DisplayTarget::Fixed("\\\\.\\DISPLAY2".to_owned());
        assert_eq!(named.ini_value(), "\\\\.\\DISPLAY2");
        assert_eq!(
            DisplayTarget::from_ini_value(named.ini_value()),
            named,
            "a retained name survives a restart"
        );
    }

    #[test]
    fn a_saved_screen_that_is_gone_still_opens_on_auto() {
        // The profile keeps a name this desktop no longer has. The face shows
        // it, so the player can see what is saved, and Auto is one row away.
        let state = OptionsDialogState::new(
            labels(),
            LauncherOptionsValues::default(),
            Zoom::Auto,
            true,
            display_settings(),
            DisplayTarget::Fixed("\\\\.\\DISPLAY7".to_owned()),
        );
        assert_eq!(state.display_choices().len(), 4);
    }

    #[test]
    fn fullscreen_resolution_fits_the_desktop_at_its_own_aspect() {
        use crate::app::frontend::startup_options::ScreenSize;
        let source = ScreenSize { width: 1600, height: 900 };
        let fitted = ZoomGeometry::for_fullscreen_resolution(2560, 1600, source);
        assert_eq!((fitted.src_width, fitted.src_height), (1600, 900));
        assert_eq!(fitted.frame_size(), (2560, 1440));
        assert_eq!(fitted.origin, (0, 80));
        assert!(ZoomGeometry::for_fullscreen_resolution(1280, 720, source).is_whole_window(1280, 720));
    }


}

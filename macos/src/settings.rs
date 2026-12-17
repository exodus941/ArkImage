//! Configuration dialog (F5). Pages and settings follow Honeyview's; the look follows
//! WinUI 3 dark (see settings_draw.rs). Changes apply live; OK saves, closing the
//! window (X or Esc) restores the settings it opened with.

use std::{num::NonZeroU32, sync::Arc};

use winit::window::Window;

use crate::config::Config;
use crate::render::Canvas;
use crate::text::Face;
use crate::ui::{self as u, SLATE100, SLATE200, SLATE300, SLATE400, SLATE500, ACCENT};
use crate::text::Text;

#[path = "settings_draw.rs"]
mod drawing;
use drawing::{draw, dropdown, DrawState};

pub const W: f64 = 928.0;
pub const H: f64 = 600.0;

/// RGB to hue (0..360), saturation and brightness (0..100), as ArkVid's subtitle colour.
pub fn to_hsb(c: u32) -> (f32, f32, f32) {
    let (r, g, b) = (((c >> 16) & 255) as f32 / 255.0, ((c >> 8) & 255) as f32 / 255.0, (c & 255) as f32 / 255.0);
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        60.0 * (((g - b) / d) % 6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    let h = if h < 0.0 { h + 360.0 } else { h };
    (h, if max == 0.0 { 0.0 } else { d / max * 100.0 }, max * 100.0)
}

/// The hue last set or seen. A grey has no hue of its own, so dragging S up from a grey
/// keeps the hue the user chose instead of jumping to red.
static LAST_HUE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `to_hsb`, with a grey taking the remembered hue.
fn hsb_of(c: u32) -> (f32, f32, f32) {
    let (h, s, b) = to_hsb(c);
    if s.round() > 0.0 {
        LAST_HUE.store(h.round() as u32 % 360, std::sync::atomic::Ordering::Relaxed);
        (h, s, b)
    } else {
        (LAST_HUE.load(std::sync::atomic::Ordering::Relaxed) as f32, s, b)
    }
}

pub fn from_hsb(h: f32, s: f32, v: f32) -> u32 {
    let (s, v) = ((s / 100.0).clamp(0.0, 1.0), (v / 100.0).clamp(0.0, 1.0));
    let h = h.rem_euclid(360.0);
    let f = |n: f32| {
        let k = (n + h / 60.0) % 6.0;
        v - v * s * k.min(4.0 - k).clamp(0.0, 1.0)
    };
    let to = |x: f32| (x * 255.0).round() as u32;
    (to(f(5.0)) << 16) | (to(f(3.0)) << 8) | to(f(1.0))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum BoolF {
    ConfirmDelete,
    EscExits,
    LockTop,
    LockBottom,
    AlignTop,
    StretchSmall,
    ExifRotate,
    Grid,
    WheelZoom,
    ClickSide,
    SortDesc,
    AutoUpdate,
    Gpu,
    Acrylic,
    /// The slide and motion blur between images.
    Transition,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ChoiceF {
    EndAction,
    ViewMode,
    Filter,
    Sort,
    /// Resize kernel of the selected filter preset.
    Kernel,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum NumF {
    ThumbCacheMb,
    /// Halo prevention, sharpen amount, radius and threshold, and grain smoothing of the
    /// selected filter preset.
    Halo,
    Amount,
    Radius,
    Threshold,
    Grain,
    /// The background colour as hex, and as hue, saturation and brightness.
    Hex,
    Hue,
    Sat,
    Bri,
}

/// The Filters tab's index in TABS.
pub const FILTERS_TAB: usize = 3;

/// Preset list rows, 32 px each. The list runs from the page top to 16 px above the
/// footer, less 12 px and the 32 px New Preset button; as many rows show as fit.
pub const PRESET_ROW: f32 = 32.0;

/// Help under the preset fields.
/// The hold-to-compare buttons under the preset fields, in order.
pub const AB_LABELS: [&str; 3] = ["Unfiltered", "Last kernel", "Last value"];

/// Help under the compare buttons, one line each at the fields' width.
pub const PRESET_NOTES: [&str; 2] = ["Built-in presets are locked: clone one to change it.", "Double-click yours to rename it. Click a value to type it."];

/// The value `f` had when Settings opened, if it differs now (the undo button's value).
/// A preset field counts only on the same preset, by place and name.
pub fn undo_value(f: NumF, c: &Config, snap: &Config) -> Option<i64> {
    let mut s = snap.clone();
    s.filter = c.filter;
    if f.preset_field() {
        let nb = crate::filters::builtin_count();
        let i = (c.filter as usize).checked_sub(nb)?;
        if s.filter_presets.get(i)?.name != c.filter_presets.get(i)?.name {
            return None;
        }
    }
    let v = f.spec(&s).0;
    (v != f.spec(c).0).then_some(v)
}

/// The preset fields a value change can name, with their labels on the page.
const AB_FIELDS: [(NumF, &str); 5] = [(NumF::Halo, "Halo prevention"), (NumF::Amount, "Sharpening"), (NumF::Radius, "Radius"), (NumF::Threshold, "Threshold"), (NumF::Grain, "Grain smoothing")];

/// One compare button's words: its tooltip, and while held, what it shows against
/// what is selected. `from` is the preset it shows (None: the button is off).
pub fn ab_text(c: &Config, which: usize, from: Option<&crate::filters::Preset>, image: bool) -> (String, String) {
    let now = crate::filters::get(&c.filter_presets, c.filter);
    // the name without its note: "Eagle (pixel art)" is "Eagle", so the caption fits a line
    let kname = |k: u8| crate::filters::KERNELS.get(k as usize).copied().unwrap_or("?").split(" (").next().unwrap_or("?").to_string();
    // a field's shown value in a preset, via a copy of the settings holding it
    let shown = |f: NumF, p: &crate::filters::Preset| {
        let mut cc = c.clone();
        if let Some(q) = user_preset(&mut cc) {
            *q = p.clone();
        }
        f.show(&cc)
    };
    let (Some(from), true) = (from, image) else {
        let tip = match which {
            _ if !image => "Open an image to compare.",
            1 => "Change the kernel to compare with the one before.",
            _ => "Change a value to compare with the one before.",
        };
        return (tip.to_string(), String::new());
    };
    match which {
        0 => ("Hold to see the image unfiltered.".into(), format!("Now showing unfiltered against {} ({}) (current).", now.name, kname(now.kernel))),
        1 => {
            let (a, b) = (kname(from.kernel), kname(now.kernel));
            (format!("Hold to see the image with {a}, the kernel before."), format!("Now showing {a} against {b} (current)."))
        }
        _ => {
            let f = AB_FIELDS.iter().find(|(f, _)| shown(*f, from) != shown(*f, &now));
            let Some((f, label)) = f else { return ("Hold to see the value before.".into(), "Now showing the value before".into()) };
            let (a, b) = (shown(*f, from), shown(*f, &now));
            // the label once: "Halo prevention 0% against Halo prevention 100%" ran past the panel
            (format!("Hold to see the image with {label} {a}, the value before."), format!("Now showing {label} {a} against {b} (current)."))
        }
    }
}

/// One row of the preset list.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PresetRow {
    /// "Built-in" or "Yours".
    Header(&'static str),
    /// Preset index among all presets.
    Preset(usize),
}

/// The preset list: the built-ins, then the user's own under their own header.
pub fn preset_rows(c: &Config) -> Vec<PresetRow> {
    let nb = crate::filters::builtin_count();
    let mut v = vec![PresetRow::Header("Built-in")];
    v.extend((0..nb).map(PresetRow::Preset));
    if !c.filter_presets.is_empty() {
        v.push(PresetRow::Header("Yours"));
        v.extend((nb..nb + c.filter_presets.len()).map(PresetRow::Preset));
    }
    v
}

/// The selected preset, if the user may edit it.
pub fn user_preset(c: &mut Config) -> Option<&mut crate::filters::Preset> {
    let i = (c.filter as usize).checked_sub(crate::filters::builtin_count())?;
    c.filter_presets.get_mut(i)
}

/// True when the selected preset is one of the read-only built-ins.
pub fn preset_locked(c: &Config) -> bool {
    crate::filters::is_builtin(c.filter)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PathF {
    Photo1,
    Photo2,
    Editor,
}

impl BoolF {
    pub fn get(self, c: &Config) -> bool {
        match self {
            BoolF::ConfirmDelete => c.confirm_delete,
            BoolF::EscExits => c.esc_exits,
            BoolF::LockTop => c.lock_top,
            BoolF::LockBottom => c.lock_bottom,
            BoolF::AlignTop => c.align_top,
            BoolF::StretchSmall => c.stretch_small,
            BoolF::ExifRotate => c.exif_rotate,
            BoolF::Grid => c.transparent_grid,
            BoolF::WheelZoom => c.wheel_zoom,
            BoolF::ClickSide => c.click_side_turn,
            BoolF::SortDesc => c.sort_desc,
            BoolF::AutoUpdate => c.auto_update,
            BoolF::Gpu => c.gpu,
            BoolF::Acrylic => c.acrylic,
            BoolF::Transition => c.slide_ms > 0,
        }
    }
    /// False for a switch the user may not change now.
    pub fn editable(self, _c: &Config) -> bool {
        true
    }
    pub fn toggle(self, c: &mut Config) {
        let v = !self.get(c);
        match self {
            BoolF::ConfirmDelete => c.confirm_delete = v,
            BoolF::EscExits => c.esc_exits = v,
            BoolF::LockTop => c.lock_top = v,
            BoolF::LockBottom => c.lock_bottom = v,
            BoolF::AlignTop => c.align_top = v,
            BoolF::StretchSmall => c.stretch_small = v,
            BoolF::ExifRotate => c.exif_rotate = v,
            BoolF::Grid => c.transparent_grid = v,
            BoolF::WheelZoom => c.wheel_zoom = v,
            BoolF::ClickSide => c.click_side_turn = v,
            BoolF::SortDesc => c.sort_desc = v,
            BoolF::AutoUpdate => c.auto_update = v,
            BoolF::Gpu => c.gpu = v,
            BoolF::Acrylic => c.acrylic = v,
            BoolF::Transition => c.slide_ms = if v { 250 } else { 0 },
        }
    }
}

impl ChoiceF {
    pub fn options(self, c: &Config) -> Vec<String> {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect();
        match self {
            ChoiceF::EndAction => s(&["Do nothing", "Go to the First File", "Go to the Next/Previous Folder/File"]),
            ChoiceF::ViewMode => s(&["Original Size (100%)", "Fit in Window", "Fit to Width"]),
            ChoiceF::Filter => crate::filters::all(&c.filter_presets)
                .into_iter()
                .enumerate()
                .map(|(i, p)| if crate::filters::is_builtin(i as u8) { format!("{} (built-in)", p.name) } else { p.name })
                .collect(),
            ChoiceF::Sort => s(&["Name", "Date modified", "Size", "Type"]),
            // index 0 ("Interpolation setting") is not offered: the list starts at 1
            ChoiceF::Kernel => s(&crate::filters::KERNELS[1..]),
        }
    }
    /// The hover description of option `i`, if this list has them (the resize kernels).
    pub fn info(self, i: usize) -> Option<&'static str> {
        match self {
            ChoiceF::Kernel => crate::filters::KERNEL_INFO.get(i + 1).copied().filter(|s| !s.is_empty()),
            _ => None,
        }
    }
    pub fn get(self, c: &Config) -> u8 {
        match self {
            ChoiceF::EndAction => c.end_action,
            ChoiceF::ViewMode => c.view_mode,
            ChoiceF::Filter => c.filter,
            ChoiceF::Sort => c.sort,
            ChoiceF::Kernel => crate::filters::get(&c.filter_presets, c.filter).kernel.saturating_sub(1),
        }
    }
    /// False for a control the user may not change now (a built-in preset's fields).
    pub fn editable(self, c: &Config) -> bool {
        self != ChoiceF::Kernel || !preset_locked(c)
    }
    pub fn set(self, c: &mut Config, v: u8) {
        match self {
            ChoiceF::EndAction => c.end_action = v,
            ChoiceF::ViewMode => c.view_mode = v,
            ChoiceF::Filter => c.filter = v,
            ChoiceF::Sort => c.sort = v,
            ChoiceF::Kernel => {
                if let Some(p) = user_preset(c) {
                    p.kernel = (v + 1).min(crate::filters::KERNELS.len() as u8 - 1);
                }
            }
        }
    }
}

impl NumF {
    /// (value, step, min, max, unit)
    pub fn spec(self, c: &Config) -> (i64, i64, i64, i64, &'static str) {
        use crate::filters as f;
        let p = f::get(&c.filter_presets, c.filter);
        let (h, s, b) = hsb_of(c.bg_color);
        match self {
            NumF::Hex => (c.bg_color as i64, 1, 0, 0xFFFFFF, ""),
            NumF::Hue => (h.round() as i64 % 360, 1, 0, 359, "°"),
            NumF::Sat => (s.round() as i64, 1, 0, 100, "%"),
            NumF::Bri => (b.round() as i64, 1, 0, 100, "%"),
            NumF::ThumbCacheMb => (c.thumb_cache_mb as i64, 256, 0, 16384, "MB"),
            NumF::Amount => (p.amount as i64, 10, 0, f::AMOUNT_MAX as i64, ""),
            NumF::Radius => (p.radius as i64, 10, f::RADIUS_MIN as i64, f::RADIUS_MAX as i64, "px"),
            NumF::Threshold => (p.threshold as i64, 1, 0, f::THRESHOLD_MAX as i64, ""),
            NumF::Halo => (p.halo as i64, 5, 0, f::HALO_MAX as i64, "%"),
            NumF::Grain => (p.grain as i64, 1, 0, f::GRAIN_MAX as i64, ""),
        }
    }
    /// The value as shown: amount and radius are stored in hundredths.
    pub fn show(self, c: &Config) -> String {
        let (v, _, _, _, unit) = self.spec(c);
        let num = match self {
            NumF::Hex => return format!("#{v:06X}"),
            NumF::Hue | NumF::Sat | NumF::Bri | NumF::Halo => return format!("{v}{unit}"),
            NumF::Amount | NumF::Radius => format!("{:.2}", v as f64 / 100.0),
            _ => v.to_string(),
        };
        if unit.is_empty() { num } else { format!("{num} {unit}") }
    }
    /// H, S and B change when dragged sideways, as in ArkVid.
    pub fn drags(self) -> bool {
        matches!(self, NumF::Hue | NumF::Sat | NumF::Bri)
    }
    /// Value per design px of drag: each crosses its whole range in 200 px.
    pub fn drag_step(self) -> f32 {
        if self == NumF::Hue { 1.8 } else { 0.5 }
    }
    pub fn editable(self, c: &Config) -> bool {
        !self.preset_field() || !preset_locked(c)
    }
    /// A field of the selected filter preset; each has a slider beside it.
    pub fn preset_field(self) -> bool {
        matches!(self, NumF::Halo | NumF::Amount | NumF::Radius | NumF::Threshold | NumF::Grain)
    }
    pub fn step(self, c: &mut Config, dir: i64) {
        if !self.editable(c) {
            return;
        }
        let (v, st, _, _, _) = self.spec(c);
        // snap to the step grid, then move one step
        self.set(c, (v / st) * st + dir * st);
    }
    /// Amount and radius take two decimals.
    pub fn decimals(self) -> bool {
        matches!(self, NumF::Amount | NumF::Radius)
    }
    /// The value as typed: the shown number without its unit.
    pub fn plain(self, c: &Config) -> String {
        let v = self.spec(c).0;
        if self == NumF::Hex {
            return format!("#{v:06X}");
        }
        if self.decimals() { format!("{:.2}", v as f64 / 100.0) } else { v.to_string() }
    }
    /// Parse typed text into the stored unit; None if it is not a number.
    pub fn parse(self, s: &str) -> Option<i64> {
        if self == NumF::Hex {
            // six hex digits, with or without '#'; anything shorter waits for more typing
            let h = s.trim().trim_start_matches('#');
            return (h.len() == 6).then(|| i64::from_str_radix(h, 16).ok()).flatten();
        }
        let x: f64 = s.trim().parse().ok().filter(|x: &f64| x.is_finite())?;
        Some(if self.decimals() { (x * 100.0).round() as i64 } else { x.round() as i64 })
    }
    /// Store a value (in the stored unit), clamped to the field's range.
    pub fn set(self, c: &mut Config, v: i64) {
        if !self.editable(c) {
            return;
        }
        let (_, _, lo, hi, _) = self.spec(c);
        let nv = v.clamp(lo, hi);
        let (h, s, b) = hsb_of(c.bg_color);
        match self {
            NumF::Hex => c.bg_color = nv as u32,
            NumF::Hue => {
                LAST_HUE.store(nv as u32, std::sync::atomic::Ordering::Relaxed);
                c.bg_color = from_hsb(nv as f32, s, b)
            }
            NumF::Sat => c.bg_color = from_hsb(h, nv as f32, b),
            NumF::Bri => c.bg_color = from_hsb(h, s, nv as f32),
            NumF::ThumbCacheMb => c.thumb_cache_mb = nv as u64,
            NumF::Amount => user_preset(c).into_iter().for_each(|p| p.amount = nv as u16),
            NumF::Radius => user_preset(c).into_iter().for_each(|p| p.radius = nv as u16),
            NumF::Threshold => user_preset(c).into_iter().for_each(|p| p.threshold = nv as u8),
            NumF::Halo => user_preset(c).into_iter().for_each(|p| p.halo = nv as u8),
            NumF::Grain => user_preset(c).into_iter().for_each(|p| p.grain = nv as u8),
        }
    }
}

impl PathF {
    pub fn get(self, c: &Config) -> &str {
        match self {
            PathF::Photo1 => &c.photo_folder1,
            PathF::Photo2 => &c.photo_folder2,
            PathF::Editor => &c.editor,
        }
    }
    pub fn set(self, c: &mut Config, v: String) {
        match self {
            PathF::Photo1 => c.photo_folder1 = v,
            PathF::Photo2 => c.photo_folder2 = v,
            PathF::Editor => c.editor = v,
        }
    }
}

enum Ctl {
    Check(&'static str, BoolF),
    Choice(&'static str, ChoiceF),
    Num(&'static str, NumF),
    /// Background colour: a preview box, then hex, hue, saturation and brightness fields.
    Colour(&'static str),
    Path(&'static str, PathF),
    Button(&'static str, Act),
    /// The version and the update check: status on the left, button on the right.
    Version,
    Note(&'static str),
    /// The Filters page: the preset list with New Preset under it, and the selected
    /// preset's fields beside it.
    PresetEditor,
    KeyHeader,
    KeyRow(usize),
    MouseRow(usize),
    Gap,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Act {
    Tab(usize),
    Toggle(BoolF),
    Choice(ChoiceF),
    Step(NumF, i64),
    Browse(PathF),
    Clear(PathF),
    OpenIni,
    ClearThumbs,
    /// A new user preset, from No Filter.
    PresetNew,
    /// Select preset `i` (a second click soon after renames a user preset).
    PresetSelect(usize),
    /// Copy preset `i` into a new user preset.
    PresetClone(usize),
    /// Delete user preset `i` (index among all presets).
    PresetDelete(usize),
    /// Start typing a new name for the selected user preset.
    PresetRename,
    /// The preset list's area, for the mouse wheel.
    PresetList,
    /// Press and drag a preset field's slider.
    Slide(NumF),
    /// Hold to compare: 0 unfiltered, 1 the previous kernel, 2 the previous value.
    AbHold(u8),
    /// The undo button inside a changed value box: back to the value Settings opened with.
    NumUndo(NumF),
    /// Start typing a value into a number field.
    NumEdit(NumF),
    KeyToggle(usize),
    KeyCapture(usize),
    KeyAction(usize),
    MouseToggle(usize),
    MouseAction(usize),
    /// Reset every setting to its default (asks first).
    Reset,
    /// Install or reinstall ArkImage for this user.
    Install,
    /// macOS: make ArkImage the default app for the supported image types.
    MakeDefault,
    /// Check GitHub for a newer version now.
    CheckUpdate,
    /// Open the GitHub page in the browser.
    GitHub,
    /// Hover only: the update status was cut to 2 lines; hovering shows all of it.
    StatusTip,
    Ok,
    /// Close without saving.
    Cancel,
}

pub const TABS: [&str; 8] = ["General", "View", "Image Processing", "Filters", "Navigation", "Keyboard", "Mouse", "Miscellaneous"];

fn page(i: usize) -> Vec<Ctl> {
    use Ctl::*;
    match i {
        0 => vec![
            Check("Ask for confirmation before deleting a file", BoolF::ConfirmDelete),
            Check("ESC key to exit window", BoolF::EscExits),
            Gap,
            Choice("Action when on last/first image:", ChoiceF::EndAction),
            Gap,
            #[cfg(windows)]
            Button("ArkImage for this Windows user", Act::Install),
            #[cfg(target_os = "macos")]
            Button("Open supported images with ArkImage by default", Act::MakeDefault),
            Check("Check for updates at startup", BoolF::AutoUpdate),
            Button("Reset all settings to their defaults", Act::Reset),
            Version,
        ],
        1 => vec![
            Check("Keep the title bar visible (Lock, hotkey `)", BoolF::LockTop),
            Check("Keep the bottom control bar visible (Lock, hotkey ~)", BoolF::LockBottom),
            Check("Show the top of the image if the image is bigger than window", BoolF::AlignTop),
            Check("Stretch Small Images", BoolF::StretchSmall),
            Check("Acrylic background (if supported) for single instances", BoolF::Acrylic),
            Check("Transition animation between images (slide and motion blur)", BoolF::Transition),
            Gap,
            Choice("Default view:", ChoiceF::ViewMode),
            Colour("Background Color:"),
        ],
        2 => vec![
            Check("Use GPU acceleration when available", BoolF::Gpu),
            Gap,
            Check("Auto rotate images based on EXIF info", BoolF::ExifRotate),
            Check("Grid background for transparent images", BoolF::Grid),
            Gap,
            Num("Thumbnail cache on disk (0 = off):", NumF::ThumbCacheMb),
        ],
        FILTERS_TAB => vec![PresetEditor],
        4 => vec![
            Choice("Sort by:", ChoiceF::Sort),
            Check("Descending", BoolF::SortDesc),
            Gap,
        ],
        5 => {
            let mut v = vec![KeyHeader];
            v.extend((0..crate::bindings::KEY_SLOTS).map(KeyRow));
            v
        }
        6 => {
            let mut v = vec![];
            v.extend((0..crate::bindings::MOUSE_SLOTS.len()).map(MouseRow));
            v.extend([Gap, Check("Turn page when left or right side of screen is clicked", BoolF::ClickSide), Check("Mouse wheel zooms (overrides the wheel actions)", BoolF::WheelZoom)]);
            v
        }
        _ => vec![
            Path("Photo Folder 1:", PathF::Photo1),
            Path("Photo Folder 2:", PathF::Photo2),
            Path("Image Editor:", PathF::Editor),
            Gap,
            Button("Open configuration file", Act::OpenIni),
            Button("Clear thumbnail cache", Act::ClearThumbs),
        ],
    }
}

pub struct Hit {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    pub act: Act,
}

/// An open dropdown, drawn by ArkImage (not the system menu) so each option can show a
/// description on hover. Physical px.
pub struct Drop {
    pub f: ChoiceF,
    /// The choice box: left, bottom edge, width, and its top (to open upwards).
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub top: f32,
    /// First option shown (the list scrolls by whole rows), and the hovered option.
    pub first: usize,
    pub hover: Option<usize>,
    /// The option hovered before, whose tooltip fades out, and when the hover changed.
    pub old: Option<usize>,
    pub hover_at: std::time::Instant,
    /// As last drawn: each shown option (index, x0, y0, x1, y1), the list's rectangle and
    /// how many rows fit.
    pub rows: Vec<(usize, f32, f32, f32, f32)>,
    pub rect: (f32, f32, f32, f32),
    pub fit: usize,
    /// The scroll bar as last drawn: its grab area (x0, x1), track (top, height), handle
    /// (top, height); None when nothing scrolls. Hovered, and the drag's grab offset.
    pub bar: Option<(f32, f32, f32, f32, f32, f32)>,
    pub bar_hot: bool,
    pub bar_drag: Option<f32>,
    /// When it opened, and when it began to close: the list fades in and out over 125 ms.
    /// A closing list takes no input and is dropped once faded.
    pub opened_at: std::time::Instant,
    pub closing: Option<std::time::Instant>,
}

pub struct Dialog {
    pub window: Arc<Window>,
    _ctx: softbuffer::Context<Arc<Window>>,
    surface: softbuffer::Surface<Arc<Window>, Arc<Window>>,
    pub tab: usize,
    pub snapshot: Config,
    pub cursor: (f32, f32),
    pub hover: Option<Act>,
    /// Hover fade per control (0-1), and when it was last stepped.
    hover_fx: Vec<(Act, f32)>,
    hover_at: std::time::Instant,
    /// Keyboard slot waiting for a key press.
    pub capturing: Option<usize>,
    /// Typing a new name for the selected filter preset.
    pub renaming: bool,
    /// Hold-to-compare buttons: which may be held, and which is held now.
    pub ab_on: [bool; 3],
    pub ab_held: Option<u8>,
    /// The user preset whose Delete waits for its check (delete) or cross (keep).
    pub del_confirm: Option<usize>,
    /// Each button's tooltip, and the caption while one is held.
    pub ab_tips: [String; 3],
    pub ab_caption: String,
    /// The whole name is selected: the first key replaces it.
    pub rename_fresh: bool,
    /// First row of the preset list shown (the list scrolls by whole rows), and how many
    /// rows fit in the window as last drawn.
    pub preset_first: usize,
    pub preset_fit: usize,
    /// A number field being typed into, and the text so far.
    pub num_edit: Option<(NumF, String)>,
    /// Page scroll, design px, and the most it can scroll on the current page.
    pub scroll: f32,
    pub scroll_max: f32,
    /// The window has a Mica backdrop: the navigation pane is drawn see-through.
    pub mica: bool,
    /// The dialog's opacity now, and a fade in progress (from, to, start, seconds); set
    /// on each redraw (Core Animation fades lost to a fade-out still running).
    pub alpha: f32,
    pub fade: Option<(f32, f32, std::time::Instant, f32)>,
    /// The install card over the dialog, its button rectangles and hovered button.
    pub card: Option<crate::install::Card>,
    pub card_hits: Vec<(f32, f32, f32, f32)>,
    pub card_hover: Option<usize>,
    /// When the card appeared, for its 250 ms fade-in.
    pub card_at: Option<std::time::Instant>,
    /// Update check shown in the Version row, the one before it, and when it changed.
    pub upd: Upd,
    upd_prev: Upd,
    upd_at: std::time::Instant,
    hits: Vec<Hit>,
    /// The open dropdown, if any.
    pub drop: Option<Drop>,
}

/// What the Version row in Settings > General shows.
#[derive(Clone, PartialEq, Debug)]
pub enum Upd {
    /// "Version x.y.z"
    Idle,
    /// Throbber, "Checking for updates..."
    Checking,
    /// Download icon, "Downloading update x.y.z..."
    Found(String),
    /// Check icon, "You are already on the latest version."
    Latest,
    Failed(String),
}

/// Version row cross-fade, seconds.
const UPD_FADE: f32 = 0.25;

impl Dialog {
    /// Change the Version row; the old state fades out as the new one fades in.
    pub fn set_upd(&mut self, u: Upd) {
        if u != self.upd {
            self.upd_prev = std::mem::replace(&mut self.upd, u);
            self.upd_at = std::time::Instant::now();
            self.window.request_redraw();
        }
    }

    pub fn new(window: Arc<Window>, snapshot: Config, tab: usize) -> Option<Self> {
        let ctx = softbuffer::Context::new(window.clone()).ok()?;
        let surface = softbuffer::Surface::new(&ctx, window.clone()).ok()?;
        Some(Self { window, _ctx: ctx, surface, tab, snapshot, cursor: (0.0, 0.0), hover: None, hover_fx: Vec::new(), hover_at: std::time::Instant::now(), capturing: None, renaming: false, ab_on: [false; 3], ab_held: None, del_confirm: None, ab_tips: Default::default(), ab_caption: String::new(), rename_fresh: false, preset_first: 0, preset_fit: 8, num_edit: None, scroll: 0.0, scroll_max: 0.0, mica: false, alpha: 1.0, fade: None, card: None, card_hits: Vec::new(), card_hover: None, card_at: None, upd: Upd::Idle, upd_prev: Upd::Idle, upd_at: std::time::Instant::now(), hits: Vec::new(), drop: None })
    }

    /// Scroll the page by `dy` design px.
    pub fn scroll_by(&mut self, dy: f32) {
        self.scroll = (self.scroll + dy).clamp(0.0, self.scroll_max);
        self.window.request_redraw();
    }

    /// True when (x, y) is over the preset list.
    pub fn in_preset_list(&self, x: f32, y: f32) -> bool {
        self.hits.iter().any(|h| h.act == Act::PresetList && x >= h.x0 && x < h.x1 && y >= h.y0 && y < h.y1)
    }

    /// Scroll the preset list by `rows`, within its length.
    pub fn scroll_presets(&mut self, rows: i32, cfg: &Config) {
        let max = preset_rows(cfg).len().saturating_sub(self.preset_fit);
        self.preset_first = (self.preset_first as i32 + rows).clamp(0, max as i32) as usize;
        self.window.request_redraw();
    }

    /// Scroll the preset list so preset `i` shows.
    pub fn reveal_preset(&mut self, i: usize, cfg: &Config) {
        let Some(r) = preset_rows(cfg).iter().position(|x| *x == PresetRow::Preset(i)) else { return };
        if r < self.preset_first {
            self.preset_first = r;
        } else if r >= self.preset_first + self.preset_fit {
            self.preset_first = r + 1 - self.preset_fit;
        }
    }

    /// The page's number fields as drawn: (top, left, field).
    pub fn num_fields(&self) -> Vec<(f32, f32, NumF)> {
        self.hits.iter().filter_map(|h| match h.act {
            Act::NumEdit(f) => Some((h.y0, h.x0, f)),
            _ => None,
        }).collect()
    }

    pub fn hit(&self, x: f32, y: f32) -> Option<Act> {
        self.hits.iter().rev().find(|h| x >= h.x0 && x < h.x1 && y >= h.y0 && y < h.y1).map(|h| h.act)
    }

    /// Where a choice box sits, for placing its popup menu (physical px: left, bottom, width).
    pub fn anchor(&self, act: Act) -> Option<(f32, f32, f32)> {
        self.hits.iter().find(|h| h.act == act).map(|h| (h.x0, h.y1, h.x1 - h.x0))
    }

    /// For the ARKIMAGE_TEST_CHOICE hook: the first choice box.
    pub fn first_choice(&self) -> Option<Act> {
        self.hits.iter().find(|h| matches!(h.act, Act::Choice(_))).map(|h| h.act)
    }

    pub fn render(&mut self, cfg: &Config, text: Option<&mut Text>) {
        let sz = self.window.inner_size();
        let (w, h) = (sz.width.max(1), sz.height.max(1));
        if self.surface.resize(NonZeroU32::new(w).unwrap(), NonZeroU32::new(h).unwrap()).is_err() {
            return;
        }
        let Ok(mut buf) = self.surface.buffer_mut() else { return };
        let mut c = Canvas { buf: &mut buf, w: w as usize, h: h as usize };
        let sf = self.window.scale_factor() as f32;
        let mut hits = Vec::new();
        // hover fades: 250 ms in and out, linear; the step is capped so an idle spell
        // before the first frame does not count
        let step = (self.hover_at.elapsed().as_secs_f32().min(0.05) / 0.25).min(1.0);
        self.hover_at = std::time::Instant::now();
        if let Some(h) = self.hover {
            if !self.hover_fx.iter().any(|(k, _)| *k == h) {
                self.hover_fx.push((h, 0.0));
            }
        }
        let hov = self.hover;
        for (k, a) in &mut self.hover_fx {
            let to = if Some(*k) == hov { 1.0 } else { 0.0 };
            *a = if (*a - to).abs() <= step { to } else { *a + step * (to - *a).signum() };
        }
        self.hover_fx.retain(|(k, a)| *a > 0.0 || Some(*k) == hov);
        let moving = self.hover_fx.iter().any(|(k, a)| *a != if Some(*k) == hov { 1.0 } else { 0.0 });
        let fx = self.hover_fx.clone();
        let upd_t = self.upd_at.elapsed().as_secs_f32();
        let upd_mix = (upd_t / UPD_FADE).min(1.0);
        // the throbber turns, and a fade runs, only on the General page
        let moving = moving || (self.tab == 0 && (upd_mix < 1.0 || self.upd == Upd::Checking));
        self.preset_fit = drawing::preset_fit(w as f32, h as f32, sf);
        let st = DrawState {
            tab: self.tab,
            fx: &fx,
            capturing: self.capturing,
            renaming: self.renaming,
            ab_on: self.ab_on,
            ab_held: self.ab_held,
            ab_tips: &self.ab_tips,
            ab_caption: &self.ab_caption,
            cursor: self.cursor,
            del_confirm: self.del_confirm,
            snapshot: &self.snapshot,
            ab_tip: std::cell::Cell::new(None),
            rename_fresh: self.rename_fresh,
            preset_first: self.preset_first,
            preset_fit: self.preset_fit,
            num_edit: self.num_edit.as_ref().map(|(f, s)| (*f, s.as_str())),
            scroll: self.scroll,
            upd: (&self.upd, &self.upd_prev, upd_mix, upd_t),
        };
        let mut text = text;
        self.scroll_max = draw(&mut c, text.as_deref_mut(), cfg, &st, sf, &mut hits);
        self.scroll = self.scroll.min(self.scroll_max);
        if self.drop.as_ref().and_then(|d| d.closing).is_some_and(|t| t.elapsed().as_secs_f32() >= 0.125) {
            self.drop = None;
        }
        if let (Some(d), Some(t)) = (self.drop.as_mut(), text.as_deref_mut()) {
            // the list and its tooltips, mixed with what they cover at the list's fade
            let a = match d.closing {
                Some(at) => 1.0 - at.elapsed().as_secs_f32() / 0.125,
                None => d.opened_at.elapsed().as_secs_f32() / 0.125,
            }
            .clamp(0.0, 1.0);
            let under = (a < 1.0).then(|| c.buf.to_vec());
            let moving = dropdown(&mut c, t, cfg, d, sf, self.cursor);
            if let Some(under) = under {
                let m = (a * 255.0) as u32;
                for (p, u0) in c.buf.iter_mut().zip(under) {
                    if *p != u0 {
                        *p = crate::render::mix(u0, *p, m);
                    }
                }
            }
            if moving || a < 1.0 || d.closing.is_some() {
                self.window.request_redraw();
            }
        }

        if let (Some(card), Some(t)) = (&self.card, text) {
            let (title, body, buttons) = card.content();
            let at = *self.card_at.get_or_insert_with(std::time::Instant::now);
            let a = (at.elapsed().as_secs_f32() / 0.25).min(1.0);
            if a < 1.0 {
                self.window.request_redraw();
            }
            self.card_hits = crate::ui::modal_card(&mut c, t, sf, &title, &body, None, &buttons, self.card_hover, a);
        } else if self.card.is_none() {
            self.card_at = None;
        }
        if self.mica {
            drawing::see_through(&mut c, sf);
        }
        self.hits = hits;
        if moving {
            self.window.request_redraw();
        }
        let _ = buf.present();
    }
}


impl Drop {
    /// The cursor is in the scroll bar's grab area.
    pub fn on_bar(&self, x: f32, y: f32) -> bool {
        self.bar.is_some_and(|(x0, x1, tt, th, _, _)| x >= x0 && x < x1 && y >= tt && y < tt + th)
    }
    /// Scroll so the handle's top is at `top`; `n` options.
    pub fn drag_to(&mut self, top: f32, n: usize) {
        if let Some((_, _, tt, th, _, bh)) = self.bar {
            let room = (th - bh).max(1.0);
            let max = n.saturating_sub(self.fit);
            self.first = (((top - tt) / room).clamp(0.0, 1.0) * max as f32).round() as usize;
        }
    }
    /// Hover option `h`: the old tooltip fades out as the new one fades in.
    pub fn set_hover(&mut self, h: Option<usize>) {
        if h != self.hover {
            self.old = self.hover;
            self.hover = h;
            self.hover_at = std::time::Instant::now();
        }
    }
}

#[cfg(test)]
mod colour_tests {
    use super::*;

    /// Every grey and a spread of colours survive hex to HSB and back.
    #[test]
    fn hsb_round_trips() {
        for c in [0x202020, 0x000000, 0xFFFFFF, 0x1B3A5C, 0x2B5797, 0x7A1F3D, 0x8A4B08, 0xFF4040] {
            let (h, s, v) = to_hsb(c);
            assert_eq!(from_hsb(h, s, v), c, "{c:06X}");
        }
    }

    /// The hex field takes six digits, with or without '#'; anything else waits.
    #[test]
    fn hex_field_parses() {
        assert_eq!(NumF::Hex.parse("#1b3a5c"), Some(0x1B3A5C));
        assert_eq!(NumF::Hex.parse("1B3A5C"), Some(0x1B3A5C));
        assert_eq!(NumF::Hex.parse("#1B3A"), None);
        let mut c = Config::default();
        NumF::Hex.set(&mut c, 0x2B5797);
        assert_eq!(NumF::Hex.show(&c), "#2B5797");
        NumF::Bri.set(&mut c, 100);
        assert_eq!(to_hsb(c.bg_color).2.round(), 100.0);
    }
}

//! Bottom control bar: spans the window width (BAR_GAP padding on each side).
//! Row 1: page slider across the whole bar. Row 2: the icons, centred.
//! Drawn as frosted glass: the image under the bar is blurred, then tinted.
//! All sizes are design px on the 4 px grid.

use super::*;

/// The icon row, laid out from `row()`: buttons 32 px apart, a separator 24 px after a
/// button and 24 px before the next. open, select image, menu | EXIF, full screen, view,
/// edit, copy to | zoom in, zoom out | rotate L, rotate R, flip H, flip V | lock |
/// prev, [reading order, archives only], next.
const STEP: f32 = 32.0;
const SEP_GAP: f32 = 24.0;

/// Button centres and separator positions (design px from the row's left edge), and the row width.
fn layout(s: &State) -> (Vec<(&'static str, f32, Icon, &'static str)>, Vec<f32>, f32) {
    let mut x = 16.0;
    let mut first = true;
    let (mut buttons, mut seps) = (Vec::new(), Vec::new());
    for (id, icon, tip) in row(s) {
        if id.is_empty() {
            seps.push(x + SEP_GAP);
            x += 2.0 * SEP_GAP - STEP;
            continue;
        }
        if !first {
            x += STEP;
        }
        first = false;
        buttons.push((id, x, icon, tip));
    }
    (buttons, seps, x + 16.0)
}

/// Tooltip: 12 px text, 8 px side padding, 24 px tall, radius 8, 8 px above the hover plate.
const TIP_H: f32 = 24.0;
const TIP_PAD: f32 = 8.0;
const TIP_GAP: f32 = 8.0;
/// Shortcut text in a tooltip: fainter than the label's #F0F0F0.
const TIP_KEY: u32 = 0x9A9A9A;

/// Keyboard shortcut shown after a button's tooltip, as the menu labels it; "" for none.
fn tip_key(id: &str) -> &'static str {
    match id {
        "bar_open" => "Ctrl+O",
        "bar_grid" => "Enter",
        "tb_exif" => "Tab",
        "tb_full" => "F11",
        "bar_zin" => "+",
        "bar_zout" => "-",
        "bar_rotl" => "Alt+Left",
        "bar_rotr" => "Alt+Right",
        "bar_fliph" => "Ctrl+Shift+M",
        "bar_flipv" => "Ctrl+Shift+F",
        "bar_lock" => "~",
        "bar_prev" => "Left",
        "bar_next" => "Right",
        _ => "",
    }
}

/// Every item of the row in order: id, icon, tooltip; an empty id is a separator.
fn row(s: &State) -> Vec<(&'static str, Icon, &'static str)> {
    let sep = ("", Icon::Close, "");
    let mut v = vec![
        ("bar_open", Icon::Eject, "Open File"),
        ("bar_grid", Icon::LayoutGrid, "Select Image"),
        ("bar_menu", Icon::Menu, "Menu"),
        sep,
        ("tb_exif", Icon::Camera, "File and EXIF Info"),
        ("tb_full", Icon::ArrowsMaximize, "Full Screen"),
        ("tb_view", Icon::Eye, "View"),
        ("tb_edit", Icon::Pencil, "Edit"),
        ("tb_copyto", Icon::Copy, "Copy to"),
        sep,
        ("bar_zin", Icon::Plus, "Zoom In"),
        ("bar_zout", Icon::Minus, "Zoom Out"),
        sep,
        ("bar_rotl", Icon::RotateLeft, "Rotate Left"),
        ("bar_rotr", Icon::RotateRight, "Rotate Right"),
        ("bar_fliph", Icon::FlipH, "Flip Horizontal"),
        ("bar_flipv", Icon::FlipV, "Flip Vertical"),
        sep,
        ("bar_lock", if s.lock_bottom { Icon::Lock } else { Icon::LockOpen }, if s.lock_bottom { "Unlock the Bar" } else { "Keep the Bar Visible" }),
        sep,
        ("bar_prev", Icon::ChevronLeft, if s.rtl { "Next Image" } else { "Previous Image" }),
    ];
    if s.archive {
        v.push(("bar_rtl", Icon::TextRtl, if s.rtl { "Left-to-Right Order" } else { "Right-to-Left Order" }));
    }
    v.push(("bar_next", Icon::ChevronRight, if s.rtl { "Previous Image" } else { "Next Image" }));
    v
}
/// Row centre below the bar top: 16 inset + 12 slider + 16 gap + 12 (half the 24 px row).
const ROW_Y: f32 = 56.0;
/// Hover plate behind an icon, and its corner radius.
const PLATE: f32 = 32.0;
const PLATE_R: f32 = 8.0;
/// Bar corner radius.
pub const BAR_RADIUS: f32 = 8.0;
/// Tint of the bar over its glass: a dark, slightly green grey at 66%, the user's choice (the
/// pills keep 0x101010 at GLASS_BAR_A).
const BAR_TINT_RGB: u32 = 0x0C120C;
const BAR_TINT: f32 = 0.66;

/// The bar as a lens on the GPU (see `lens` in gpu.rs): the width of its curved edge and how
/// far that bends the image, design px, and how far the colours part (a share of the bend).
const LENS_EDGE: f32 = 16.0;
const LENS_BEND: f32 = 32.0;
const LENS_SPLIT: f32 = 0.25;

/// The lens for a `w` x `h` window. Test hook: ARKIMAGE_BAR_LENS=0 leaves the frost alone.
pub fn lens(w: f32, h: f32, sf: f32) -> Option<[f32; 8]> {
    static OFF: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("ARKIMAGE_BAR_LENS").as_deref() == Ok("0"));
    let (x, y, bw, bh) = bar_rect(w, h, sf);
    (!*OFF).then(|| [x, y, bw, bh, (BAR_RADIUS * sf).min(bh / 2.0), LENS_EDGE * sf, LENS_BEND * sf, LENS_SPLIT])
}
/// Icon size.
pub const ICON_PX: f32 = 20.0;

use crate::icons::{self, Icon};

/// "0.25", "0.5", "1", "1.75": a playback speed without trailing zeros.
pub fn fmt_speed(v: f32) -> String {
    let s = format!("{v:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub(super) fn draw_bottom(c: &mut Canvas, mut t: Option<&mut Text>, s: &State, hits: &mut Vec<Hit>) {
    let sf = s.sf;
    let (bx, by, bw, bh) = bar_rect(c.w as f32, c.h as f32, sf);
    let r = (BAR_RADIUS * sf).min(bh / 2.0);

    // frosted glass: blur and a dark tint, no outline
    c.blur_rrect(bx, by, bw, bh, r, (GLASS_BLUR * sf).round() as usize, crate::render::BLUR_BAR);
    c.fill_rrect(bx, by, bw, bh, r, BAR_TINT_RGB, BAR_TINT);
    hits.push(Hit { x0: bx, y0: by, x1: bx + bw, y1: by + bh, id: "bar" });

    // slider across the bar
    let (sx, sy, sw, sh) = slider_rect(c.w as f32, c.h as f32, sf);
    // progress bar: a faint track, filled up to the position; no handle.
    // The fill brightens with the slider's hover fade.
    // drawn 8 px tall, centred in the 12 px layout slot; the grab area keeps the slot + 8 px
    let vh = (8.0 * sf).round();
    let vy = sy + ((sh - vh) / 2.0).round();
    c.fill_rrect(sx, vy, sw, vh, vh / 2.0, 0xFFFFFF, 0.14);
    // right to left the pages are reversed, so page 1 sits at the right end and the
    // fill grows leftwards as reading advances (index falling)
    let frac = if s.len <= 1 { 1.0 } else if s.rtl { (s.len - s.index) as f32 / s.len as f32 } else { (s.index + 1) as f32 / s.len as f32 };
    let fw = (frac * sw).max(vh);
    // 40% at rest, 56% under the cursor (was 62 / 82: too bright)
    let a = 0.40 + 0.16 * s.hover_amt("bar_slider");
    // right-to-left reading fills from the right end
    let fx = if s.rtl { sx + sw - fw } else { sx };
    c.fill_rrect(fx, vy, fw, vh, vh / 2.0, 0xFFFFFF, a);
    hits.push(Hit { x0: sx - 8.0 * sf, y0: sy - 8.0 * sf, x1: sx + sw + 8.0 * sf, y1: sy + sh + 8.0 * sf, id: "bar_slider" });

    // animation scrub row (drawn on its own too: see draw_anim_row)
    if let Some(t) = t.as_deref_mut() {
        let band = draw_anim_row(c, t, s, hits, c.h as f32, 0.0);
        super::ANIM_BAND.with(|b| b.set(band));
    }

    // icon row, centred; Tabler icons, 20 px
    let (buttons, seps, row_w) = layout(s);
    let ox = (bx + bw / 2.0 - row_w * sf / 2.0).round();
    let at = |d: f32| ox + d * sf;
    let cy = (by + ROW_Y * sf).round();
    let isz = ICON_PX * sf;
    // hover fades in and out over 250 ms: a light plate behind the icon, and a brighter icon
    let col_for = |id: &str| mix(ICON, 0xFFFFFF, (s.hover_amt(id) * 255.0) as u32);
    let mut button = |c: &mut Canvas, id: &'static str, x: f32, icon: Icon, col: u32| {
        let a = s.hover_amt(id);
        let p = PLATE * sf;
        if a > 0.0 {
            c.fill_rrect(x - p / 2.0, cy - p / 2.0, p, p, PLATE_R * sf, 0xFFFFFF, 0.12 * a);
        }
        icons::draw(c, icon, x, cy, isz, col);
        hits.push(Hit { x0: x - p / 2.0, y0: cy - p / 2.0, x1: x + p / 2.0, y1: cy + p / 2.0, id });
    };
    for &sep in &seps {
        c.rect_alpha(at(sep) as i32, (cy - 8.0 * sf) as i32, sf.max(1.0) as i32, (16.0 * sf) as i32, 0xFFFFFF, 60);
    }
    // lock: closed and blue while the bar is locked, open otherwise; EXIF blue while its
    // panel shows
    let blue = |id: &str| mix(BLUE, 0xFFFFFF, (s.hover_amt(id) * 96.0) as u32);
    for &(id, off, icon, _) in &buttons {
        let col = match id {
            "bar_lock" if s.lock_bottom => blue(id),
            "tb_exif" if s.info_on => blue(id),
            "bar_fliph" if s.flip_h => blue(id),
            "bar_flipv" if s.flip_v => blue(id),
            "bar_rtl" if s.rtl => blue(id),
            _ => col_for(id),
        };
        button(c, id, at(off), icon, col);
    }
    // tooltips over the hovered buttons, 8 px above the plate, inside the window
    let Some(t) = t else { return };
    // chips on the icon row, styled as the scrub row's pills: the file type at the
    // slider's left end, the image number ("593/5,492", as the scrub pill) at its right
    // end; each is left out when it would come within 16 px of the icons
    let prev = t.face(crate::text::Face::Mono);
    {
        let ph = (PILL_H * sf).round();
        let pad = PILL_PAD * sf;
        let px = 12.0 * sf;
        let py = (cy - ph / 2.0).round();
        let clear = 16.0 * sf;
        let (row0, row1) = (ox - PLATE * sf / 2.0, ox + row_w * sf + PLATE * sf / 2.0);
        // the bar under them is already frosted, so only the tint: a second blur is a
        // rectangle, and its corners showed past the rounded ends where the image ends
        let chip = |c: &mut Canvas, t: &mut Text, x: f32, w: f32, label: &str| {
            c.fill_rrect(x, py, w, ph, ph / 2.0, 0x101010, GLASS_BAR_A as f32 / 255.0);
            text_mid(c, t, x + pad, cy, label, px, ICON);
        };
        if !s.anim_fmt.is_empty() {
            let w = (t.width(s.anim_fmt, px) + 2.0 * pad).round();
            if sx + w + clear <= row0 {
                chip(c, t, sx, w, s.anim_fmt);
            }
        }
        if s.len > 0 {
            let page = if s.rtl { s.len - s.index } else { s.index + 1 };
            let label = page_label(page, s.len);
            let w = (t.width(&label, px) + 2.0 * pad).round();
            let x = sx + sw - w;
            if x - clear >= row1 {
                chip(c, t, x, w, &label);
            }
        }
    }
    t.face(crate::text::Face::Medium);
    for &(id, _, _, tip) in &buttons {
        let a = s.tip_amt(id);
        if a <= 0.0 {
            continue;
        }
        let px = 12.0 * sf;
        // the shortcut follows the label in brackets, one space on, in a fainter grey
        let key = tip_key(id);
        let key = if key.is_empty() { String::new() } else { format!(" ({})", crate::app::key_names(key)) };
        let tw = t.width(tip, px);
        let w = (tw + t.width(&key, px) + 2.0 * TIP_PAD * sf).round();
        let h = (TIP_H * sf).round();
        let (x, y) = crate::ui::tip_spot(s.cursor.0, s.cursor.1, w, h, c.w as f32, c.h as f32, sf);
        c.fill_rrect(x, y, w, h, 8.0 * sf, 0x101010, 0.92 * a);
        let lh = t.line_height(px);
        let col = mix(0x101010, 0xF0F0F0, (a * 255.0) as u32);
        let ty = (y + (h - lh) / 2.0).round();
        let tx = (x + TIP_PAD * sf).round();
        t.draw(c, tx, ty, tip, px, col);
        if !key.is_empty() {
            let kcol = mix(0x101010, TIP_KEY, (a * 255.0) as u32);
            t.draw(c, tx + tw, ty, &key, px, kcol);
        }
    }
    // page-number pill while the page track is dragged: 8 px above the cursor's hotspot;
    // at the left end its left edge is 8 px right of the cursor, at the centre it is
    // centred over the cursor, at the right end its right edge is 8 px left of it
    if let Some((px0, py0, f)) = s.page_drag {
        t.face(crate::text::Face::Mono);
        // the reading page: right to left the list is reversed
        let page = if s.rtl { s.len - s.index } else { s.index + 1 };
        let label = page_label(page, s.len);
        let px = 12.0 * sf;
        let w = (t.width(&label, px) + 2.0 * TIP_PAD * sf).round();
        let h = (TIP_H * sf).round();
        let g = TIP_GAP * sf;
        let x = (px0 + g - f * (w + 2.0 * g)).round().clamp(0.0, (c.w as f32 - w).max(0.0));
        let y = (py0 - g - h).round().max(0.0);
        c.fill_rrect(x, y, w, h, 8.0 * sf, 0x101010, 0.92);
        let lh = t.line_height(px);
        t.draw(c, (x + TIP_PAD * sf).round(), (y + (h - lh) / 2.0).round(), &label, px, 0xF0F0F0);
    }
    t.face(prev);
}

/// "593/5,492": the 1-based page and the count, with thousands separators.
pub fn page_label(i: usize, n: usize) -> String {
    format!("{}/{}", thousands(i), thousands(n))
}

fn thousands(v: usize) -> String {
    let s = v.to_string();
    let mut out = String::new();
    for (k, ch) in s.chars().enumerate() {
        if k > 0 && (s.len() - k) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The animation scrub row: format pill, frame counter | track | speed dropdown. Laid out
/// for a window `full_h` tall; drawn `y_off` px higher, so a canvas holding only the row's
/// band (y_off = its first row) gets the same pixels as the full frame. Returns the band,
/// rows y0..y1 of the full frame. Every animation frame redraws only this band.
pub fn draw_anim_row(c: &mut Canvas, t: &mut Text, s: &State, hits: &mut Vec<Hit>, full_h: f32, y_off: f32) -> Option<(usize, usize)> {
    let sf = s.sf;
    let (bx, _, bw, _) = bar_rect(c.w as f32, full_h, sf);
    let Some((f, n)) = s.anim else { return None };
    let ph = (PILL_H * sf).round();
    let pad = PILL_PAD * sf;
    let px = 12.0 * sf;
    let isz = 16.0 * sf;
    // frame counter: current frame zero-padded to the digits of the count, "001/300"
    let digits = n.to_string().len();
    let counter = format!("{:0digits$}/{n}", f + 1);
    let speed = format!("{}\u{d7} {}FPS", fmt_speed(s.anim_speed), s.anim_fps);
    // the format and the counter are set in Geist Mono; the speed in Geist Medium
    let prev = t.face(crate::text::Face::Mono);
    let fmt_w = t.width(s.anim_fmt, px);
    let cnt_w = t.width(&counter, px);
    t.face(crate::text::Face::Medium);
    let spd_w = t.width(&speed, px);
    // pill widths: text + padding; the dropdown adds a 4 px gap and a 16 px chevron
    let lw = (fmt_w + 2.0 * pad).round();
    let cw = (cnt_w + 2.0 * pad).round();
    let dw = (spd_w + 4.0 * sf + isz + 2.0 * pad).round();
    let space = (PILL_SPACE * sf).round();
    let (tx, ty, tw, th) = anim_track(c.w as f32, full_h, sf, lw + space + cw, dw);
    // drawing is y_off higher than the layout (a band of rows on its own canvas)
    let ty = ty - y_off;
    let py = ty + ((th - ph) / 2.0).round();
    let mid = py + ph / 2.0;
    // frosted glass, as the bar: blur, then a dark tint; the dropdown lightens on hover
    let pill = |c: &mut Canvas, x: f32, w: f32, hover: f32| {
        c.blur_rrect(x, py, w, ph, ph / 2.0, (GLASS_BLUR * sf).round() as usize, crate::render::BLUR_BAR);
        c.fill_rrect(x, py, w, ph, ph / 2.0, 0x101010, GLASS_BAR_A as f32 / 255.0);
        if hover > 0.0 {
            c.fill_rrect(x, py, w, ph, ph / 2.0, 0xFFFFFF, 0.12 * hover);
        }
    };
    // format pill and frame counter from the bar's left edge
    let lx = bx;
    pill(c, lx, lw, 0.0);
    t.face(crate::text::Face::Mono);
    text_mid(c, t, lx + pad, mid, s.anim_fmt, px, ICON);
    let cx = lx + lw + space;
    pill(c, cx, cw, 0.0);
    text_mid(c, t, cx + pad, mid, &counter, px, ICON);
    // speed dropdown, ending on the bar's right edge
    let dx = bx + bw - dw;
    let ha = s.hover_amt("anim_speed");
    pill(c, dx, dw, ha);
    let col = mix(ICON, 0xFFFFFF, (ha * 255.0) as u32);
    t.face(crate::text::Face::Medium);
    text_mid(c, t, dx + pad, mid, &speed, px, col);
    icons::draw(c, Icon::ChevronDown, dx + dw - pad - isz / 2.0, mid, isz, col);
    hits.push(Hit { x0: dx, y0: py + y_off, x1: dx + dw, y1: py + ph + y_off, id: "anim_speed" });
    t.face(prev);
    // the track: 4 px tall, centred in the row; the grab area is the row + 8 px
    let vh = (4.0 * sf).round();
    let vy = ty + ((th - vh) / 2.0).round();
    c.fill_rrect(tx, vy, tw, vh, vh / 2.0, 0xFFFFFF, 0.14);
    let frac = (f + 1) as f32 / n.max(1) as f32;
    let a = 0.40 + 0.16 * s.hover_amt("anim_slider");
    c.fill_rrect(tx, vy, (frac * tw).max(vh), vh, vh / 2.0, 0xFFFFFF, a);
    hits.push(Hit { x0: tx - 8.0 * sf, y0: ty + y_off - 8.0 * sf, x1: tx + tw + 8.0 * sf, y1: ty + y_off + th + 8.0 * sf, id: "anim_slider" });
    let y0 = (ty + y_off).max(0.0) as usize;
    Some((y0, (ty + y_off + th).ceil() as usize))
}

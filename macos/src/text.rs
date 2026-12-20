//! Text drawing. The interface fonts are bundled: Geist for body
//! text, Figtree for titles, Geist Mono for numbers. System fonts load on the first glyph
//! the bundled fonts lack; on macOS and Windows the system's text engine draws those
//! (coretext.rs, dwrite.rs).

use std::collections::HashMap;

use fontdue::{Font, FontSettings, Metrics};

use crate::render::{mix, Canvas};

#[cfg(target_os = "macos")]
use crate::coretext as engine;
#[cfg(windows)]
use crate::dwrite as engine;

/// A bundled typeface and weight.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Face {
    /// Geist 400: body text, values.
    Regular = 0,
    /// Geist 500: card titles, buttons, labels.
    Medium = 1,
    /// Figtree 600: titles and headings.
    Title = 2,
    /// Geist Mono 400: numbers, sizes, dates.
    Mono = 3,
}

const BUNDLED: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/Figtree-SemiBold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
];

#[cfg(windows)]
const FALLBACK: &[&str] = &[
    "C:\\Windows\\Fonts\\segoeui.ttf",
    "C:\\Windows\\Fonts\\malgun.ttf",
    "C:\\Windows\\Fonts\\msyh.ttc",
    "C:\\Windows\\Fonts\\YuGothM.ttc",
    "C:\\Windows\\Fonts\\seguisym.ttf",
];
#[cfg(not(windows))]
const FALLBACK: &[&str] = &[
    "/System/Library/Fonts/Helvetica.ttc",
    "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
];

fn load(path: &str) -> Option<Font> {
    let bytes = std::fs::read(path).ok()?;
    Font::from_bytes(bytes, FontSettings::default()).ok()
}

/// Take the last whole letter off, with its marks: a vowel sign or an emoji's skin tone
/// stayed alone before a shortened name's "…".
pub fn pop_letter(s: &mut String) {
    use unicode_segmentation::UnicodeSegmentation;
    if let Some((i, _)) = s.grapheme_indices(true).next_back() {
        s.truncate(i);
    }
}

pub struct Text {
    /// The four bundled faces (indexed by Face), then system fallbacks once needed.
    fonts: Vec<Font>,
    fallback_loaded: bool,
    /// The face draw() and width() use; set with face().
    cur: Face,
    cache: HashMap<(Face, char, u32), (Metrics, Vec<u8>)>,
    /// The bundled faces for the system's text engine, and the runs it has measured and drawn.
    #[cfg(any(windows, target_os = "macos"))]
    sys: System,
}

#[cfg(any(windows, target_os = "macos"))]
#[derive(Default)]
struct System {
    bases: HashMap<Face, Option<engine::Base>>,
    measured: HashMap<(Face, u32, String), std::sync::Arc<engine::Measure>>,
    drawn: HashMap<(Face, u32, u32, String), std::sync::Arc<engine::Picture>>,
}

/// Runs kept: enough for a full Select Image page and its titles.
#[cfg(any(windows, target_os = "macos"))]
const RUNS: usize = 1024;

/// A mark that joins the character before it, or a joiner between two.
fn joins(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x200C..=0x200F | 0x20D0..=0x20FF | 0x302A..=0x302F | 0x3099..=0x309A | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F)
}

impl Text {
    pub fn load() -> Option<Self> {
        let fonts: Option<Vec<Font>> = BUNDLED.iter().map(|b| Font::from_bytes(*b, FontSettings::default()).ok()).collect();
        Some(Self { fonts: fonts?, fallback_loaded: false, cur: Face::Regular, cache: HashMap::new(), #[cfg(any(windows, target_os = "macos"))] sys: System::default() })
    }

    /// Choose the face for the following draw() and width() calls; returns the previous one.
    pub fn face(&mut self, f: Face) -> Face {
        std::mem::replace(&mut self.cur, f)
    }

    fn font_for(&mut self, face: Face, ch: char) -> usize {
        let fi = face as usize;
        if self.fonts[fi].lookup_glyph_index(ch) != 0 {
            return fi;
        }
        let from = BUNDLED.len();
        if !self.fallback_loaded {
            self.fallback_loaded = true;
            self.fonts.extend(FALLBACK.iter().filter_map(|p| load(p)));
        }
        (from..self.fonts.len()).find(|&i| self.fonts[i].lookup_glyph_index(ch) != 0).unwrap_or(fi)
    }

    fn glyph(&mut self, ch: char, px: f32) -> &(Metrics, Vec<u8>) {
        let key = (self.cur, ch, (px * 10.0) as u32);
        if !self.cache.contains_key(&key) {
            let fi = self.font_for(self.cur, ch);
            let g = self.fonts[fi].rasterize(ch, px);
            self.cache.insert(key, g);
        }
        &self.cache[&key]
    }

    pub fn line_height(&self, px: f32) -> f32 {
        self.fonts[self.cur as usize].horizontal_line_metrics(px).map(|m| m.new_line_size).unwrap_or(px * 1.3)
    }

    pub fn ascent(&self, px: f32) -> f32 {
        self.fonts[self.cur as usize].horizontal_line_metrics(px).map(|m| m.ascent).unwrap_or(px)
    }

    /// Cap height of the current face at `px`: the top of a rendered "H" above its baseline.
    /// Measured per face and size, never a fixed ratio.
    pub fn cap_height(&mut self, px: f32) -> f32 {
        let m = self.glyph('H', px).0;
        m.height as f32 + m.ymin as f32
    }

    /// `s` cut into runs: true for one the system's text engine draws. A run goes from the
    /// first character the face lacks to the last, over the spaces and signs between them
    /// (Arabic and Hebrew words need their whole line for their order).
    #[cfg(any(windows, target_os = "macos"))]
    fn runs<'a>(&self, s: &'a str) -> Vec<(bool, &'a str)> {
        let font = &self.fonts[self.cur as usize];
        let foreign = |c: char| joins(c) || (!c.is_control() && font.lookup_glyph_index(c) == 0);
        if !s.chars().any(foreign) {
            return vec![(false, s)];
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut prev = 0;
        let mut letters = true;
        for (i, c) in s.char_indices() {
            let end = i + c.len_utf8();
            if foreign(c) {
                // a mark takes the letter it sits on along
                let from = if joins(c) { prev } else { i };
                match spans.last_mut() {
                    Some(l) if from <= l.1 || !letters => l.1 = end,
                    _ => spans.push((from, end)),
                }
                letters = false;
            } else if c.is_alphabetic() {
                letters = true;
            }
            prev = i;
        }
        let mut out = Vec::new();
        let mut at = 0;
        for (a, b) in spans {
            if at < a {
                out.push((false, &s[at..a]));
            }
            out.push((true, &s[a..b]));
            at = b;
        }
        if at < s.len() {
            out.push((false, &s[at..]));
        }
        out
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn base(&mut self) -> Option<&engine::Base> {
        let f = self.cur;
        self.sys.bases.entry(f).or_insert_with(|| engine::Base::new(BUNDLED[f as usize])).as_ref()
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn measure(&mut self, s: &str, px: f32) -> Option<std::sync::Arc<engine::Measure>> {
        let key = (self.cur, (px * 10.0) as u32, s.to_string());
        if let Some(m) = self.sys.measured.get(&key) {
            return Some(m.clone());
        }
        let m = std::sync::Arc::new(engine::measure(self.base()?, s, px)?);
        if self.sys.measured.len() >= RUNS * 4 {
            self.sys.measured.clear();
        }
        self.sys.measured.insert(key, m.clone());
        Some(m)
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn picture(&mut self, s: &str, px: f32, color: u32) -> Option<std::sync::Arc<engine::Picture>> {
        let key = (self.cur, (px * 10.0) as u32, color, s.to_string());
        if let Some(p) = self.sys.drawn.get(&key) {
            return Some(p.clone());
        }
        let p = std::sync::Arc::new(engine::picture(self.base()?, s, px, color)?);
        if self.sys.drawn.len() >= RUNS {
            self.sys.drawn.clear();
        }
        self.sys.drawn.insert(key, p.clone());
        Some(p)
    }

    fn plain_width(&mut self, s: &str, px: f32) -> f32 {
        s.chars().map(|c| self.glyph(c, px).0.advance_width).sum()
    }

    pub fn width(&mut self, s: &str, px: f32) -> f32 {
        #[cfg(any(windows, target_os = "macos"))]
        {
            let mut w = 0.0;
            for (sys, r) in self.runs(s) {
                w += match sys.then(|| self.measure(r, px)).flatten() {
                    Some(m) => m.width,
                    None => self.plain_width(r, px),
                };
            }
            w
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        self.plain_width(s, px)
    }

    /// Where the caret goes before each character of `s` and after the last, from its left
    /// edge. Right-to-left text counts down.
    pub fn edges(&mut self, s: &str, px: f32) -> Vec<f32> {
        let mut out = vec![0.0f32];
        let mut x = 0.0;
        #[cfg(any(windows, target_os = "macos"))]
        let runs = self.runs(s);
        #[cfg(not(any(windows, target_os = "macos")))]
        let runs = vec![(false, s)];
        for (_sys, r) in runs {
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(m) = _sys.then(|| self.measure(r, px)).flatten() {
                // right to left: the place before its first character is its right side
                if let Some(l) = out.last_mut().filter(|_| m.edges[0] > 0.0) {
                    *l = x + m.edges[0];
                }
                out.extend(m.edges[1..].iter().map(|e| x + e));
                x += m.width;
                continue;
            }
            for c in r.chars() {
                x += self.glyph(c, px).0.advance_width;
                out.push(x);
            }
        }
        out
    }

    /// Draw `s` with its baseline at `base`.
    pub fn draw_base(&mut self, c: &mut Canvas, x: f32, base: f32, s: &str, px: f32, color: u32) {
        #[cfg(any(windows, target_os = "macos"))]
        {
            let mut pen = x;
            for (sys, r) in self.runs(s) {
                let run = if sys { self.measure(r, px).zip(self.picture(r, px, color)) } else { None };
                let Some((m, p)) = run else {
                    self.draw_plain(c, pen, base, r, px, color);
                    pen += self.plain_width(r, px);
                    continue;
                };
                let (gx, gy) = (pen.round() as i32 + p.left, base.round() as i32 - p.top);
                for row in 0..p.h {
                    let yy = gy + row as i32;
                    if yy < 0 || yy >= c.h as i32 {
                        continue;
                    }
                    for col in 0..p.w {
                        let v = p.px[row * p.w + col];
                        let xx = gx + col as i32;
                        if v >> 24 == 0 || xx < 0 || xx >= c.w as i32 {
                            continue;
                        }
                        let i = yy as usize * c.w + xx as usize;
                        c.buf[i] = mix(c.buf[i], v & 0xFF_FFFF, v >> 24);
                    }
                }
                pen += m.width;
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        self.draw_plain(c, x, base, s, px, color);
    }

    /// One glyph a character, from the bundled fonts and the fallbacks.
    fn draw_plain(&mut self, c: &mut Canvas, x: f32, base: f32, s: &str, px: f32, color: u32) {
        let base = base.round() as i32;
        let mut pen = x;
        for ch in s.chars() {
            let (m, bmp) = self.glyph(ch, px);
            let m = *m;
            let gx = pen.round() as i32 + m.xmin;
            let gy = base - m.height as i32 - m.ymin;
            for row in 0..m.height {
                let yy = gy + row as i32;
                if yy < 0 || yy >= c.h as i32 {
                    continue;
                }
                for col in 0..m.width {
                    let a = bmp[row * m.width + col] as u32;
                    let xx = gx + col as i32;
                    if a == 0 || xx < 0 || xx >= c.w as i32 {
                        continue;
                    }
                    let i = yy as usize * c.w + xx as usize;
                    c.buf[i] = mix(c.buf[i], color, a);
                }
            }
            pen += m.advance_width;
        }
    }

    pub fn draw(&mut self, c: &mut Canvas, x: f32, y_top: f32, s: &str, px: f32, color: u32) {
        let base = y_top + self.ascent(px);
        self.draw_base(c, x, base, s, px, color);
    }

    /// A dark box with lines of white text; returns its size.
    pub fn panel(&mut self, c: &mut Canvas, x: f32, y: f32, lines: &[String], px: f32) -> (f32, f32) {
        let (w, h) = self.panel_size(lines, px);
        let lh = self.line_height(px);
        let pad = (px * 0.6).round();
        c.rect_alpha(x as i32, y as i32, w as i32, h as i32, 0x000000, 175);
        for (i, l) in lines.iter().enumerate() {
            self.draw(c, x + pad, y + pad + lh * i as f32, l, px, 0xF0F0F0);
        }
        (w, h)
    }

    pub fn panel_size(&mut self, lines: &[String], px: f32) -> (f32, f32) {
        let lh = self.line_height(px);
        let pad = (px * 0.6).round();
        let w = lines.iter().map(|l| self.width(l, px)).fold(0.0, f32::max) + pad * 2.0;
        (w.ceil(), (lh * lines.len() as f32 + pad * 2.0).ceil())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortening_takes_whole_letters() {
        let mut s = "আমি".to_string();
        pop_letter(&mut s);
        assert_eq!(s, "আ");
        let mut s = "ok👍🏽".to_string();
        pop_letter(&mut s);
        assert_eq!(s, "ok");
        pop_letter(&mut s);
        pop_letter(&mut s);
        pop_letter(&mut s);
        assert_eq!(s, "");
    }

    /// The system's picture of a run: ink inside its place, marks joined, emoji in colour.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_systems_pictures() {
        let mut t = Text::load().unwrap();
        // (pixels changed, pixels with colour, columns with ink) on black, white text
        let mut ink = |s: &str, px: f32| {
            let (w, h) = (600usize, 100usize);
            let mut buf = vec![0u32; w * h];
            let mut c = Canvas { buf: &mut buf, w, h };
            t.draw_base(&mut c, 20.0, 60.0, s, px, 0xFFFFFF);
            let adv = t.width(s, px);
            let on: Vec<usize> = (0..w * h).filter(|i| buf[*i] & 0xFF_FFFF != 0).collect();
            let col = on.iter().filter(|i| { let p = buf[**i]; (p >> 16 & 0xFF) != (p & 0xFF) }).count();
            let (x0, x1) = (on.iter().map(|i| i % w).min().unwrap_or(0) as f32, on.iter().map(|i| i % w).max().unwrap_or(0) as f32);
            let (y0, y1) = (on.iter().map(|i| i / w).min().unwrap_or(0), on.iter().map(|i| i / w).max().unwrap_or(0));
            assert!(on.is_empty() || (x0 >= 14.0 && x1 <= 26.0 + adv), "{s}: ink {x0}..{x1}, width {adv}");
            assert!(on.is_empty() || (y0 > 5 && y1 < 95 && y0 < 60), "{s}: rows {y0}..{y1}");
            (on.len(), col, buf)
        };
        for s in ["আমি বাংলায়", "हिन्दी", "مرحبا", "ภาษาไทย", "한글", "日本語", "cafe\u{301}"] {
            let (n, col, _) = ink(s, 28.0);
            assert!(n > 60, "{s}: {n} pixels");
            assert_eq!(col, 0, "{s}: white text has a colour");
        }
        let (n, col, _) = ink("😀❤\u{FE0F}", 28.0);
        assert!(col * 2 > n, "emoji: {col} of {n} pixels have colour");
        // the sign of মি stands left of its letter: the two together are not the two apart
        let (_, _, joined) = ink("মি", 28.0);
        let (_, _, apart) = ink("ম", 28.0);
        assert!(joined != apart);
        // plain text is drawn as ever, whatever stands beside it
        let (_, _, plain) = ink("ab", 28.0);
        let (_, _, beside) = ink("abক", 28.0);
        let first = |b: &[u32]| (0..100).flat_map(|y| b[y * 600..y * 600 + 48].to_vec()).collect::<Vec<u32>>();
        assert!(first(&plain) == first(&beside));
    }

    /// Joined scripts go to the system's text engine, and only they: the places for the
    /// caret are one more than the characters, and plain text is drawn as ever.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn joined_scripts_go_to_the_system() {
        let mut t = Text::load().unwrap();
        assert_eq!(t.runs("Plain é 12.png"), [(false, "Plain é 12.png")]);
        assert_eq!(t.runs("a আমি b.png"), [(false, "a "), (true, "আমি"), (false, " b.png")]);
        assert_eq!(t.runs("cafe\u{301} x"), [(false, "caf"), (true, "e\u{301}"), (false, " x")]);
        // Arabic words keep one line for their order
        assert_eq!(t.runs("مرحبا 12 بك."), [(true, "مرحبا 12 بك"), (false, ".")]);
        for s in ["আমি বাংলায়", "مرحبا", "a ❤\u{FE0F}", "plain"] {
            let e = t.edges(s, 28.0);
            assert_eq!(e.len(), s.chars().count() + 1, "{s}");
            let w = t.width(s, 28.0);
            assert!(e.iter().all(|x| *x >= -0.5 && *x <= w + 0.5), "{s}: {e:?} in {w}");
        }
        // right to left: the first place is the right side
        let e = t.edges("مرحبا", 28.0);
        assert!(e[0] > e[5]);
        // a vowel sign drawn before its letter: the two are narrower than apart, and the
        // picture is not two separate glyphs
        let w = t.width("মি", 28.0);
        assert!(w > 0.0 && w <= t.width("ম", 28.0) + t.width("ি", 28.0) + 0.5);
    }
}

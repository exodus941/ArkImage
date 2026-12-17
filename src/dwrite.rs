//! Text the bundled fonts cannot draw, through Windows' own text engine (DirectWrite, drawn
//! by Direct2D); coretext.rs is the same for macOS. Why: fontdue draws one character at a
//! time, and Bengali, Hindi, Arabic or Thai letters change shape and place beside each
//! other: "আমি" showed its vowel sign on the wrong side. The system picks a font that holds
//! the script, and emoji keep their colours.

use windows::{
    core::{Interface, Result, HSTRING},
    Win32::{
        Foundation::RECT,
        Graphics::{
            Direct2D::{
                Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT},
                D2D1CreateFactory, ID2D1Factory, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            },
            DirectWrite::*,
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HBITMAP, HDC},
        },
    },
};
use windows_numerics::Vector2;

/// A bundled face for the system to start from: what the face holds is drawn with it, the
/// rest with the system's font for that script, in the nearest weight.
pub struct Base {
    write: IDWriteFactory5,
    draw: ID2D1Factory,
    /// Serves the face's bytes for as long as the face is used.
    loader: IDWriteInMemoryFontFileLoader,
    fonts: IDWriteFontCollection1,
    family: HSTRING,
    weight: DWRITE_FONT_WEIGHT,
}
// SAFETY: DirectWrite's shared factory and what it makes are free-threaded, and the Direct2D
// factory is made multi-threaded. `Text` is used by one thread at a time.
unsafe impl Send for Base {}

impl Drop for Base {
    fn drop(&mut self) {
        let _ = unsafe { self.write.UnregisterFontFileLoader(&self.loader) };
    }
}

impl Base {
    pub fn new(font: &[u8]) -> Option<Self> {
        let r = Self::make(font);
        if let Err(e) = &r {
            crate::trace(&format!("system text engine: {e}"));
        }
        r.ok()
    }

    fn make(font: &[u8]) -> Result<Self> {
        unsafe {
            let write: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let draw: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)?;
            let loader = write.CreateInMemoryFontFileLoader()?;
            write.RegisterFontFileLoader(&loader)?;
            // no owner object: the loader keeps its own copy of the bytes
            let file = loader.CreateInMemoryFontFileReference(&write, font.as_ptr().cast(), font.len() as u32, None)?;
            let set = write.CreateFontSetBuilder()?;
            set.AddFontFile(&file)?;
            let fonts = write.CreateFontCollectionFromFontSet(&set.CreateFontSet()?)?;
            let fam = fonts.cast::<IDWriteFontCollection>()?.GetFontFamily(0)?;
            let names = fam.GetFamilyNames()?;
            let mut name = vec![0u16; names.GetStringLength(0)? as usize + 1];
            names.GetString(0, &mut name)?;
            name.pop();
            let weight = fam.GetFont(0)?.GetWeight();
            Ok(Self { write, draw, loader, fonts, family: HSTRING::from_wide(&name), weight })
        }
    }

    /// `s` as one line. Its box is as wide and high as the line.
    fn line(&self, s: &str, px: f32) -> Result<(IDWriteTextLayout, DWRITE_TEXT_METRICS)> {
        unsafe {
            let f = self.write.CreateTextFormat(&self.family, &self.fonts, self.weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px, &HSTRING::new())?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let text: Vec<u16> = s.encode_utf16().collect();
            let l = self.write.CreateTextLayout(&text, &f, 32768.0, 8192.0)?;
            let mut m = DWRITE_TEXT_METRICS::default();
            l.GetMetrics(&mut m)?;
            l.SetMaxWidth(m.widthIncludingTrailingWhitespace)?;
            l.SetMaxHeight(m.height)?;
            Ok((l, m))
        }
    }
}

/// A run's width, and where the caret goes before each character and after the last.
pub struct Measure {
    pub width: f32,
    pub edges: Vec<f32>,
}

/// A run's picture: straight-alpha pixels (0xAARRGGBB), placed from the pen and baseline.
pub struct Picture {
    pub w: usize,
    pub h: usize,
    pub left: i32,
    /// Rows above the baseline.
    pub top: i32,
    pub px: Vec<u32>,
}

pub fn measure(base: &Base, s: &str, px: f32) -> Option<Measure> {
    let (l, m) = base.line(s, px).ok()?;
    let at = |i: u32, after: bool| {
        let (mut x, mut y, mut h) = (0.0, 0.0, DWRITE_HIT_TEST_METRICS::default());
        unsafe { l.HitTestTextPosition(i, after, &mut x, &mut y, &mut h) }.ok().map(|_| x)
    };
    let mut i = 0u32;
    let mut edges = vec![at(0, false)?];
    let mut left = s.chars().count();
    for c in s.chars() {
        let from = i;
        i += c.len_utf16() as u32;
        left -= 1;
        // after the last character: its far side (right to left, that is the left one)
        edges.push(if left == 0 { at(from, true)? } else { at(i, false)? });
    }
    Some(Measure { width: m.widthIncludingTrailingWhitespace, edges })
}

/// A bitmap Direct2D draws into through GDI, freed when dropped.
struct Sheet {
    dc: HDC,
    bmp: HBITMAP,
    bits: *mut u32,
    len: usize,
}

impl Sheet {
    fn new(w: i32, h: i32) -> Option<Self> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                // negative height: the first row is the top one
                bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            SelectObject(dc, bmp.into());
            Some(Self { dc, bmp, bits: bits.cast(), len: w as usize * h as usize })
        }
    }
}

impl Drop for Sheet {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.bmp.into());
        }
    }
}

pub fn picture(base: &Base, s: &str, px: f32, color: u32) -> Option<Picture> {
    let (l, m) = base.line(s, px).ok()?;
    unsafe {
        let o = l.GetOverhangMetrics().ok()?;
        let mut lm = [DWRITE_LINE_METRICS::default()];
        let mut n = 0;
        l.GetLineMetrics(Some(&mut lm), &mut n).ok()?;
        let baseline = lm[0].baseline;
        // its ink, from the pen and the baseline
        let (x0, x1) = (-o.left, m.widthIncludingTrailingWhitespace + o.right);
        let (up, down) = (baseline + o.top, m.height + o.bottom - baseline);
        if !(x1 > x0 && up + down > 0.0 && x1 - x0 < 32768.0 && up + down < 8192.0) {
            return Some(Picture { w: 0, h: 0, left: 0, top: 0, px: Vec::new() });
        }
        // two pixels to spare on each side: a colour glyph may pass its outline's box
        let (left, top) = (x0.floor() as i32 - 2, up.ceil() as i32 + 2);
        let (w, h) = (x1.ceil() as i32 + 2 - left, top + down.ceil() as i32 + 2);
        let sheet = Sheet::new(w, h)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        let rt = base.draw.CreateDCRenderTarget(&props).ok()?;
        rt.BindDC(sheet.dc, &RECT { left: 0, top: 0, right: w, bottom: h }).ok()?;
        let ch = |sh: u32| (color >> sh & 0xFF) as f32 / 255.0;
        let brush = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: ch(16), g: ch(8), b: ch(0), a: 1.0 }, None).ok()?;
        rt.BeginDraw();
        rt.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        // the baseline on a whole row
        rt.DrawTextLayout(Vector2 { X: -left as f32, Y: top as f32 - baseline }, &l, &brush, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        rt.EndDraw(None, None).ok()?;
        let _ = GdiFlush();
        let mut buf = std::slice::from_raw_parts(sheet.bits, sheet.len).to_vec();
        drop(rt);
        for p in &mut buf {
            let a = *p >> 24;
            if a != 0 && a != 255 {
                let un = |sh: u32| (((*p >> sh & 0xFF) * 255 + a / 2) / a).min(255) << sh;
                *p = a << 24 | un(16) | un(8) | un(0);
            }
        }
        Some(Picture { w: w as usize, h: h as usize, left, top, px: buf })
    }
}

//! Text the bundled fonts cannot draw, through macOS's own text engine. Why: fontdue draws
//! one character at a time, and Bengali, Hindi, Arabic or Thai letters change shape and
//! place beside each other: "আমি" showed its vowel sign on the wrong side. The system picks
//! a font that holds the script, and emoji keep their colours.

use std::ffi::c_void;

type Ref = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Pt {
    x: f64,
    y: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    o: Pt,
    s: Pt,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(r: Ref);
    fn CFDataCreate(a: Ref, p: *const u8, n: isize) -> Ref;
    fn CFStringCreateWithBytes(a: Ref, p: *const u8, n: isize, enc: u32, bom: u8) -> Ref;
    fn CFDictionaryCreate(a: Ref, k: *const Ref, v: *const Ref, n: isize, kc: *const c_void, vc: *const c_void) -> Ref;
    fn CFAttributedStringCreate(a: Ref, s: Ref, attrs: Ref) -> Ref;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
}
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGColorSpaceSRGB: Ref;
    fn CGColorSpaceCreateWithName(n: Ref) -> Ref;
    fn CGColorCreate(cs: Ref, c: *const f64) -> Ref;
    fn CGBitmapContextCreate(p: *mut c_void, w: usize, h: usize, bpc: usize, bpr: usize, cs: Ref, info: u32) -> Ref;
    fn CGContextSetShouldSmoothFonts(c: Ref, on: bool);
    fn CGContextSetTextPosition(c: Ref, x: f64, y: f64);
}
#[link(name = "CoreText", kind = "framework")]
extern "C" {
    static kCTFontAttributeName: Ref;
    static kCTForegroundColorAttributeName: Ref;
    fn CTFontManagerCreateFontDescriptorFromData(d: Ref) -> Ref;
    fn CTFontCreateWithFontDescriptor(d: Ref, size: f64, m: *const c_void) -> Ref;
    fn CTLineCreateWithAttributedString(s: Ref) -> Ref;
    fn CTLineGetTypographicBounds(l: Ref, a: *mut f64, d: *mut f64, g: *mut f64) -> f64;
    fn CTLineGetImageBounds(l: Ref, c: Ref) -> Rect;
    fn CTLineGetOffsetForStringIndex(l: Ref, i: isize, second: *mut f64) -> f64;
    fn CTLineDraw(l: Ref, c: Ref);
}

/// A Core Foundation object, released when dropped.
struct Cf(Ref);
impl Cf {
    fn new(r: Ref) -> Option<Self> {
        (!r.is_null()).then_some(Self(r))
    }
}
impl Drop for Cf {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) }
    }
}

/// A bundled face for the system to start from: what the face holds is drawn with it, the
/// rest with the system's font for that script, in the nearest weight.
pub struct Base(Cf);
// SAFETY: a font descriptor never changes after it is made; Core Text reads it on any thread.
unsafe impl Send for Base {}

impl Base {
    pub fn new(font: &[u8]) -> Option<Self> {
        unsafe {
            let d = Cf::new(CFDataCreate(std::ptr::null(), font.as_ptr(), font.len() as isize))?;
            Cf::new(CTFontManagerCreateFontDescriptorFromData(d.0)).map(Self)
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

fn line(base: &Base, s: &str, px: f32, color: u32) -> Option<Cf> {
    unsafe {
        let cs = Cf::new(CGColorSpaceCreateWithName(kCGColorSpaceSRGB))?;
        let ch = |sh: u32| (color >> sh & 0xFF) as f64 / 255.0;
        let col = Cf::new(CGColorCreate(cs.0, [ch(16), ch(8), ch(0), 1.0].as_ptr()))?;
        let font = Cf::new(CTFontCreateWithFontDescriptor(base.0 .0, px as f64, std::ptr::null()))?;
        // kCFStringEncodingUTF8
        let text = Cf::new(CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, 0x0800_0100, 0))?;
        let (k, v) = ([kCTFontAttributeName, kCTForegroundColorAttributeName], [font.0, col.0]);
        let attrs = Cf::new(CFDictionaryCreate(std::ptr::null(), k.as_ptr(), v.as_ptr(), 2, &raw const kCFTypeDictionaryKeyCallBacks, &raw const kCFTypeDictionaryValueCallBacks))?;
        let a = Cf::new(CFAttributedStringCreate(std::ptr::null(), text.0, attrs.0))?;
        Cf::new(CTLineCreateWithAttributedString(a.0))
    }
}

pub fn measure(base: &Base, s: &str, px: f32) -> Option<Measure> {
    let l = line(base, s, px, 0xFFFFFF)?;
    unsafe {
        let width = CTLineGetTypographicBounds(l.0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) as f32;
        let mut i = 0isize;
        let mut edges = vec![CTLineGetOffsetForStringIndex(l.0, 0, std::ptr::null_mut()) as f32];
        for c in s.chars() {
            i += c.len_utf16() as isize;
            edges.push(CTLineGetOffsetForStringIndex(l.0, i, std::ptr::null_mut()) as f32);
        }
        Some(Measure { width, edges })
    }
}

pub fn picture(base: &Base, s: &str, px: f32, color: u32) -> Option<Picture> {
    let l = line(base, s, px, color)?;
    unsafe {
        let cs = Cf::new(CGColorSpaceCreateWithName(kCGColorSpaceSRGB))?;
        // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little: 0xAARRGGBB
        const INFO: u32 = 2 | 2 << 12;
        // its ink, with a pixel to spare on each side
        let mut one = [0u32; 1];
        let probe = Cf::new(CGBitmapContextCreate(one.as_mut_ptr().cast(), 1, 1, 8, 4, cs.0, INFO))?;
        let b = CTLineGetImageBounds(l.0, probe.0);
        if !(b.s.x > 0.0 && b.s.y > 0.0 && b.s.x < 32768.0 && b.s.y < 8192.0) {
            return Some(Picture { w: 0, h: 0, left: 0, top: 0, px: Vec::new() });
        }
        let (x0, y0) = (b.o.x.floor() as i32 - 1, b.o.y.floor() as i32 - 1);
        let (x1, y1) = ((b.o.x + b.s.x).ceil() as i32 + 1, (b.o.y + b.s.y).ceil() as i32 + 1);
        let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let mut buf = vec![0u32; w * h];
        {
            let c = Cf::new(CGBitmapContextCreate(buf.as_mut_ptr().cast(), w, h, 8, w * 4, cs.0, INFO))?;
            CGContextSetShouldSmoothFonts(c.0, false);
            CGContextSetTextPosition(c.0, -x0 as f64, -y0 as f64);
            CTLineDraw(l.0, c.0);
        }
        for p in &mut buf {
            let a = *p >> 24;
            if a != 0 && a != 255 {
                let un = |sh: u32| (((*p >> sh & 0xFF) * 255 + a / 2) / a).min(255) << sh;
                *p = a << 24 | un(16) | un(8) | un(0);
            }
        }
        Some(Picture { w, h, left: x0, top: y1, px: buf })
    }
}

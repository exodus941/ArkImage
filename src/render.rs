//! Software rendering into a 0x00RRGGBB window buffer.

use image::RgbaImage;

pub struct Canvas<'a> {
    pub buf: &'a mut [u32],
    pub w: usize,
    pub h: usize,
}

#[inline]
fn rgb(r: u32, g: u32, b: u32) -> u32 {
    (r << 16) | (g << 8) | b
}

/// The background colour while the glass is loaded.
///
/// A window-glass pixel has an odd top byte: bit 0 marks it, bits 1-7 hold how much of
/// the glass is left (0-127, 127 all of it). The low 24 bits hold what is drawn over the
/// glass there, premultiplied: black for a shadow, the image's colour for a partly clear
/// image pixel. So a shadow keeps its many levels, and a see-through image fades into the
/// glass instead of switching to a solid plate where it stops being fully clear.
pub static GLASS_BG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Plain glass: all of it left, nothing over it.
pub const GLASS: u32 = 0xFF00_0000;

#[inline]
pub fn is_glass(p: u32) -> bool {
    p >> 24 & 1 == 1
}

/// How much of the glass is left, 0-255.
#[inline]
pub fn glass_left(p: u32) -> u32 {
    ((p >> 25) * 255 + 63) / 127
}

/// A glass pixel with `left` (0-255) of the glass and `over` (premultiplied 0xRRGGBB) on it.
#[inline]
pub fn glass_px(left: u32, over: u32) -> u32 {
    let l7 = (left.min(255) * 127 + 127) / 255;
    (l7 << 1 | 1) << 24 | (over & 0xFF_FFFF)
}

/// The colour a glass pixel shows over the solid background (for blurs and blends that
/// need a plain colour).
#[inline]
pub fn glass_real(p: u32) -> u32 {
    let bg = GLASS_BG.load(std::sync::atomic::Ordering::Relaxed);
    let f = glass_left(p);
    let s = |sh: u32| (((bg >> sh) & 0xFF) * f + 127) / 255 + ((p >> sh) & 0xFF);
    rgb(s(16).min(255), s(8).min(255), s(0).min(255))
}

/// `px` at alpha `a` (1-254) over the glass pixel `d`: the glass left shrinks by `a`, and
/// the colour drawn over it becomes `px` at `a` over what was there.
#[inline]
pub fn over_glass(d: u32, px: u32, a: u32) -> u32 {
    let ia = 255 - a;
    let c = |sh: u32| ((((px >> sh) & 0xFF) * a + ((d >> sh) & 0xFF) * ia + 127) / 255) << sh;
    glass_px((glass_left(d) * ia + 127) / 255, c(16) | c(8) | c(0))
}

/// GPU image layer: a "hole" pixel shows the GPU-drawn image layer under whatever the
/// interface drew over it. Top byte: 0b0000_cc10, `cc` the blur class the GPU applies to
/// the layer there (0 none, 1 bar and title strip, 2 cards, 3 picker backdrop). Low 24
/// bits: the interface colour drawn over it, premultiplied, as RGB 5-6-5 in bits 8-23,
/// and its coverage 0-255 in bits 0-7. Coverage 255 is stored as a plain opaque pixel.
pub const HOLE: u32 = 0x0200_0000;
pub const BLUR_BAR: u32 = 1;
pub const BLUR_CARD: u32 = 2;
pub const BLUR_PICKER: u32 = 3;

#[inline]
pub fn is_hole(p: u32) -> bool {
    p >> 24 & 3 == 2
}

#[inline]
pub fn hole_class(p: u32) -> u32 {
    p >> 26 & 3
}

/// A hole with this blur class, keeping what is drawn over it.
#[inline]
pub fn hole_with_class(p: u32, class: u32) -> u32 {
    (p & 0x00FF_FFFF) | HOLE | class << 26
}

/// Premultiplied (r, g, b, a) of a plain or hole pixel, 0-255 floats.
#[inline]
pub(crate) fn pm(p: u32) -> [f32; 4] {
    if is_hole(p) {
        let c = p >> 8 & 0xFFFF;
        let r = ((c >> 11) & 31) as f32 * 255.0 / 31.0;
        let g = ((c >> 5) & 63) as f32 * 255.0 / 63.0;
        let b = (c & 31) as f32 * 255.0 / 31.0;
        [r, g, b, (p & 0xFF) as f32]
    } else {
        [(p >> 16 & 0xFF) as f32, (p >> 8 & 0xFF) as f32, (p & 0xFF) as f32, 255.0]
    }
}

/// Channels this close (0-255) are a grey: a packed grey unpacks at most 2.03 apart.
const GREY_SPREAD: f32 = 2.1;

#[inline]
pub(crate) fn from_pm(v: [f32; 4], class: u32) -> u32 {
    let a = v[3].round().clamp(0.0, 255.0) as u32;
    let q = |x: f32| x.round().clamp(0.0, 255.0) as u32;
    if a >= 255 {
        return rgb(q(v[0]), q(v[1]), q(v[2]));
    }
    let r5 = (v[0].max(0.0) * 31.0 / 255.0).round().min(31.0) as u32;
    // a grey takes the green step nearest its red and blue. Green has twice their steps and
    // rounded on its own: the bar's tint (#101010 at 66%) came out 4 levels greener
    let grey = (v[0] - v[1]).abs() <= GREY_SPREAD && (v[2] - v[1]).abs() <= GREY_SPREAD && (v[0] - v[2]).abs() <= GREY_SPREAD;
    let g = if grey { r5 as f32 * 255.0 / 31.0 } else { v[1] };
    let g6 = (g.max(0.0) * 63.0 / 255.0).round().min(63.0) as u32;
    let b5 = if grey { r5 } else { (v[2].max(0.0) * 31.0 / 255.0).round().min(31.0) as u32 };
    HOLE | class << 26 | (r5 << 11 | g6 << 5 | b5) << 8 | a
}

/// `mix` where either side is a hole: premultiplied blend, the class of the hole kept.
#[cold]
fn mix_hole(dst: u32, src: u32, a: u32) -> u32 {
    let (d, s) = (pm(dst), pm(src));
    let k = a as f32 / 255.0;
    let v = [0, 1, 2, 3].map(|i| s[i] * k + d[i] * (1.0 - k));
    let class = if is_hole(src) { hole_class(src) } else { hole_class(dst) };
    from_pm(v, if is_hole(src) || is_hole(dst) { class } else { 0 })
}

/// Blend `src` over `dst` with alpha `a` (0-255).
#[inline]
pub fn mix(dst: u32, src: u32, a: u32) -> u32 {
    if (dst | src) & 0x0200_0000 != 0 && (is_hole(dst) || is_hole(src)) {
        return mix_hole(dst, src, a);
    }
    let (dm, sm) = (is_glass(dst), is_glass(src));
    if dm && (sm || src & 0xFF_FFFF == 0) {
        // glass under glass or under black (a shadow): stays glass, both parts mixed
        let ia = 255 - a;
        let sf = if sm { glass_left(src) } else { 0 };
        let f = (sf * a + glass_left(dst) * ia + 127) / 255;
        let c = |sh: u32| {
            let s = if sm { (src >> sh) & 0xFF } else { 0 };
            ((s * a + ((dst >> sh) & 0xFF) * ia + 127) / 255) << sh
        };
        return glass_px(f, c(16) | c(8) | c(0));
    }
    let dst = if dm { glass_real(dst) } else { dst };
    let src = if sm { glass_real(src) } else { src };
    let ia = 255 - a;
    let r = (((src >> 16) & 255) * a + ((dst >> 16) & 255) * ia + 127) / 255;
    let g = (((src >> 8) & 255) * a + ((dst >> 8) & 255) * ia + 127) / 255;
    let b = ((src & 255) * a + (dst & 255) * ia + 127) / 255;
    rgb(r, g, b)
}

#[inline]
fn bg_at(x: usize, y: usize, bg: u32, checker: bool) -> u32 {
    if checker {
        if ((x >> 3) ^ (y >> 3)) & 1 == 0 {
            0xFFFFFF
        } else {
            0xCCCCCC
        }
    } else {
        bg
    }
}

impl Canvas<'_> {
    pub fn fill(&mut self, c: u32) {
        self.buf.fill(c);
    }

    pub fn rect_alpha(&mut self, x: i32, y: i32, w: i32, h: i32, color: u32, alpha: u32) {
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = ((x + w).max(0) as usize).min(self.w);
        let y1 = ((y + h).max(0) as usize).min(self.h);
        for yy in y0..y1 {
            let row = &mut self.buf[yy * self.w..(yy + 1) * self.w];
            for p in &mut row[x0.min(x1)..x1] {
                *p = mix(*p, color, alpha);
            }
        }
    }

    /// Blur a rectangle in place: three box passes each way (close to a Gaussian, sigma ~ r).
    /// The rectangle is box-downsampled by BLUR_F first; at 4x a 3440x142 strip costs 1/16 per pass.
    /// `class`: the GPU blur class for hole pixels (see HOLE); the GPU blurs the image layer
    /// there, and only the interface's own pixels are blurred here.
    /// `blur` inside a rounded rectangle of corner radius `rad`: the pixels outside its
    /// corners keep their values. Blurring the whole rectangle showed square corners past
    /// the bar's rounded ends where the image ends (GPU path: the image layer's hole
    /// pixels were averaged into the background there).
    pub fn blur_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, rad: f32, r: usize, class: u32) {
        let (x0, y0) = (x.floor().max(0.0) as usize, y.floor().max(0.0) as usize);
        let (x1, y1) = (((x + w).ceil().max(0.0) as usize).min(self.w), ((y + h).ceil().max(0.0) as usize).min(self.h));
        let k = rad.ceil() as usize + 1;
        // the four corner squares, before the blur
        let mut kept = Vec::new();
        for py in y0..y1 {
            for px in x0..x1 {
                if (px < x0 + k || px + k >= x1) && (py < y0 + k || py + k >= y1) {
                    kept.push((py * self.w + px, self.buf[py * self.w + px]));
                }
            }
        }
        self.blur(x as i32, y as i32, w as i32, h as i32, r, class);
        for (i, orig) in kept {
            let (px, py) = ((i % self.w) as f32 + 0.5, (i / self.w) as f32 + 0.5);
            let cov = (0.5 - sd_rrect(px, py, x, y, w, h, rad)).clamp(0.0, 1.0);
            if cov <= 0.0 {
                self.buf[i] = orig;
            } else if cov < 1.0 && !is_hole(orig) && !is_hole(self.buf[i]) && !is_glass(orig) && !is_glass(self.buf[i]) {
                self.buf[i] = mix(orig, self.buf[i], (cov * 255.0) as u32);
            }
        }
    }

    pub fn blur(&mut self, x: i32, y: i32, w: i32, h: i32, r: usize, class: u32) {
        let x0 = x.max(0) as usize;
        let y0 = y.max(0) as usize;
        let x1 = ((x + w).max(0) as usize).min(self.w);
        let y1 = ((y + h).max(0) as usize).min(self.h);
        if x1 <= x0 + 2 || y1 <= y0 + 2 || r == 0 {
            return;
        }
        let mut plain = false;
        for py in y0..y1 {
            for p in &mut self.buf[py * self.w + x0..py * self.w + x1] {
                if is_hole(*p) {
                    *p = hole_with_class(*p, class);
                } else {
                    plain = true;
                }
            }
        }
        if !plain {
            return;
        }
        // box downsample by BLUR_F into planar channels
        let (sw, sh) = ((x1 - x0).div_ceil(BLUR_F), (y1 - y0).div_ceil(BLUR_F));
        let mut ch = [vec![0u32; sw * sh], vec![0u32; sw * sh], vec![0u32; sw * sh]];
        for sy in 0..sh {
            for sx in 0..sw {
                let (mut r_, mut g, mut b, mut n) = (0, 0, 0, 0);
                for dy in 0..BLUR_F {
                    for dx in 0..BLUR_F {
                        let (px, py) = (x0 + sx * BLUR_F + dx, y0 + sy * BLUR_F + dy);
                        if px < x1 && py < y1 {
                            let p = self.buf[py * self.w + px];
                            // a window-glass pixel holds a fraction, not a colour
                            let p = if is_glass(p) { glass_real(p) } else { p };
                            r_ += (p >> 16) & 255;
                            g += (p >> 8) & 255;
                            b += p & 255;
                            n += 1;
                        }
                    }
                }
                let i = sy * sw + sx;
                ch[0][i] = r_ / n;
                ch[1][i] = g / n;
                ch[2][i] = b / n;
            }
        }
        let rr = (r / BLUR_F).max(1);
        let mut tmp = vec![0u32; sw.max(sh)];
        for plane in ch.iter_mut() {
            for _ in 0..3 {
                for row in 0..sh {
                    box_line(plane, row * sw, 1, sw, rr, &mut tmp);
                }
                for col in 0..sw {
                    box_line(plane, col, sw, sh, rr, &mut tmp);
                }
            }
        }
        // bilinear upsample back into the canvas
        for py in y0..y1 {
            let fy = ((py - y0) as f32 + 0.5) / BLUR_F as f32 - 0.5;
            let ya = (fy.floor().max(0.0) as usize).min(sh - 1);
            let yb = (ya + 1).min(sh - 1);
            let ty = (fy - ya as f32).clamp(0.0, 1.0);
            for px in x0..x1 {
                let fx = ((px - x0) as f32 + 0.5) / BLUR_F as f32 - 0.5;
                let xa = (fx.floor().max(0.0) as usize).min(sw - 1);
                let xb = (xa + 1).min(sw - 1);
                let tx = (fx - xa as f32).clamp(0.0, 1.0);
                let s = |p: &Vec<u32>| {
                    let top = p[ya * sw + xa] as f32 * (1.0 - tx) + p[ya * sw + xb] as f32 * tx;
                    let bot = p[yb * sw + xa] as f32 * (1.0 - tx) + p[yb * sw + xb] as f32 * tx;
                    (top * (1.0 - ty) + bot * ty) as u32
                };
                // window glass stays glass: the blur is a rectangle, and its corners
                // outside a rounded shape drew opaque squares over the glass
                let i = py * self.w + px;
                if !is_glass(self.buf[i]) && !is_hole(self.buf[i]) {
                    self.buf[i] = rgb(s(&ch[0]), s(&ch[1]), s(&ch[2]));
                }
            }
        }
    }
}

const BLUR_F: usize = 4;

/// One box-blur pass over `n` samples starting at `start`, `step` apart, radius `r` (edges clamp).
fn box_line(p: &mut [u32], start: usize, step: usize, n: usize, r: usize, tmp: &mut [u32]) {
    for i in 0..n {
        tmp[i] = p[start + i * step];
    }
    let win = (2 * r + 1) as u32;
    let at = |i: isize| tmp[i.clamp(0, n as isize - 1) as usize];
    let mut sum: u32 = (-(r as isize)..=r as isize).map(at).sum();
    for i in 0..n {
        p[start + i * step] = sum / win;
        sum += at(i as isize + r as isize + 1);
        sum -= at(i as isize - r as isize);
    }
}

impl Canvas<'_> {
    /// Horizontal inside-span of a rounded rect at pixel-centre row `py`, or None.
    pub fn rrect_span(py: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<(f32, f32)> {
        if py < y || py > y + h {
            return None;
        }
        let dy = if py < y + r { y + r - py } else if py > y + h - r { py - (y + h - r) } else { 0.0 };
        if dy > r {
            return None;
        }
        let inset = r - (r * r - dy * dy).max(0.0).sqrt();
        Some((x + inset, x + w - inset))
    }

    /// Fill a rounded rect fast: solid row spans, antialiasing only near the edges.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: u32, alpha: f32) {
        let y0 = (y - 1.0).floor().max(0.0) as usize;
        let y1 = ((y + h + 1.0).ceil().max(0.0) as usize).min(self.h);
        let a_full = (alpha * 255.0) as u32;
        for py in y0..y1 {
            let cy = py as f32 + 0.5;
            // first and last rows: exact per-pixel coverage
            if cy < y + 1.0 || cy > y + h - 1.0 {
                self.sdf((x - 1.0, py as f32, x + w + 1.0, py as f32 + 1.0), color, alpha, |px, pyy| sd_rrect(px, pyy, x, y, w, h, r));
                continue;
            }
            let Some((l, rt)) = Self::rrect_span(cy, x, y, w, h, r) else { continue };
            // near the top/bottom of the caps the edge is shallow: widen the AA band there
            let band = if (l - x) > r * 0.3 { (r * 0.5).max(1.5) } else { 1.5 };
            let sl = (l - band).floor().max(0.0) as usize;
            let el = ((l + band).ceil().max(0.0) as usize).min(self.w);
            // clip to the canvas: a shape may extend past the right edge
            let sr = ((rt - band).floor().max(0.0) as usize).min(self.w);
            let er = ((rt + band).ceil().max(0.0) as usize).min(self.w);
            for px in sl..el.min(sr) {
                self.aa_px(px, py, color, alpha, sd_rrect(px as f32 + 0.5, cy, x, y, w, h, r));
            }
            for px in sr.max(el)..er {
                self.aa_px(px, py, color, alpha, sd_rrect(px as f32 + 0.5, cy, x, y, w, h, r));
            }
            if el < sr {
                let row = &mut self.buf[py * self.w..(py + 1) * self.w];
                for p in &mut row[el..sr] {
                    *p = mix(*p, color, a_full);
                }
            }
        }
    }

    #[inline]
    fn aa_px(&mut self, x: usize, y: usize, color: u32, alpha: f32, sd: f32) {
        let cov = (0.5 - sd).clamp(0.0, 1.0) * alpha;
        if cov > 0.0 {
            let i = y * self.w + x;
            self.buf[i] = mix(self.buf[i], color, (cov * 255.0) as u32);
        }
    }

    /// Outline of a rounded rect, `t` px thick, centred on its edge. Only edge regions are visited.
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, t: f32, color: u32, alpha: f32) {
        let e = t + 2.0;
        let f = |px: f32, py: f32| sd_rrect(px, py, x, y, w, h, r).abs() - t / 2.0;
        self.sdf((x + r, y - e, x + w - r, y + e), color, alpha, f);
        self.sdf((x + r, y + h - e, x + w - r, y + h + e), color, alpha, f);
        self.sdf((x - e, y - e, x + r, y + h + e), color, alpha, f);
        self.sdf((x + w - r, y - e, x + w + e, y + h + e), color, alpha, f);
    }

    /// Antialiased fill of the region where `sd(x, y) < 0` (signed distance in pixels).
    pub fn sdf(&mut self, bbox: (f32, f32, f32, f32), color: u32, alpha: f32, sd: impl Fn(f32, f32) -> f32) {
        let x0 = bbox.0.floor().max(0.0) as usize;
        let y0 = bbox.1.floor().max(0.0) as usize;
        let x1 = (bbox.2.ceil().max(0.0) as usize).min(self.w);
        let y1 = (bbox.3.ceil().max(0.0) as usize).min(self.h);
        for y in y0..y1 {
            for x in x0..x1 {
                let cov = (0.5 - sd(x as f32 + 0.5, y as f32 + 0.5)).clamp(0.0, 1.0) * alpha;
                if cov > 0.0 {
                    let i = y * self.w + x;
                    self.buf[i] = mix(self.buf[i], color, (cov * 255.0) as u32);
                }
            }
        }
    }
}

// ---- signed distance functions (negative inside) ----

pub fn sd_circle(px: f32, py: f32, cx: f32, cy: f32, r: f32) -> f32 {
    (px - cx).hypot(py - cy) - r
}

pub fn sd_rrect(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let qx = (px - (x + w / 2.0)).abs() - (w / 2.0 - r);
    let qy = (py - (y + h / 2.0)).abs() - (h / 2.0 - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}




/// Draw `img` at (ox, oy), blending its alpha over what is already on the canvas.
pub fn blit_over(c: &mut Canvas, img: &RgbaImage, ox: i64, oy: i64) {
    let (iw, ih) = (img.width() as i64, img.height() as i64);
    for y in oy.max(0)..(oy + ih).min(c.h as i64) {
        for x in ox.max(0)..(ox + iw).min(c.w as i64) {
            let p = img.get_pixel((x - ox) as u32, (y - oy) as u32);
            if p[3] > 0 {
                let i = y as usize * c.w + x as usize;
                c.buf[i] = mix(c.buf[i], rgb(p[0] as u32, p[1] as u32, p[2] as u32), p[3] as u32);
            }
        }
    }
}

/// Copy an already-scaled image at integer offset (ox, oy).
pub fn blit(c: &mut Canvas, img: &RgbaImage, ox: i64, oy: i64, bg: u32, checker: bool) {
    let (iw, ih) = (img.width() as i64, img.height() as i64);
    let x0 = ox.max(0);
    let y0 = oy.max(0);
    let x1 = (ox + iw).min(c.w as i64);
    let y1 = (oy + ih).min(c.h as i64);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let raw = img.as_raw();
    let stride = iw as usize * 4;
    for y in y0..y1 {
        let sy = (y - oy) as usize;
        let srow = &raw[sy * stride..(sy + 1) * stride];
        let drow = &mut c.buf[y as usize * c.w..(y as usize + 1) * c.w];
        for x in x0..x1 {
            let sx = (x - ox) as usize * 4;
            let a = srow[sx + 3] as u32;
            let px = rgb(srow[sx] as u32, srow[sx + 1] as u32, srow[sx + 2] as u32);
            let d = drow[x as usize];
            drow[x as usize] = if a == 255 {
                px
            } else if !checker && is_glass(d) {
                // over the window glass: a clear pixel stays glass (SVG, Lottie, PNG), and a
                // partly clear one blends into it
                if a == 0 { d } else { over_glass(d, px, a) }
            } else {
                mix(bg_at(x as usize, y as usize, bg, checker), px, a)
            };
        }
    }
}

/// Draw `img` scaled by `z` (z >= 1) with its top-left at (ox, oy), sampling only the visible part.
#[allow(clippy::too_many_arguments)]
pub fn blit_sample(
    c: &mut Canvas,
    img: &RgbaImage,
    ox: f64,
    oy: f64,
    z: f64,
    bilinear: bool,
    bg: u32,
    checker: bool,
) {
    let (iw, ih) = (img.width() as usize, img.height() as usize);
    if iw == 0 || ih == 0 {
        return;
    }
    let sw = iw as f64 * z;
    let sh = ih as f64 * z;
    let x0 = ox.max(0.0).floor() as usize;
    let y0 = oy.max(0.0).floor() as usize;
    let x1 = ((ox + sw).min(c.w as f64).ceil().max(0.0) as usize).min(c.w);
    let y1 = ((oy + sh).min(c.h as f64).ceil().max(0.0) as usize).min(c.h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let raw = img.as_raw();
    let stride = iw * 4;
    let put = |drow: &mut [u32], x: usize, y: usize, r: u32, g: u32, b: u32, a: u32| {
        let px = rgb(r, g, b);
        let d = drow[x];
        drow[x] = if a >= 255 {
            px
        } else if !checker && is_glass(d) {
            // over the window glass: a clear pixel stays glass (SVG, Lottie, PNG), and a
            // partly clear one blends into it
            if a == 0 { d } else { over_glass(d, px, a) }
        } else {
            mix(bg_at(x, y, bg, checker), px, a)
        };
    };
    if !bilinear {
        let xs: Vec<usize> = (x0..x1)
            .map(|x| (((x as f64 + 0.5 - ox) / z) as isize).clamp(0, iw as isize - 1) as usize * 4)
            .collect();
        for y in y0..y1 {
            let sy = (((y as f64 + 0.5 - oy) / z) as isize).clamp(0, ih as isize - 1) as usize;
            let srow = &raw[sy * stride..(sy + 1) * stride];
            let drow = &mut c.buf[y * c.w..(y + 1) * c.w];
            for (i, x) in (x0..x1).enumerate() {
                let s = xs[i];
                put(drow, x, y, srow[s] as u32, srow[s + 1] as u32, srow[s + 2] as u32, srow[s + 3] as u32);
            }
        }
        return;
    }
    // Bilinear: precompute per-column source indices and weights (8-bit fixed point).
    let cols: Vec<(usize, usize, u32)> = (x0..x1)
        .map(|x| {
            let fx = ((x as f64 + 0.5 - ox) / z - 0.5).clamp(0.0, (iw - 1) as f64);
            let a = fx.floor() as usize;
            let b = (a + 1).min(iw - 1);
            (a * 4, b * 4, ((fx - a as f64) * 256.0) as u32)
        })
        .collect();
    // rows split across the cores: a full-window frame is 7 MP on a Retina display
    let cw = c.w;
    let rows = &mut c.buf[y0 * cw..y1 * cw];
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
    let per = (y1 - y0).div_ceil(n).max(1);
    let cols = &cols;
    std::thread::scope(|sc| {
        for (k, chunk) in rows.chunks_mut(per * cw).enumerate() {
            sc.spawn(move || {
                for (j, drow) in chunk.chunks_mut(cw).enumerate() {
                    let y = y0 + k * per + j;
                    let fy = ((y as f64 + 0.5 - oy) / z - 0.5).clamp(0.0, (ih - 1) as f64);
                    let ya = fy.floor() as usize;
                    let yb = (ya + 1).min(ih - 1);
                    let ty = ((fy - ya as f64) * 256.0) as u32;
                    let ra = &raw[ya * stride..(ya + 1) * stride];
                    let rb = &raw[yb * stride..(yb + 1) * stride];
                    for (i, x) in (x0..x1).enumerate() {
                        let (xa, xb, tx) = cols[i];
                        let ch = |k: usize| -> u32 {
                            let top = ra[xa + k] as u32 * (256 - tx) + ra[xb + k] as u32 * tx;
                            let bot = rb[xa + k] as u32 * (256 - tx) + rb[xb + k] as u32 * tx;
                            (top * (256 - ty) + bot * ty) >> 16
                        };
                        put(drow, x, y, ch(0), ch(1), ch(2), ch(3));
                    }
                }
            });
        }
    });
}

/// Unsharp mask: out = px + amount * g * (px - Gaussian(px, sigma)) per colour channel;
/// alpha kept. Separable blur, half-width 2.5 sigma. Soft threshold: g is 0 up to
/// |px - blur| = threshold and rises smoothly to 1 at twice it, so small differences
/// (noise) are boosted less and no hard step adds speckle of its own.
pub fn sharpen(img: &mut RgbaImage, amount: f32, sigma: f32, threshold: u8) {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w < 2 || h < 2 || amount <= 0.0 {
        return;
    }
    let r = (sigma * 2.5).ceil().max(1.0) as usize;
    let mut k: Vec<f32> = (0..=2 * r).map(|i| (-(i as f32 - r as f32).powi(2) / (2.0 * sigma * sigma)).exp()).collect();
    let s: f32 = k.iter().sum();
    k.iter_mut().for_each(|v| *v /= s);
    let src = img.as_raw().clone();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
    let band = h.div_ceil(threads);
    // horizontal pass into planar f32, in bands of rows
    let mut tmp = vec![0f32; w * h * 3];
    std::thread::scope(|s| {
        for (b, out) in tmp.chunks_mut(band * w * 3).enumerate() {
            let (src, k) = (&src, &k);
            s.spawn(move || {
                for (yy, row) in out.chunks_mut(w * 3).enumerate() {
                    let y = b * band + yy;
                    for x in 0..w {
                        for c in 0..3 {
                            let mut a = 0.0;
                            for (i, kv) in k.iter().enumerate() {
                                let sx = (x + i).saturating_sub(r).min(w - 1);
                                a += kv * src[(y * w + sx) * 4 + c] as f32;
                            }
                            row[x * 3 + c] = a;
                        }
                    }
                }
            });
        }
    });
    // vertical pass, writing the result
    let dst: &mut [u8] = img;
    let thr = threshold as f32;
    std::thread::scope(|s| {
        for (b, out) in dst.chunks_mut(band * w * 4).enumerate() {
            let (src, k, tmp) = (&src, &k, &tmp);
            s.spawn(move || {
                for (yy, row) in out.chunks_mut(w * 4).enumerate() {
                    let y = b * band + yy;
                    for x in 0..w {
                        for c in 0..3 {
                            let mut blur = 0.0;
                            for (i, kv) in k.iter().enumerate() {
                                let sy = (y + i).saturating_sub(r).min(h - 1);
                                blur += kv * tmp[(sy * w + x) * 3 + c];
                            }
                            let p = src[(y * w + x) * 4 + c] as f32;
                            let d = p - blur;
                            let g = soft_gain(d, thr);
                            if g > 0.0 {
                                row[x * 4 + c] = (p + amount * g * d).round().clamp(0.0, 255.0) as u8;
                            }
                        }
                    }
                }
            });
        }
    });
}

/// Soft threshold gain, 0-1: smoothstep from |d| = thr to 2 thr; 1 with no threshold.
/// The GPU's `sharp_v` does the same.
pub fn soft_gain(d: f32, thr: f32) -> f32 {
    if thr <= 0.0 {
        return 1.0;
    }
    let t = ((d.abs() - thr) / thr).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Grain smoothing after sharpening: an edge-aware 3x3 average. A neighbour counts by
/// its place (1 centre, 0.6 side, 0.35 corner) times exp(-d^2 / 2 s^2), d its colour
/// distance and s = `strength` (1-100): speckle averages away, an edge (large d) stays.
/// Alpha kept; edge pixels read their clamped neighbours. The GPU's `grain` matches.
pub fn smooth_grain(img: &mut RgbaImage, strength: u8) {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if strength == 0 || w < 2 || h < 2 {
        return;
    }
    let src = img.as_raw().clone();
    let k = 1.0 / (2.0 * strength as f32 * strength as f32);
    let row = w * 4;
    par_rows(img, row, |y, orow| {
        for x in 0..w {
            let c = &src[(y * w + x) * 4..(y * w + x) * 4 + 4];
            let mut acc = [0f32; 3];
            let mut ws = 0f32;
            for dy in -1i32..=1 {
                let sy = (y as i32 + dy).clamp(0, h as i32 - 1) as usize;
                for dx in -1i32..=1 {
                    let sx = (x as i32 + dx).clamp(0, w as i32 - 1) as usize;
                    let q = &src[(sy * w + sx) * 4..(sy * w + sx) * 4 + 4];
                    let d2: f32 = (0..3).map(|i| (q[i] as f32 - c[i] as f32).powi(2)).sum();
                    let sp = match dx.abs() + dy.abs() {
                        0 => 1.0,
                        1 => 0.6,
                        _ => 0.35,
                    };
                    let wt = sp * (-d2 * k).exp();
                    for i in 0..3 {
                        acc[i] += wt * q[i] as f32;
                    }
                    ws += wt;
                }
            }
            for i in 0..3 {
                orow[x * 4 + i] = (acc[i] / ws).round().clamp(0.0, 255.0) as u8;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Grain smoothing flattens a one-pixel speck on a flat field and leaves a hard edge
    /// as it was; strength 0 changes nothing.
    #[test]
    fn grain_smoothing_keeps_edges() {
        let mut img = RgbaImage::from_fn(16, 8, |x, _| if x < 8 { image::Rgba([40, 40, 40, 255]) } else { image::Rgba([220, 220, 220, 255]) });
        img.put_pixel(3, 4, image::Rgba([52, 52, 52, 255]));
        let before = img.clone();
        let mut off = img.clone();
        smooth_grain(&mut off, 0);
        assert_eq!(off, before);
        smooth_grain(&mut img, 16);
        let speck = img.get_pixel(3, 4)[0];
        assert!(speck < 48, "speck {speck} should fall towards 40");
        for y in 0..8 {
            assert_eq!(img.get_pixel(7, y)[0], 40, "dark side of the edge moved");
            assert_eq!(img.get_pixel(8, y)[0], 220, "light side of the edge moved");
        }
    }

    /// Soft threshold: no gain at or under the threshold, full gain from twice it.
    #[test]
    fn soft_threshold_ramps() {
        assert_eq!(soft_gain(3.0, 0.0), 1.0);
        assert_eq!(soft_gain(6.0, 6.0), 0.0);
        assert_eq!(soft_gain(12.0, 6.0), 1.0);
        assert!((soft_gain(9.0, 6.0) - 0.5).abs() < 1e-6);
    }

    /// Halo prevention at 50 % lands between the plain and the clamped results.
    #[test]
    fn halo_half_is_between() {
        let img = RgbaImage::from_fn(40, 8, |x, _| if x < 20 { image::Rgba([30, 30, 30, 255]) } else { image::Rgba([230, 230, 230, 255]) });
        let plain = resize_h(&img, 157, 8, 2, 0.0);
        let full = resize_h(&img, 157, 8, 2 | 0x80, 1.0);
        let half = resize_h(&img, 157, 8, 2 | 0x80, 0.5);
        let mut moved = 0;
        for x in 0..157 {
            let (p, f, hh) = (plain.get_pixel(x, 4)[0] as i32, full.get_pixel(x, 4)[0] as i32, half.get_pixel(x, 4)[0] as i32);
            assert!(hh >= p.min(f) - 1 && hh <= p.max(f) + 1, "x {x}: {hh} not between {p} and {f}");
            if p != f {
                moved += 1;
                assert!(hh != p && hh != f || (p - f).abs() <= 1, "x {x}: {hh} is not a blend of {p} and {f}");
            }
        }
        assert!(moved > 0, "the edge rang nowhere");
    }

    /// A see-through image blends into the glass: alpha 0 keeps plain glass, each step of
    /// alpha takes glass away and adds colour, and alpha 1 is no longer a jump to a solid
    /// plate (the seam the user saw on a left-to-right alpha ramp).
    #[test]
    fn image_alpha_blends_into_glass() {
        assert!(is_glass(GLASS) && glass_left(GLASS) == 255 && GLASS & 0xFF_FFFF == 0);
        let px = rgb(200, 100, 50);
        let mut last = 256;
        for a in [1, 2, 64, 128, 254] {
            let p = over_glass(GLASS, px, a);
            assert!(is_glass(p), "alpha {a} left the glass");
            let left = glass_left(p);
            assert!(left < last, "glass left must fall with alpha: {left} after {last}");
            assert!(left.abs_diff(255 - a) <= 2, "alpha {a}: left {left}");
            assert_eq!(p >> 16 & 0xFF, (200 * a + 127) / 255, "alpha {a}: red over the glass");
            last = left;
        }
        // a shadow still darkens: black at half over glass leaves half the glass, no colour
        let s = mix(GLASS, 0, 128);
        assert!(is_glass(s) && glass_left(s).abs_diff(127) <= 2 && s & 0xFF_FFFF == 0);
        // plain pixels and GPU holes are never glass
        assert!(!is_glass(rgb(255, 255, 255)) && !is_glass(HOLE));
    }

    #[test]
    fn greys_over_a_hole_stay_grey() {
        // every grey at every opacity, then a second grey over it, as a badge on the bar
        for c in 0..=255u32 {
            for a in 1..255u32 {
                let one = mix(HOLE, rgb(c, c, c), a);
                for p in [one, mix(one, rgb(255, 255, 255), 31), mix(one, rgb(16, 16, 16), 150)] {
                    let v = pm(p);
                    assert!((v[0] - v[1]).abs() < 2.1 && v[0] == v[2], "grey {c} at {a}: {v:?}");
                }
            }
        }
        // a colour keeps its own green
        let v = pm(mix(HOLE, rgb(200, 100, 50), 128));
        assert!((v[1] - 50.2).abs() <= 2.1, "{v:?}");
    }

    #[test]
    fn sharpen_edges_not_flats() {
        // left half 100, right half 150
        let mut img = RgbaImage::from_fn(64, 64, |x, _| if x < 32 { image::Rgba([100, 100, 100, 255]) } else { image::Rgba([150, 150, 150, 255]) });
        let t = std::time::Instant::now();
        sharpen(&mut img, 0.6, 1.0, 0);
        eprintln!("64x64 in {:?}", t.elapsed());
        assert_eq!(img.get_pixel(5, 5)[0], 100, "flat area unchanged");
        assert!(img.get_pixel(31, 5)[0] < 100, "dark side of the edge darker");
        assert!(img.get_pixel(32, 5)[0] > 150, "light side of the edge lighter");
        assert_eq!(img.get_pixel(32, 5)[3], 255, "alpha kept");
        let mut none = RgbaImage::from_pixel(8, 8, image::Rgba([7, 7, 7, 255]));
        sharpen(&mut none, 0.0, 1.0, 0);
        assert_eq!(none.get_pixel(3, 3)[0], 7);
    }

    #[test]
    fn shapes_past_the_edges_are_clipped() {
        // regression: a rect 8 px past the right edge panicked (range end 884 of 880)
        let mut buf = vec![0u32; 880 * 100];
        let mut c = Canvas { buf: &mut buf, w: 880, h: 100 };
        c.fill_rrect(232.0, -10.0, 656.0, 130.0, 8.0, 0xFFFFFF, 1.0);
        c.fill_rrect(-20.0, 10.0, 40.0, 40.0, 8.0, 0xFFFFFF, 1.0);
        c.stroke_rrect(860.0, 50.0, 60.0, 80.0, 8.0, 1.0, 0xFFFFFF, 1.0);
        assert_eq!(c.buf[50 * 880 + 879] & 0xFFFFFF, 0xFFFFFF);
    }

    #[test]
    fn extra_kernels_differ_from_lanczos3() {
        let img = RgbaImage::from_fn(200, 200, |x, y| image::Rgba([((x * 7) ^ (y * 3)) as u8, (x * 5) as u8, (y * 11) as u8, 255]));
        let l3 = resize(&img, 73, 73, 2);
        let diff = |o: &RgbaImage| o.as_raw().iter().zip(l3.as_raw()).map(|(a, b)| (*a as i32 - *b as i32).unsigned_abs() as u64).sum::<u64>();
        let (l4, mi) = (resize(&img, 73, 73, 5), resize(&img, 73, 73, 6));
        eprintln!("sum |diff| vs Lanczos3: Lanczos4 {}, Mitchell {}", diff(&l4), diff(&mi));
        assert!(diff(&l4) > 0 && diff(&mi) > 0);
    }

    /// Each new kernel (codes 7-16) gives its own result, and none is Lanczos3.
    #[test]
    fn new_kernels_are_distinct() {
        let img = RgbaImage::from_fn(200, 200, |x, y| image::Rgba([((x * 7) ^ (y * 3)) as u8, (x * 5) as u8, (y * 11) as u8, 255]));
        let mut outs = vec![resize(&img, 73, 73, 2).into_raw()];
        for code in 7..=16u8 {
            let o = resize(&img, 73, 73, code).into_raw();
            assert!(!outs.contains(&o), "kernel {code} repeats an earlier result");
            outs.push(o);
        }
        // enlarging too (Area enlarges as Bilinear, so it is left out)
        let big: Vec<Vec<u8>> = (8..=16u8).map(|c| resize(&img, 331, 331, c).into_raw()).collect();
        for i in 0..big.len() {
            for j in 0..i {
                assert_ne!(big[i], big[j], "kernels {} and {} enlarge the same", i + 8, j + 8);
            }
        }
    }

    /// A hard step resized with Lanczos3 rings past 0 and 255 (here: values between the
    /// two plateaus' far sides); with Clamp Ringing every output stays inside the values
    /// it reads.
    #[test]
    fn clamp_ringing_removes_overshoot() {
        let img = RgbaImage::from_fn(64, 8, |x, _| if x < 32 { image::Rgba([40, 40, 40, 255]) } else { image::Rgba([200, 200, 200, 255]) });
        let ring = resize_table(&img, 157, 8, 2);
        let clamped = resize(&img, 157, 8, 2 | 0x80);
        let span = |o: &RgbaImage| o.pixels().map(|p| p[0]).fold((255u8, 0u8), |(a, b), v| (a.min(v), b.max(v)));
        let (lo, hi) = span(&ring);
        assert!(lo < 40 && hi > 200, "Lanczos3 rings: {lo}..{hi}");
        assert_eq!(span(&clamped), (40, 200));
    }

    #[test]
    fn threshold_skips_small_steps() {
        let mut img = RgbaImage::from_fn(32, 8, |x, _| if x < 16 { image::Rgba([100, 100, 100, 255]) } else { image::Rgba([102, 102, 102, 255]) });
        sharpen(&mut img, 1.0, 1.0, 4);
        assert_eq!(img.get_pixel(15, 2)[0], 100);
        assert_eq!(img.get_pixel(16, 2)[0], 102);
    }

    #[test]
    fn sharpen_cost_1280x860() {
        let mut img = RgbaImage::from_fn(1440, 3404, |x, y| image::Rgba([(x ^ y) as u8, x as u8, y as u8, 255]));
        let t = std::time::Instant::now();
        sharpen(&mut img, 0.6, 1.0, 0);
        eprintln!("sharpen 1440x3404 sigma 1: {:?}", t.elapsed());
    }
}

/// Lanczos with a 4-lobe window: sharper than Lanczos3, with slightly more ringing.
fn lanczos4(x: f64) -> f64 {
    let sinc = |x: f64| if x == 0.0 { 1.0 } else { (x * std::f64::consts::PI).sin() / (x * std::f64::consts::PI) };
    if (-4.0..4.0).contains(&x) { sinc(x) * sinc(x / 4.0) } else { 0.0 }
}

fn ksinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        let p = x * std::f64::consts::PI;
        p.sin() / p
    }
}

/// Mitchell-Netravali cubic family, (B, C).
fn bc(x: f64, b: f64, c: f64) -> f64 {
    let a = x.abs();
    if a < 1.0 {
        ((12.0 - 9.0 * b - 6.0 * c) * a * a * a + (-18.0 + 12.0 * b + 6.0 * c) * a * a + (6.0 - 2.0 * b)) / 6.0
    } else if a < 2.0 {
        ((-b - 6.0 * c) * a * a * a + (6.0 * b + 30.0 * c) * a * a + (-12.0 * b - 48.0 * c) * a + (8.0 * b + 24.0 * c)) / 6.0
    } else {
        0.0
    }
}

/// Modified Bessel function I0, by its series (Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..40 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

/// The convolution kernel and its support (radius in source px) for a `resize` code.
/// Codes 7-16 follow GPUResize's filter reference: Area (a box; Bilinear when enlarging),
/// Parzen (B 1, C 0), Bell (quadratic B-spline), Cubic (Hermite, B 0, C 0), Notch (B 1.5,
/// C -0.25), Simon (B 0, C 0.75), Rifman (B 0, C 1), Lanczos radius 6, Kaiser (radius 3,
/// beta 4.123) and Sinc radius 2 with no window.
pub fn kernel(code: u8) -> (fn(f64) -> f64, f64) {
    fn bilinear(x: f64) -> f64 {
        (1.0 - x.abs()).max(0.0)
    }
    fn lanczos3(x: f64) -> f64 {
        if x.abs() < 3.0 { ksinc(x) * ksinc(x / 3.0) } else { 0.0 }
    }
    fn lanczos4(x: f64) -> f64 {
        if x.abs() < 4.0 { ksinc(x) * ksinc(x / 4.0) } else { 0.0 }
    }
    fn lanczos6(x: f64) -> f64 {
        if x.abs() < 6.0 { ksinc(x) * ksinc(x / 6.0) } else { 0.0 }
    }
    fn catmull(x: f64) -> f64 {
        bc(x, 0.0, 0.5)
    }
    fn mitchell(x: f64) -> f64 {
        bc(x, 1.0 / 3.0, 1.0 / 3.0)
    }
    fn area(x: f64) -> f64 {
        if x.abs() <= 0.5 { 1.0 } else { 0.0 }
    }
    fn parzen(x: f64) -> f64 {
        bc(x, 1.0, 0.0)
    }
    fn bell(x: f64) -> f64 {
        let a = x.abs();
        if a < 0.5 {
            0.75 - a * a
        } else if a < 1.5 {
            0.5 * (a - 1.5) * (a - 1.5)
        } else {
            0.0
        }
    }
    fn hermite(x: f64) -> f64 {
        bc(x, 0.0, 0.0)
    }
    fn notch(x: f64) -> f64 {
        bc(x, 1.5, -0.25)
    }
    fn simon(x: f64) -> f64 {
        bc(x, 0.0, 0.75)
    }
    fn rifman(x: f64) -> f64 {
        bc(x, 0.0, 1.0)
    }
    fn kaiser(x: f64) -> f64 {
        const BETA: f64 = 4.123;
        let t = x / 3.0;
        if t.abs() >= 1.0 {
            return 0.0;
        }
        ksinc(x) * bessel_i0(BETA * (1.0 - t * t).sqrt()) / bessel_i0(BETA)
    }
    fn sinc2(x: f64) -> f64 {
        if x.abs() < 2.0 { ksinc(x) } else { 0.0 }
    }
    match code & 0x7F {
        1 => (bilinear, 1.0),
        4 => (catmull, 2.0),
        5 => (lanczos4, 4.0),
        6 => (mitchell, 2.0),
        7 => (area, 0.5),
        8 => (parzen, 2.0),
        9 => (bell, 1.5),
        10 => (hermite, 1.0),
        11 => (notch, 2.0),
        12 => (simon, 2.0),
        13 => (rifman, 2.0),
        14 => (lanczos6, 6.0),
        15 => (kaiser, 3.0),
        16 => (sinc2, 2.0),
        _ => (lanczos3, 3.0),
    }
}

/// Codes `resize` hands to its own table convolution: the new kernels, and any code with
/// bit 7 set (Clamp Ringing).
fn uses_table(code: u8) -> bool {
    code & 0x80 != 0 || (7..=16).contains(&code)
}

/// The weight-table resize (the GPU's `resample_i`, on the processor): vertical pass, then
/// horizontal, i16 weights at the table's precision. Bit 7 of `code` clamps each output to
/// the lowest and highest value of the pixels it reads, so a sharp kernel adds no halo.
/// Colour is premultiplied by alpha for the passes, as fast_image_resize does.
/// Run `f(row index, row)` over every `row`-byte row of `out`, split across the cores.
fn par_rows(out: &mut [u8], row: usize, f: impl Fn(usize, &mut [u8]) + Sync) {
    let n = out.len() / row.max(1);
    let k = std::thread::available_parallelism().map_or(4, |v| v.get()).min(n.max(1));
    let per = n.div_ceil(k.max(1)).max(1);
    std::thread::scope(|s| {
        for (ci, chunk) in out.chunks_mut(per * row).enumerate() {
            let f = &f;
            s.spawn(move || {
                for (j, r) in chunk.chunks_mut(row).enumerate() {
                    f(ci * per + j, r);
                }
            });
        }
    });
}

pub fn resize_table(img: &RgbaImage, w: u32, h: u32, code: u8) -> RgbaImage {
    resize_table_h(img, w, h, code, 1.0)
}

/// `resize_table` with Halo prevention at `halo` (0-1) when bit 7 is set: the result moves
/// that far from the plain sum towards the range of the pixels read.
pub fn resize_table_h(img: &RgbaImage, w: u32, h: u32, code: u8, halo: f32) -> RgbaImage {
    let clamp = code & 0x80 != 0 && halo > 0.0;
    let (sw, sh) = img.dimensions();
    let alpha = img.pixels().any(|p| p[3] < 255);
    let mut cur: Vec<u8> = img.as_raw().clone();
    if alpha {
        for p in cur.chunks_exact_mut(4) {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
    let conv = |src: &[u8], stride_in: usize, taps: &[i32], prec: u32, start: i32, size: i32, off: i32, at: &dyn Fn(i32) -> usize| -> [u8; 4] {
        let half = if prec > 0 { 1i64 << (prec - 1) } else { 0 };
        let mut s = [half; 4];
        let (mut mn, mut mx) = ([255u8; 4], [0u8; 4]);
        for k in 0..size {
            let i = at(start + k);
            let wgt = taps[(off + k) as usize] as i64;
            for c in 0..4 {
                let v = src[i + c];
                s[c] += v as i64 * wgt;
                if clamp && wgt != 0 {
                    mn[c] = mn[c].min(v);
                    mx[c] = mx[c].max(v);
                }
            }
        }
        let _ = stride_in;
        let mut o = [0u8; 4];
        for c in 0..4 {
            let mut r = (s[c] >> prec).clamp(0, 255) as u8;
            if clamp && size > 0 {
                let cl = r.clamp(mn[c], mx[c]);
                r = halo_mix(r, cl, halo);
            }
            o[c] = r;
        }
        o
    };
    let (mut cw, mut ch) = (sw, sh);
    // vertical
    if h != sh {
        let (t, prec) = crate::gpu::fir_table(sh, h, code, true);
        let row = cw as usize * 4;
        let mut out = vec![0u8; row * h as usize];
        par_rows(&mut out, row, |y, orow| {
            let (start, size, off) = (t[y * 3], t[y * 3 + 1], t[y * 3 + 2]);
            for x in 0..cw as usize {
                let p = conv(&cur, row, &t, prec, start, size, off, &|i| i as usize * row + x * 4);
                orow[x * 4..x * 4 + 4].copy_from_slice(&p);
            }
        });
        cur = out;
        ch = h;
    }
    // horizontal
    if w != cw {
        let (t, prec) = crate::gpu::fir_table(cw, w, code, false);
        let (rin, rout) = (cw as usize * 4, w as usize * 4);
        let mut out = vec![0u8; rout * ch as usize];
        par_rows(&mut out, rout, |y, orow| {
            for x in 0..w as usize {
                let (start, size, off) = (t[x * 3], t[x * 3 + 1], t[x * 3 + 2]);
                let p = conv(&cur, rin, &t, prec, start, size, off, &|i| y * rin + i as usize * 4);
                orow[x * 4..x * 4 + 4].copy_from_slice(&p);
            }
        });
        cur = out;
        cw = w;
    }
    if alpha {
        for p in cur.chunks_exact_mut(4) {
            let a = p[3] as u32;
            if a > 0 {
                for c in &mut p[..3] {
                    *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
    }
    RgbaImage::from_raw(cw, ch, cur).expect("resize_table size")
}

pub fn resize(img: &RgbaImage, w: u32, h: u32, filter: u8) -> RgbaImage {
    resize_h(img, w, h, filter, 1.0)
}

/// Halo prevention between a plain result and its clamped one, rounded as the GPU's `mix`.
pub fn halo_mix(r: u8, cl: u8, halo: f32) -> u8 {
    if halo >= 1.0 {
        return cl;
    }
    (r as f32 + (cl as f32 - r as f32) * halo).round().clamp(0.0, 255.0) as u8
}

/// `resize` with Halo prevention at strength `halo` (0-1); bit 7 of `filter` turns it on.
pub fn resize_h(img: &RgbaImage, w: u32, h: u32, filter: u8, halo: f32) -> RgbaImage {
    use fast_image_resize as fr;
    let w = w.max(1);
    let h = h.max(1);
    if img.width() > 0 && img.height() > 0 {
        if let Some(o) = crate::res2d::resize(img, w, h, filter, halo) {
            return o;
        }
    }
    if uses_table(filter) && img.width() > 0 && img.height() > 0 {
        return resize_table_h(img, w, h, filter, halo);
    }
    let fallback = || image::imageops::resize(img, w, h, image::imageops::FilterType::Triangle);
    let alg = match filter {
        0 => fr::ResizeAlg::Nearest,
        1 => fr::ResizeAlg::Convolution(fr::FilterType::Bilinear),
        // Quick preview for the first frame of a large image.
        3 => fr::ResizeAlg::SuperSampling(fr::FilterType::Bilinear, 2),
        4 => fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom),
        5 => match fr::Filter::new("Lanczos4", lanczos4, 4.0) {
            Ok(f) => fr::ResizeAlg::Convolution(fr::FilterType::Custom(f)),
            Err(_) => fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3),
        },
        6 => fr::ResizeAlg::Convolution(fr::FilterType::Mitchell),
        _ => fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3),
    };
    let Ok(src) = fr::images::ImageRef::new(img.width(), img.height(), img.as_raw(), fr::PixelType::U8x4) else {
        return fallback();
    };
    let mut dst = fr::images::Image::new(w, h, fr::PixelType::U8x4);
    let mut r = fr::Resizer::new();
    if r.resize(&src, &mut dst, &fr::ResizeOptions::new().resize_alg(alg)).is_err() {
        return fallback();
    }
    RgbaImage::from_raw(w, h, dst.into_vec()).unwrap_or_else(fallback)
}


/// A slide's motion blur on the processor, as the GPU's `mblur`: each row smeared along x
/// over [-r, +r] (a box of 2r + 1 px), then a second box of r / 12 to soften the steps.
/// Glass pixels stay glass (their marker cannot hold a blended colour); in the image they
/// count as the background colour, so the smear ends inside the image, not over the glass.
/// Only rows `y0..y1` (the image's) change: a flat row stays as it is. Rows are split across
/// the processor's cores.
pub fn motion_blur(c: &mut Canvas, r: f32, y0: usize, y1: usize) {
    let r1 = r.round() as usize;
    let (y0, y1) = (y0.min(c.h), y1.min(c.h));
    if r1 < 1 || c.w < 2 || y0 >= y1 {
        return;
    }
    let r2 = ((r / 12.0).round() as usize).max(1);
    let w = c.w;
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);
    let per = (y1 - y0).div_ceil(threads);
    std::thread::scope(|sc| {
        for chunk in c.buf[y0 * w..y1 * w].chunks_mut(per * w) {
            sc.spawn(move || {
                let mut row = vec![[0u32; 3]; w];
                let mut tmp = vec![[0u32; 3]; w];
                for line in chunk.chunks_mut(w) {
                    let mut any_glass = false;
                    for (x, &p) in line.iter().enumerate() {
                        let q = if is_glass(p) {
                            any_glass = true;
                            glass_real(p)
                        } else {
                            p
                        };
                        row[x] = [q >> 16 & 255, q >> 8 & 255, q & 255];
                    }
                    box_row(&row, &mut tmp, r1);
                    box_row(&tmp, &mut row, r2);
                    for (x, p) in line.iter_mut().enumerate() {
                        if any_glass && is_glass(*p) {
                            continue;
                        }
                        let [a, b, cc] = row[x];
                        *p = rgb(a, b, cc);
                    }
                }
            });
        }
    });
}

/// One box pass of radius `r` along a row, edges clamped (running sums: O(width)).
fn box_row(src: &[[u32; 3]], dst: &mut [[u32; 3]], r: usize) {
    let w = src.len();
    let n = (2 * r + 1) as u32;
    let half = n / 2;
    let (first, last) = (src[0], src[w - 1]);
    // the window starts centred on x = 0: r copies of the first pixel, then src[0..=r]
    let mut s = [first[0] * r as u32, first[1] * r as u32, first[2] * r as u32];
    for i in 0..=r {
        let v = if i < w { src[i] } else { last };
        for k in 0..3 {
            s[k] += v[k];
        }
    }
    for x in 0..w {
        dst[x] = [(s[0] + half) / n, (s[1] + half) / n, (s[2] + half) / n];
        let add = if x + r + 1 < w { src[x + r + 1] } else { last };
        let sub = if x >= r { src[x - r] } else { first };
        for k in 0..3 {
            s[k] = s[k] + add[k] - sub[k];
        }
    }
}

#[cfg(test)]
mod motion_tests {
    use super::box_row;

    #[test]
    fn box_keeps_flat_and_spreads_a_point() {
        let flat = vec![[100u32, 50, 25]; 40];
        let mut out = vec![[0u32; 3]; 40];
        box_row(&flat, &mut out, 7);
        assert!(out.iter().all(|p| *p == [100, 50, 25]));
        let mut pt = vec![[0u32; 3]; 41];
        pt[20] = [255 * 11, 0, 0];
        let mut out = vec![[0u32; 3]; 41];
        box_row(&pt, &mut out, 5);
        assert_eq!(out.iter().filter(|p| p[0] > 0).count(), 11);
        assert_eq!(out[20][0], 255);
        assert_eq!(out[14][0], 0);
    }
}

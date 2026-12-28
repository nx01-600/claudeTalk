//! The "liquid glass" material (overlay.py: _glassify, _paint_shadow,
//! _paint_glass). The window is excluded from screen capture, so it can
//! grab what is behind itself and draw it as a slab of glass: the middle is
//! frosted (blurred, saturated, tinted) so what's on top stays readable, and
//! the rounded edge bends the light, so the backdrop shows there sharp and
//! curved, with a thin color fringe and a rim lit from the top left. The
//! finished glass is kept until the backdrop or the shape changes, so an
//! animation frame only copies it.

use super::gfx::{self, black, rounded, white, R};
use std::cell::RefCell;
use tiny_skia::{Pixmap, PixmapPaint, Transform};
use windows_sys::Win32::Graphics::Gdi::*;

pub const INSET: f32 = 16.0;
const SHADOW_OFFSET_Y: f32 = 4.0;
const SHADOW_SPREAD: u32 = 12;
/// How far in the bent edge reaches (logical px, and as a share of the
/// shorter side). Never past the corner radius: beyond it the edge's
/// direction jumps along the diagonals and would show as a crease.
const BEVEL_PX: f32 = 20.0;
const BEVEL_SHARE: f32 = 0.30;
/// At the very edge the backdrop is taken from this many bevels further in.
const BEND: f32 = 2.8;
/// Red bends this much less than green, and blue this much more.
const FRINGE: f32 = 0.03;

/// "Glass" slider 0..100 -> the material's parameters.
#[derive(Clone, Copy)]
pub struct Material {
    pub glass: f32, // 0..1
}

impl Material {
    pub fn blur_px(&self) -> i32 {
        gfx::lerp(10.0, 36.0, self.glass).round() as i32
    }
    pub fn tint_alpha(&self) -> u8 {
        gfx::lerp(90.0, 0.0, self.glass).round() as u8
    }
    pub fn saturation(&self) -> f32 {
        gfx::lerp(1.15, 1.5, self.glass)
    }
}

/// What's behind a window, ready to be drawn as glass.
pub struct Backdrop {
    /// Blurred, for the middle.
    soft: Pixmap,
    /// Almost as captured, for the edge.
    sharp: Pixmap,
    /// Finished glass by shape: a window draws two at most.
    done: RefCell<Vec<(Shape, Pixmap)>>,
}

/// rect, radius, glass and scale: with the backdrop, all the glass depends on.
type Shape = (R, f32, f32, f32);

/// Screen pixels under a physical rect, as an opaque RGBA pixmap. Only shows
/// what is behind our window because it's excluded from capture (or not yet
/// on screen).
pub fn capture(x: i32, y: i32, w: u32, h: u32) -> Option<Pixmap> {
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let mem = CreateCompatibleDC(screen);
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w as i32;
        bmi.bmiHeader.biHeight = -(h as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        let mut out = None;
        if !dib.is_null() {
            let old = SelectObject(mem, dib);
            if BitBlt(mem, 0, 0, w as i32, h as i32, screen, x, y, SRCCOPY | CAPTUREBLT) != 0 {
                let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                if let Some(mut pm) = Pixmap::new(w, h) {
                    for (d, s) in pm.data_mut().chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                    out = Some(pm);
                }
            }
            SelectObject(mem, old);
            DeleteObject(dib);
        }
        DeleteDC(mem);
        ReleaseDC(std::ptr::null_mut(), screen);
        out
    }
}

/// Separable box blur, edge-replicated, window of 2r samples
/// (numpy version in overlay.py:_box_blur).
fn box_blur(buf: &mut [f32], w: usize, h: usize, r: usize) {
    if r == 0 {
        return;
    }
    let mut tmp = vec![0.0f32; buf.len()];
    let n = 2 * r;
    let pass = |src: &[f32], dst: &mut [f32], len: usize, stride: usize, count: usize, step: usize| {
        for line in 0..count {
            let base = line * step;
            for c in 0..3 {
                let at = |i: isize| src[base + (i.clamp(0, len as isize - 1) as usize) * stride + c];
                let mut sum: f32 = (1..=n as isize).map(|k| at(k - r as isize)).sum();
                for j in 0..len {
                    dst[base + j * stride + c] = sum / n as f32;
                    // slide: add j+1+r, drop j+1-r
                    sum += at(j as isize + 1 + r as isize) - at(j as isize + 1 - r as isize);
                }
            }
        }
    };
    pass(buf, &mut tmp, h, w * 3, w, 3); // vertical: along columns
    pass(&tmp, buf, w, 3, h, w * 3); // horizontal: along rows
}

/// Capture -> glass backdrop, `top` px down in a window `height` px tall
/// (the capture may cover only a band of it).
pub fn glassify_band(raw: &Pixmap, m: Material, top: u32, height: u32) -> Backdrop {
    let place = |band: Pixmap| {
        if band.height() == height {
            return band;
        }
        let mut full = Pixmap::new(band.width(), height).unwrap();
        full.draw_pixmap(0, top as i32, band.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        full
    };
    Backdrop { soft: place(frost(raw, m)), sharp: place(soften(raw)), done: RefCell::default() }
}

pub fn glassify(raw: &Pixmap, m: Material) -> Backdrop {
    glassify_band(raw, m, 0, raw.height())
}

/// A 3x3 tent blur: the bent edge squeezes the backdrop, and small text
/// would sparkle without it.
fn soften(raw: &Pixmap) -> Pixmap {
    let (w, h) = (raw.width() as usize, raw.height() as usize);
    let src = raw.data();
    let mut out = raw.clone();
    let mut rows = vec![0u16; w * h * 4];
    for y in 0..h {
        let (up, mid, down) = (y.saturating_sub(1) * w * 4, y * w * 4, (y + 1).min(h - 1) * w * 4);
        for i in 0..w * 4 {
            rows[mid + i] = src[up + i] as u16 + 2 * src[mid + i] as u16 + src[down + i] as u16;
        }
    }
    for (row, dst) in rows.chunks_exact(w * 4).zip(out.data_mut().chunks_exact_mut(w * 4)) {
        for i in 4..(w * 4).saturating_sub(4) {
            dst[i] = ((row[i - 4] + 2 * row[i] + row[i + 4] + 8) >> 4) as u8;
        }
    }
    out
}

/// 1/3 resolution, three box passes (close to a gaussian), saturation
/// boost, darkened to 80 %, scaled back up.
fn frost(raw: &Pixmap, m: Material) -> Pixmap {
    let (w, h) = (raw.width() as usize, raw.height() as usize);
    let (sw, sh) = ((w / 3).max(1), (h / 3).max(1));
    let src = raw.data();
    let mut small = vec![0.0f32; sw * sh * 3];
    for y in 0..sh {
        for x in 0..sw {
            let (mut acc, mut n) = ([0.0f32; 3], 0.0f32);
            for yy in y * h / sh..((y + 1) * h / sh).max(y * h / sh + 1) {
                for xx in x * w / sw..((x + 1) * w / sw).max(x * w / sw + 1) {
                    let i = (yy.min(h - 1) * w + xx.min(w - 1)) * 4;
                    for c in 0..3 {
                        acc[c] += src[i + c] as f32;
                    }
                    n += 1.0;
                }
            }
            for c in 0..3 {
                small[(y * sw + x) * 3 + c] = acc[c] / n;
            }
        }
    }
    let r = (m.blur_px() / 3).max(1) as usize;
    for _ in 0..3 {
        box_blur(&mut small, sw, sh, r);
    }
    let sat = m.saturation();
    for px in small.chunks_exact_mut(3) {
        let gray = 0.299 * px[0] + 0.587 * px[1] + 0.114 * px[2];
        for c in px.iter_mut() {
            *c = ((gray + (*c - gray) * sat) * 0.8).clamp(0.0, 255.0).trunc();
        }
    }
    // bilinear back up to full size
    let mut out = Pixmap::new(w as u32, h as u32).unwrap();
    let d = out.data_mut();
    for y in 0..h {
        let fy = ((y as f32 + 0.5) * sh as f32 / h as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let (y0, ty) = (fy.floor() as usize, fy - fy.floor());
        let y1 = (y0 + 1).min(sh - 1);
        for x in 0..w {
            let fx = ((x as f32 + 0.5) * sw as f32 / w as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let (x0, tx) = (fx.floor() as usize, fx - fx.floor());
            let x1 = (x0 + 1).min(sw - 1);
            let i = (y * w + x) * 4;
            for c in 0..3 {
                let p = |yy: usize, xx: usize| small[(yy * sw + xx) * 3 + c];
                let top = p(y0, x0) + (p(y0, x1) - p(y0, x0)) * tx;
                let bot = p(y1, x0) + (p(y1, x1) - p(y1, x0)) * tx;
                d[i + c] = (top + (bot - top) * ty).round() as u8;
            }
            d[i + 3] = 255;
        }
    }
    out
}

/// A cheap fingerprint of a capture, to skip re-blurring an unchanged one.
pub fn fingerprint(pm: &Pixmap) -> u64 {
    let d = pm.data();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in d.chunks(4).step_by(7) {
        h ^= u32::from_le_bytes([chunk[0], chunk[1], chunk[2], 0]) as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Distance to the edge of a rounded rect centered on the origin (negative
/// inside), and the direction out of it.
fn edge(x: f32, y: f32, hw: f32, hh: f32, r: f32) -> (f32, f32, f32) {
    let (qx, qy) = (x.abs() - hw + r, y.abs() - hh + r);
    if qx > 0.0 && qy > 0.0 {
        let len = qx.hypot(qy).max(1e-6);
        (len - r, (qx / len).copysign(x), (qy / len).copysign(y))
    } else if qx > qy {
        (qx - r, 1f32.copysign(x), 0.0)
    } else {
        (qy - r, 0.0, 1f32.copysign(y))
    }
}

/// The soft shadow under the shape, on a transparent window: a stack of
/// faint shapes, each a little larger, summed by distance.
fn shadow(pm: &mut Pixmap, rect: R, radius: f32, s: f32) {
    let n = SHADOW_SPREAD;
    let at = |dist: f32| {
        let light: f32 = (0..=n)
            .map(|k| {
                let t = (n - k) as f32 / n as f32;
                let alpha = ((60.0 * t * t / 3.0) as u8 + 1) as f32 / 255.0;
                1.0 - alpha * (k as f32 * s + 0.5 - dist).clamp(0.0, 1.0)
            })
            .product();
        ((1.0 - light) * 255.0).round() as u8
    };
    // by half pixels, from the edge outwards
    let table: Vec<u8> = (0..=(2.0 * (n as f32 * s + 1.0)) as usize).map(|i| at(i as f32 / 2.0)).collect();
    let (hw, hh) = (rect.w * s / 2.0, rect.h * s / 2.0);
    let (cx, cy) = (rect.cx() * s, (rect.cy() + SHADOW_OFFSET_Y) * s);
    let r = (radius * s).min(hw).min(hh);
    let w = pm.width() as usize;
    for (i, px) in pm.data_mut().chunks_exact_mut(4).enumerate() {
        let (dist, ..) = edge((i % w) as f32 + 0.5 - cx, (i / w) as f32 + 0.5 - cy, hw, hh, r);
        px[3] = table.get((dist.max(0.0) * 2.0).round() as usize).copied().unwrap_or(0);
    }
}

/// One channel, bilinear, edge-replicated. (x, y) in pixel centers.
fn sample(data: &[u8], w: usize, h: usize, x: f32, y: f32, c: usize) -> f32 {
    let (x, y) = (x.clamp(0.0, (w - 1) as f32), y.clamp(0.0, (h - 1) as f32));
    let (x0, y0) = (x as usize, y as usize);
    let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
    let p = |yy: usize, xx: usize| data[(yy * w + xx) * 4 + c] as f32;
    let (tx, ty) = (x - x0 as f32, y - y0 as f32);
    let top = gfx::lerp(p(y0, x0), p(y0, x1), tx);
    gfx::lerp(top, gfx::lerp(p(y1, x0), p(y1, x1), tx), ty)
}

/// The slab itself, over a transparent window: shadow, frosted middle, bent
/// edge and lit rim.
fn slab(bg: &Backdrop, rect: R, radius: f32, m: Material, s: f32) -> Pixmap {
    let (w, h) = (bg.soft.width() as usize, bg.soft.height() as usize);
    let mut out = Pixmap::new(w as u32, h as u32).unwrap();
    shadow(&mut out, rect, radius, s);
    let (hw, hh) = (rect.w * s / 2.0, rect.h * s / 2.0);
    let (cx, cy) = (rect.cx() * s, rect.cy() * s);
    let r = (radius * s).min(hw).min(hh);
    let bevel = (BEVEL_PX * s).min(2.0 * hw.min(hh) * BEVEL_SHARE).min(r).max(1.0);
    let bend = BEND * bevel * gfx::lerp(0.4, 1.0, m.glass);
    let veil = 1.0 - m.tint_alpha() as f32 / 255.0;
    let sat = m.saturation();
    let (soft, sharp) = (bg.soft.data(), bg.sharp.data());
    let xs = ((cx - hw).floor().max(0.0) as usize)..((cx + hw).ceil() as usize).min(w);
    let ys = ((cy - hh).floor().max(0.0) as usize)..((cy + hh).ceil() as usize).min(h);
    let d = out.data_mut();
    for y in ys {
        for x in xs.clone() {
            let (dist, nx, ny) = edge(x as f32 + 0.5 - cx, y as f32 + 0.5 - cy, hw, hh, r);
            let cover = (0.5 - dist).clamp(0.0, 1.0);
            if cover == 0.0 {
                continue;
            }
            let i = (y * w + x) * 4;
            let mut px = [0, 1, 2].map(|c| soft[i + c] as f32 * veil);
            // 1 at the edge, 0 where the flat middle begins
            let t = (1.0 + dist / bevel).clamp(0.0, 1.0);
            if t > 0.0 {
                // a quarter-circle profile: steeper, so more bent, near the edge
                let pull = (1.0 - (1.0 - t * t).sqrt()) * bend;
                let at = |k: f32, c: usize| sample(sharp, w, h, x as f32 - nx * pull * k, y as f32 - ny * pull * k, c);
                let bent = [at(1.0 - FRINGE, 0), at(1.0, 1), at(1.0 + FRINGE, 2)];
                let gray = 0.299 * bent[0] + 0.587 * bent[1] + 0.114 * bent[2];
                let k = (t * 1.25).min(1.0);
                let k = k * k * (3.0 - 2.0 * k);
                // light from the top left, and a little out the far side
                let facing = (nx + ny) * -std::f32::consts::FRAC_1_SQRT_2;
                let lit = facing.max(0.0).powi(3) + 0.8 * (-facing).max(0.0).powi(3);
                let depth = (-dist).max(0.0) / (0.9 * s);
                let rim = 0.8 * (0.3 + 0.7 * lit) * (-depth * depth).exp() + 0.12 * lit * t * t * t;
                for (p, b) in px.iter_mut().zip(bent) {
                    let b = ((gray + (b - gray) * sat) * 0.8 * veil.sqrt()).clamp(0.0, 255.0);
                    *p = gfx::lerp(*p, b, k);
                    *p += (255.0 - *p) * rim;
                }
            }
            for (c, p) in px.into_iter().chain([255.0]).enumerate() {
                d[i + c] = gfx::lerp(d[i + c] as f32, p, cover).round() as u8;
            }
        }
    }
    out
}

/// The whole material for a rounded shape at `rect` (logical px, scaled by
/// `s`). `bg` is the glassified backdrop, full window size in physical px.
pub fn paint_glass(pm: &mut Pixmap, rect: R, radius: f32, bg: Option<&Backdrop>, m: Material, s: f32) {
    let Some(bg) = bg else {
        // nothing captured: a plain dark shape
        let ts = Transform::from_scale(s, s);
        let shape = rounded(rect, radius);
        gfx::fill(pm, &shape, black(235), ts);
        return gfx::stroke(pm, &shape, white(120), 1.0, false, ts);
    };
    let key = (rect, radius, m.glass, s);
    let mut done = bg.done.borrow_mut();
    if !done.iter().any(|(k, _)| *k == key) {
        if done.len() == 2 {
            done.remove(0); // the shape is changing size: keep the last ones
        }
        done.push((key, slab(bg, rect, radius, m, s)));
    }
    let (_, glass) = done.iter().find(|(k, _)| *k == key).unwrap();
    pm.draw_pixmap(0, 0, glass.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Left half red, right half blue; a wide pill in the middle.
    fn two_colors() -> (Backdrop, R, Material) {
        let mut raw = Pixmap::new(240, 80).unwrap();
        for (i, px) in raw.data_mut().chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(if i % 240 < 30 { &[255, 0, 0, 255] } else { &[0, 0, 255, 255] });
        }
        let m = Material { glass: 0.6 };
        (glassify(&raw, m), R::new(20.0, 12.0, 200.0, 56.0), m)
    }

    #[test]
    fn edge_bends_the_backdrop_and_the_corners_stay_clear() {
        let (bg, rect, m) = two_colors();
        let mut pm = Pixmap::new(240, 80).unwrap();
        paint_glass(&mut pm, rect, 28.0, Some(&bg), m, 1.0);
        // 3 px in from the left edge the raw backdrop is red, but the glass
        // shows what is further inside: blue
        let p = pm.pixel(23, 40).unwrap();
        assert!(p.blue() > p.red(), "{p:?}");
        assert_eq!(pm.pixel(120, 40).unwrap().alpha(), 255);
        assert!(pm.pixel(21, 13).unwrap().alpha() < 128, "outside the rounded corner");
    }

    #[test]
    fn finished_glass_is_reused_until_the_shape_changes() {
        let (bg, rect, m) = two_colors();
        let mut pm = Pixmap::new(240, 80).unwrap();
        paint_glass(&mut pm, rect, 28.0, Some(&bg), m, 1.0);
        let mut again = Pixmap::new(240, 80).unwrap();
        paint_glass(&mut again, rect, 28.0, Some(&bg), m, 1.0);
        assert_eq!(bg.done.borrow().len(), 1);
        assert_eq!(pm.data(), again.data());
        for w in 100..110 {
            paint_glass(&mut pm, R::new(20.0, 12.0, w as f32, 56.0), 28.0, Some(&bg), m, 1.0);
        }
        assert_eq!(bg.done.borrow().len(), 2);
    }

    #[test]
    fn box_blur_is_two_dimensional() {
        let (w, h) = (31usize, 21usize);
        let mut buf = vec![0.0f32; w * h * 3];
        buf[(10 * w + 15) * 3] = 1000.0;
        for _ in 0..3 {
            box_blur(&mut buf, w, h, 2);
        }
        let at = |x: usize, y: usize| buf[(y * w + x) * 3];
        assert!((at(15, 13) - at(18, 10)).abs() < 1e-3, "{} vs {}", at(15, 13), at(18, 10));
        assert!(at(15, 13) > 0.0);
        let total: f32 = buf.chunks(3).map(|p| p[0]).sum();
        assert!((total - 1000.0).abs() < 1.0);
    }

    #[test]
    fn box_blur_matches_numpy_window() {
        // one channel spread over 3: a single bright pixel in a row of 7
        let (w, h, r) = (7usize, 1usize, 1usize);
        let mut buf = vec![0.0f32; w * h * 3];
        buf[3 * 3] = 90.0;
        let mut row = buf.clone();
        box_blur(&mut row, w, h, r);
        // window of 2r = 2 samples: offsets (j-r+1 .. j+r) = (j, j+1)
        let got: Vec<f32> = row.chunks(3).map(|p| p[0]).collect();
        assert_eq!(got, vec![0.0, 0.0, 45.0, 45.0, 0.0, 0.0, 0.0]);
    }
}

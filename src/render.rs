//! Software rasterizer for recorded Canvas/GL draw ops.
//!
//! The interpreter records what a game's `onDraw` (or GL renderer) asked
//! for; the GUI paints those ops with egui, and the CLI `play` command
//! rasterizes them here into a PNG. Text is drawn as placeholder glyph
//! boxes in this path (the GUI paints real text); everything else is
//! filled/stroked shapes with straight alpha compositing.

use crate::runtime::DrawOp;
use image::{Rgba, RgbaImage};

fn argb(c: u32) -> Rgba<u8> {
    Rgba([
        ((c >> 16) & 0xff) as u8,
        ((c >> 8) & 0xff) as u8,
        (c & 0xff) as u8,
        ((c >> 24) & 0xff) as u8,
    ])
}

fn blend(img: &mut RgbaImage, x: i32, y: i32, col: Rgba<u8>) {
    let (w, h) = (img.width() as i32, img.height() as i32);
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let px = img.get_pixel_mut(x as u32, y as u32);
    let a = col[3] as f32 / 255.0;
    if a >= 1.0 {
        *px = col;
        return;
    }
    for i in 0..3 {
        px[i] = (col[i] as f32 * a + px[i] as f32 * (1.0 - a)) as u8;
    }
    px[3] = 255;
}

fn disc(img: &mut RgbaImage, cx: f32, cy: f32, r: f32, col: Rgba<u8>) {
    let r = r.max(0.5);
    let (x0, x1) = ((cx - r).floor() as i32, (cx + r).ceil() as i32);
    let (y0, y1) = ((cy - r).floor() as i32, (cy + r).ceil() as i32);
    for y in y0..=y1 {
        for x in x0..=x1 {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            if dx * dx + dy * dy <= r * r {
                blend(img, x, y, col);
            }
        }
    }
}

fn line(img: &mut RgbaImage, x1: f32, y1: f32, x2: f32, y2: f32, col: Rgba<u8>, width: f32) {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt().max(0.001);
    let steps = (len * 2.0).ceil() as i32;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        disc(img, x1 + dx * t, y1 + dy * t, width / 2.0, col);
    }
}

fn rect(img: &mut RgbaImage, x1: f32, y1: f32, x2: f32, y2: f32, col: Rgba<u8>, style: i32, sw: f32) {
    let (x1, x2) = (x1.min(x2), x1.max(x2));
    let (y1, y2) = (y1.min(y2), y1.max(y2));
    if style == 1 {
        // STROKE
        let w = sw.max(1.0);
        line(img, x1, y1, x2, y1, col, w);
        line(img, x2, y1, x2, y2, col, w);
        line(img, x2, y2, x1, y2, col, w);
        line(img, x1, y2, x1, y1, col, w);
    } else {
        for y in y1.floor() as i32..=y2.ceil() as i32 {
            for x in x1.floor() as i32..=x2.ceil() as i32 {
                blend(img, x, y, col);
            }
        }
    }
}

/// Rasterize `ops` into an RGBA image of the given size.
pub fn render_ops(ops: &[DrawOp], width: u32, height: u32, bg: (u8, u8, u8)) -> RgbaImage {
    let mut img = RgbaImage::from_pixel(width, height, Rgba([bg.0, bg.1, bg.2, 255]));
    for op in ops {
        // Defensive: a malformed op (NaN/huge coords from a modelling
        // gap upstream) must never hang the rasterizer.
        let sane = match op {
            DrawOp::Color(_) => true,
            DrawOp::Rect { x1, y1, x2, y2, .. } => [x1, y1, x2, y2].iter().all(|v| v.is_finite() && v.abs() < 100_000.0),
            DrawOp::Circle { cx, cy, r, .. } => [cx, cy, r].iter().all(|v| v.is_finite() && v.abs() < 100_000.0),
            DrawOp::Line { x1, y1, x2, y2, .. } => [x1, y1, x2, y2].iter().all(|v| v.is_finite() && v.abs() < 100_000.0),
            DrawOp::Text { x, y, size, .. } => x.is_finite() && y.is_finite() && size.is_finite() && x.abs() < 100_000.0 && y.abs() < 100_000.0,
            DrawOp::Path { pts, .. } => pts.iter().all(|(x, y)| x.is_finite() && y.is_finite() && x.abs() < 100_000.0 && y.abs() < 100_000.0),
            DrawOp::Bitmap { x, y, w, h, .. } => [x, y, w, h].iter().all(|v| v.is_finite() && v.abs() < 100_000.0),
        };
        if !sane {
            continue;
        }
        match *op {
            DrawOp::Color(c) => {
                let col = argb(c);
                for px in img.pixels_mut() {
                    *px = col;
                }
            }
            DrawOp::Rect { x1, y1, x2, y2, color, style, stroke_width } => {
                rect(&mut img, x1, y1, x2, y2, argb(color), style, stroke_width);
            }
            DrawOp::Circle { cx, cy, r, color, style, stroke_width } => {
                let col = argb(color);
                if style == 1 {
                    let steps = ((2.0 * std::f32::consts::PI * r) * 2.0).ceil() as i32;
                    for i in 0..=steps.max(1) {
                        let a = i as f32 / steps.max(1) as f32 * 2.0 * std::f32::consts::PI;
                        disc(&mut img, cx + a.cos() * r, cy + a.sin() * r, stroke_width / 2.0, col);
                    }
                } else {
                    disc(&mut img, cx, cy, r, col);
                }
            }
            DrawOp::Line { x1, y1, x2, y2, color, stroke_width } => {
                line(&mut img, x1, y1, x2, y2, argb(color), stroke_width);
            }
            DrawOp::Path { ref pts, color, style, stroke_width } => {
                let col = argb(color);
                if style == 0 && pts.len() >= 3 {
                    // Even-odd polygon fill over the bounding box.
                    let minx = pts.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
                    let maxx = pts.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max);
                    let miny = pts.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
                    let maxy = pts.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max);
                    for yy in miny.floor() as i32..=maxy.ceil() as i32 {
                        for xx in minx.floor() as i32..=maxx.ceil() as i32 {
                            let (px, py) = (xx as f32 + 0.5, yy as f32 + 0.5);
                            let mut inside = false;
                            let mut j = pts.len() - 1;
                            for i in 0..pts.len() {
                                let (xi, yi) = pts[i];
                                let (xj, yj) = pts[j];
                                if (yi > py) != (yj > py)
                                    && px < (xj - xi) * (py - yi) / (yj - yi) + xi
                                {
                                    inside = !inside;
                                }
                                j = i;
                            }
                            if inside {
                                blend(&mut img, xx, yy, col);
                            }
                        }
                    }
                }
                for w in pts.windows(2) {
                    line(&mut img, w[0].0, w[0].1, w[1].0, w[1].1, col, stroke_width.max(1.0));
                }
            }
            DrawOp::Text { x, y, ref text, color, size } => {
                // Placeholder glyph boxes (the GUI paints real glyphs).
                let col = argb(color);
                let cw = (size * 0.62).max(2.0);
                let ch = size.max(2.0);
                for (i, ch_done) in text.chars().enumerate() {
                    if ch_done == ' ' {
                        continue;
                    }
                    let gx = x + i as f32 * cw;
                    rect(&mut img, gx, y - ch, gx + cw * 0.8, y, col, 0, 1.0);
                }
            }
            DrawOp::Bitmap { x, y, w, h, color } => {
                // No decoded pixels in this path: tinted placeholder.
                let mut col = argb(color);
                col[3] = 160;
                rect(&mut img, x, y, x + w, y + h, col, 1, 2.0);
                line(&mut img, x, y, x + w, y + h, col, 1.0);
            }
        }
    }
    img
}

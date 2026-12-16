use crate::icons::RgbaThumb;
use ab_glyph::{Font, FontArc, PxScale, ScaleFont};

pub const CARD_W: i32 = 308;
pub const CARD_H: i32 = 220;
pub const CARD_GAP: i32 = 16;
pub const THUMB_W: u32 = 284;
pub const THUMB_H: u32 = 160;
pub const OUTER_PAD_X: i32 = 24;
pub const OUTER_PAD_TOP: i32 = 22;
pub const OUTER_PAD_BOT: i32 = 44;
pub const MAX_COLS: usize = 4;
pub const MAX_CARDS: usize = 12;

pub struct CardView<'a> {
    pub title: &'a str,
    pub app_name: &'a str,
    pub is_minimized: bool,
    pub icon: &'a RgbaThumb,
    pub thumb: Option<&'a RgbaThumb>,
    pub big_icon: &'a RgbaThumb,
}

#[derive(Clone, Copy, Debug)]
pub struct CardRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[inline]
pub fn close_button_rect(card: &CardRect) -> CardRect {
    CardRect {
        x: card.x + card.w - 34,
        y: card.y + 8,
        w: 24,
        h: 24,
    }
}

pub struct LayoutMetrics {
    pub surf_w: u32,
    pub surf_h: u32,
    pub cols: usize,
    pub cards: Vec<CardRect>,
}

pub fn compute_layout(count: usize) -> LayoutMetrics {
    let n = count.clamp(1, MAX_CARDS);
    let cols = n.min(MAX_COLS);
    let rows = (n + cols - 1) / cols;

    let grid_w = (cols as i32) * CARD_W + ((cols as i32) - 1) * CARD_GAP;
    let grid_h = (rows as i32) * CARD_H + ((rows as i32) - 1) * CARD_GAP;
    let surf_w = (grid_w + OUTER_PAD_X * 2).max(380) as u32;
    let surf_h = (grid_h + OUTER_PAD_TOP + OUTER_PAD_BOT) as u32;

    let mut cards = Vec::with_capacity(n);
    for idx in 0..n {
        let r = idx / cols;
        let c = idx % cols;
        let items_in_row = if r == rows - 1 {
            let rem = n % cols;
            if rem == 0 { cols } else { rem }
        } else {
            cols
        };
        let row_w = (items_in_row as i32) * CARD_W + ((items_in_row as i32) - 1) * CARD_GAP;
        let row_x0 = ((surf_w as i32) - row_w) / 2;
        let x = row_x0 + (c as i32) * (CARD_W + CARD_GAP);
        let y = OUTER_PAD_TOP + (r as i32) * (CARD_H + CARD_GAP);
        cards.push(CardRect {
            x,
            y,
            w: CARD_W,
            h: CARD_H,
        });
    }

    LayoutMetrics {
        surf_w,
        surf_h,
        cols,
        cards,
    }
}

pub fn load_system_font() -> Option<FontArc> {
    let candidates = [
        "/usr/share/fonts/truetype/noto/NotoSans-Medium.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ];
    for p in candidates {
        if let Ok(bytes) = std::fs::read(p) {
            if let Ok(f) = FontArc::try_from_vec(bytes) {
                return Some(f);
            }
        }
    }
    None
}

#[inline]
fn sdf_rounded_rect(px: f32, py: f32, rx: f32, ry: f32, rw: f32, rh: f32, radius: f32) -> f32 {
    let cx = rx + rw * 0.5;
    let cy = ry + rh * 0.5;
    let hx = rw * 0.5 - radius;
    let hy = rh * 0.5 - radius;
    let dx = (px - cx).abs() - hx;
    let dy = (py - cy).abs() - hy;
    let outside = dx.max(0.0).hypot(dy.max(0.0));
    let inside = dx.max(dy).min(0.0);
    outside + inside - radius
}

/// Blend straight `(r, g, b, a)` over a **pre-multiplied BGRA8** (`Argb8888` LE) destination pixel.
#[inline]
fn blend_premul_bgra(dst: &mut [u8], r: u8, g: u8, b: u8, a_f: f32) {
    let a = a_f.clamp(0.0, 1.0);
    if a <= 0.001 {
        return;
    }
    let inv = 1.0 - a;
    let pb = (b as f32) * a;
    let pg = (g as f32) * a;
    let pr = (r as f32) * a;
    let pa = 255.0 * a;
    dst[0] = (pb + (dst[0] as f32) * inv).clamp(0.0, 255.0) as u8;
    dst[1] = (pg + (dst[1] as f32) * inv).clamp(0.0, 255.0) as u8;
    dst[2] = (pr + (dst[2] as f32) * inv).clamp(0.0, 255.0) as u8;
    dst[3] = (pa + (dst[3] as f32) * inv).clamp(0.0, 255.0) as u8;
}

fn fill_and_stroke_rrect(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: f32,
    fill: (u8, u8, u8, f32),
    border: Option<((u8, u8, u8, f32), f32)>,
) {
    let pad = 3;
    let x0 = (x - pad).max(0);
    let y0 = (y - pad).max(0);
    let x1 = (x + w + pad).min(bw as i32);
    let y1 = (y + h as i32 + pad).min(bh as i32);

    let rx = x as f32;
    let ry = y as f32;
    let rw = w as f32;
    let rh = h as f32;

    for py in y0..y1 {
        for px in x0..x1 {
            let d = sdf_rounded_rect(px as f32 + 0.5, py as f32 + 0.5, rx, ry, rw, rh, radius);
            let fill_cov = (0.5 - d).clamp(0.0, 1.0);
            let idx = (((py as u32) * bw + (px as u32)) * 4) as usize;
            if fill_cov > 0.0 && fill.3 > 0.0 {
                blend_premul_bgra(&mut buf[idx..idx + 4], fill.0, fill.1, fill.2, fill.3 * fill_cov);
            }
            if let Some((bcol, bthick)) = border {
                // Inner/centered border band around d in [-bthick, 0]
                let outer_cov = (0.5 - d).clamp(0.0, 1.0);
                let inner_cov = (0.5 - (d + bthick)).clamp(0.0, 1.0);
                let ring_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
                if ring_cov > 0.0 {
                    blend_premul_bgra(&mut buf[idx..idx + 4], bcol.0, bcol.1, bcol.2, bcol.3 * ring_cov);
                }
            }
        }
    }
}

fn blit_rgba_clipped_rrect(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    src: &RgbaThumb,
    dx: i32,
    dy: i32,
    clip: Option<(i32, i32, i32, i32, f32)>,
) {
    for sy in 0..src.h as i32 {
        let py = dy + sy;
        if py < 0 || py >= bh as i32 {
            continue;
        }
        for sx in 0..src.w as i32 {
            let px = dx + sx;
            if px < 0 || px >= bw as i32 {
                continue;
            }
            let mut mask = 1.0f32;
            if let Some((cx, cy, cw, ch, rad)) = clip {
                let d = sdf_rounded_rect(
                    px as f32 + 0.5,
                    py as f32 + 0.5,
                    cx as f32,
                    cy as f32,
                    cw as f32,
                    ch as f32,
                    rad,
                );
                mask = (0.5 - d).clamp(0.0, 1.0);
                if mask <= 0.0 {
                    continue;
                }
            }
            let sidx = (((sy as u32) * src.w + (sx as u32)) * 4) as usize;
            let didx = (((py as u32) * bw + (px as u32)) * 4) as usize;
            let sa = (src.rgba[sidx + 3] as f32 / 255.0) * mask;
            blend_premul_bgra(
                &mut buf[didx..didx + 4],
                src.rgba[sidx],
                src.rgba[sidx + 1],
                src.rgba[sidx + 2],
                sa,
            );
        }
    }
}

fn measure_text(font: &FontArc, text: &str, px_size: f32) -> f32 {
    let sf = font.as_scaled(PxScale::from(px_size));
    let mut w = 0.0f32;
    let mut prev = None;
    for ch in text.chars() {
        let gid = sf.glyph_id(ch);
        if let Some(p) = prev {
            w += sf.kern(p, gid);
        }
        w += sf.h_advance(gid);
        prev = Some(gid);
    }
    w
}

fn draw_text_ellipsized(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    font: &FontArc,
    text: &str,
    x: f32,
    baseline_y: f32,
    px_size: f32,
    max_w: f32,
    col: (u8, u8, u8, f32),
) {
    let scale = PxScale::from(px_size);
    let sf = font.as_scaled(scale);
    let ell_w = measure_text(font, "…", px_size);

    let display: String = if measure_text(font, text, px_size) <= max_w {
        text.to_string()
    } else {
        let mut acc = String::new();
        for ch in text.chars() {
            let mut next = acc.clone();
            next.push(ch);
            if measure_text(font, &next, px_size) + ell_w > max_w {
                break;
            }
            acc = next;
        }
        acc.push('…');
        acc
    };

    let mut pen_x = x;
    let mut prev = None;
    for ch in display.chars() {
        let gid = sf.glyph_id(ch);
        if let Some(p) = prev {
            pen_x += sf.kern(p, gid);
        }
        let glyph = gid.with_scale_and_position(scale, ab_glyph::point(pen_x, baseline_y));
        pen_x += sf.h_advance(gid);
        prev = Some(gid);

        if let Some(outlined) = font.outline_glyph(glyph) {
            let bb = outlined.px_bounds();
            outlined.draw(|ox, oy, cov| {
                let px = bb.min.x as i32 + ox as i32;
                let py = bb.min.y as i32 + oy as i32;
                if px >= 0 && py >= 0 && (px as u32) < bw && (py as u32) < bh {
                    let didx = (((py as u32) * bw + (px as u32)) * 4) as usize;
                    blend_premul_bgra(&mut buf[didx..didx + 4], col.0, col.1, col.2, col.3 * cov);
                }
            });
        }
    }
}

#[inline]
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let vx = bx - ax;
    let vy = by - ay;
    let wx = px - ax;
    let wy = py - ay;
    let len2 = (vx * vx + vy * vy).max(1e-6);
    let t = ((wx * vx + wy * vy) / len2).clamp(0.0, 1.0);
    (px - (ax + t * vx)).hypot(py - (ay + t * vy))
}

fn draw_close_x_glyph(
    buf: &mut [u8],
    bw: u32,
    bh: u32,
    btn: &CardRect,
    col: (u8, u8, u8, f32),
) {
    let cx = btn.x as f32 + btn.w as f32 * 0.5;
    let cy = btn.y as f32 + btn.h as f32 * 0.5;
    let arm = 4.6f32;
    let half_stroke = 0.92f32;

    let x0 = btn.x.max(0);
    let y0 = btn.y.max(0);
    let x1 = (btn.x + btn.w).min(bw as i32);
    let y1 = (btn.y + btn.h).min(bh as i32);

    for py in y0..y1 {
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let fy = py as f32 + 0.5;
            let d1 = dist_to_segment(fx, fy, cx - arm, cy - arm, cx + arm, cy + arm);
            let d2 = dist_to_segment(fx, fy, cx - arm, cy + arm, cx + arm, cy - arm);
            let d = d1.min(d2);
            let cov = (half_stroke + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                let didx = (((py as u32) * bw + (px as u32)) * 4) as usize;
                blend_premul_bgra(&mut buf[didx..didx + 4], col.0, col.1, col.2, col.3 * cov);
            }
        }
    }
}

/// Render the full Windows-11-style Alt-Tab HUD into a pre-multiplied BGRA (`Argb8888` LE) buffer.
pub fn render_hud_premul_bgra(
    buf: &mut [u8],
    layout: &LayoutMetrics,
    cards: &[CardView<'_>],
    selected: usize,
    hovered: Option<usize>,
    hovered_close: Option<usize>,
    font: Option<&FontArc>,
) {
    buf.fill(0);
    let bw = layout.surf_w;
    let bh = layout.surf_h;

    // 1. Frosted obsidian glass backdrop panel
    fill_and_stroke_rrect(
        buf,
        bw,
        bh,
        2,
        2,
        bw as i32 - 4,
        bh as i32 - 4,
        18.0,
        (16, 20, 29, 0.94),
        Some(((255, 255, 255, 0.15), 1.5)),
    );

    // 2. Render each window card
    for (idx, (rect, card)) in layout.cards.iter().zip(cards.iter()).enumerate() {
        let is_sel = idx == selected;
        let is_hov = hovered == Some(idx) && !is_sel;

        if is_sel {
            // Soft outer electric-blue glow halo
            fill_and_stroke_rrect(
                buf,
                bw,
                bh,
                rect.x - 3,
                rect.y - 3,
                rect.w + 6,
                rect.h + 6,
                16.0,
                (56, 189, 248, 0.14),
                None,
            );
        }

        let (fill, border) = if is_sel {
            ((38, 52, 79, 0.96), Some(((56, 189, 248, 1.0), 2.5)))
        } else if is_hov {
            ((33, 41, 58, 0.90), Some(((148, 163, 184, 0.42), 1.5)))
        } else {
            ((25, 31, 44, 0.80), Some(((255, 255, 255, 0.08), 1.0)))
        };

        fill_and_stroke_rrect(buf, bw, bh, rect.x, rect.y, rect.w, rect.h, 13.0, fill, border);

        // Header icon (24x24) + title
        let ix = rect.x + 12;
        let iy = rect.y + 10;
        blit_rgba_clipped_rrect(buf, bw, bh, card.icon, ix, iy, None);

        let mut max_title_w = (rect.w - 82) as f32;
        if card.is_minimized {
            max_title_w -= 42.0;
            let pill_x = rect.x + rect.w - 76;
            let pill_y = rect.y + 11;
            fill_and_stroke_rrect(
                buf,
                bw,
                bh,
                pill_x,
                pill_y,
                36,
                19,
                6.0,
                (245, 158, 11, 0.20),
                Some(((245, 158, 11, 0.65), 1.0)),
            );
            if let Some(f) = font {
                draw_text_ellipsized(
                    buf,
                    bw,
                    bh,
                    f,
                    "MIN",
                    (pill_x + 7) as f32,
                    (pill_y + 14) as f32,
                    11.5,
                    30.0,
                    (251, 191, 36, 0.98),
                );
            }
        }

        // Windows-11-style per-card close button (`×`) in top-right corner
        let cbtn = close_button_rect(rect);
        let is_close_hov = hovered_close == Some(idx);
        if is_close_hov {
            fill_and_stroke_rrect(
                buf,
                bw,
                bh,
                cbtn.x,
                cbtn.y,
                cbtn.w,
                cbtn.h,
                6.0,
                (220, 38, 38, 0.96),
                Some(((248, 113, 113, 0.95), 1.0)),
            );
            draw_close_x_glyph(buf, bw, bh, &cbtn, (255, 255, 255, 1.0));
        } else if is_sel || is_hov {
            fill_and_stroke_rrect(
                buf,
                bw,
                bh,
                cbtn.x,
                cbtn.y,
                cbtn.w,
                cbtn.h,
                6.0,
                (255, 255, 255, 0.09),
                Some(((255, 255, 255, 0.16), 1.0)),
            );
            draw_close_x_glyph(buf, bw, bh, &cbtn, (226, 232, 240, 0.92));
        } else {
            draw_close_x_glyph(buf, bw, bh, &cbtn, (148, 163, 184, 0.44));
        }

        if let Some(f) = font {
            let label = if !card.title.is_empty() {
                card.title
            } else {
                card.app_name
            };
            let txt_col = if is_sel {
                (248, 250, 252, 1.0)
            } else {
                (203, 213, 225, 0.92)
            };
            draw_text_ellipsized(
                buf,
                bw,
                bh,
                f,
                label,
                (ix + 30) as f32,
                (iy + 17) as f32,
                15.0,
                max_title_w.max(40.0),
                txt_col,
            );
        }

        // Thumbnail viewport well (284 x 160)
        let well_x = rect.x + 12;
        let well_y = rect.y + 44;
        let well_w = THUMB_W as i32;
        let well_h = THUMB_H as i32;
        fill_and_stroke_rrect(
            buf,
            bw,
            bh,
            well_x,
            well_y,
            well_w,
            well_h,
            9.0,
            (11, 14, 21, 0.96),
            Some(((255, 255, 255, 0.06), 1.0)),
        );

        if let Some(th) = card.thumb {
            let tx = well_x + (well_w - th.w as i32) / 2;
            let ty = well_y + (well_h - th.h as i32) / 2;
            blit_rgba_clipped_rrect(
                buf,
                bw,
                bh,
                th,
                tx,
                ty,
                Some((well_x, well_y, well_w, well_h, 9.0)),
            );
        } else {
            // Centered large app icon fallback if window started minimized
            let bx = well_x + (well_w - card.big_icon.w as i32) / 2;
            let by = well_y + (well_h - card.big_icon.h as i32) / 2;
            blit_rgba_clipped_rrect(buf, bw, bh, card.big_icon, bx, by, None);
        }
    }

    // 3. Bottom footer bar: active window full name on left, key hint on right
    if let Some(f) = font {
        let foot_y = (bh as i32 - 16) as f32;
        if let Some(sel_card) = cards.get(selected) {
            let full = if !sel_card.title.is_empty()
                && !sel_card.app_name.is_empty()
                && !sel_card.title.eq_ignore_ascii_case(sel_card.app_name)
            {
                format!("{}  —  {}", sel_card.app_name, sel_card.title)
            } else if !sel_card.title.is_empty() {
                sel_card.title.to_string()
            } else {
                sel_card.app_name.to_string()
            };
                draw_text_ellipsized(
                    buf,
                    bw,
                    bh,
                    f,
                    &full,
                    OUTER_PAD_X as f32,
                    foot_y,
                    13.5,
                    (bw as f32) * 0.44,
                    (125, 211, 252, 0.95),
                );
            }
            let full_hint = "Tab / Arrows: cycle   •   W / Del / Mid-Click / ×: close   •   Release Alt / Click: focus   •   Esc: cancel";
            let short_hint = "W / Del / ×: close   •   Click: focus   •   Esc: cancel";
            let full_hw = measure_text(f, full_hint, 12.2);
            let short_hw = measure_text(f, short_hint, 12.2);
            if (bw as f32) > full_hw + 230.0 {
                draw_text_ellipsized(
                    buf,
                    bw,
                    bh,
                    f,
                    full_hint,
                    (bw as f32) - OUTER_PAD_X as f32 - full_hw,
                    foot_y,
                    12.2,
                    full_hw + 12.0,
                    (148, 163, 184, 0.80),
                );
            } else if (bw as f32) > short_hw + 140.0 {
                draw_text_ellipsized(
                    buf,
                    bw,
                    bh,
                    f,
                    short_hint,
                    (bw as f32) - OUTER_PAD_X as f32 - short_hw,
                    foot_y,
                    12.2,
                    short_hw + 12.0,
                    (148, 163, 184, 0.80),
                );
            }
    }
}

/// Convert pre-multiplied BGRA8 buffer to straight RGBA8 for saving diagnostic `.png` previews.
pub fn premul_bgra_to_rgba_png(buf: &[u8], w: u32, h: u32) -> image::RgbaImage {
    let mut out = vec![0u8; buf.len()];
    for (s, d) in buf.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
        let a = s[3];
        if a == 0 {
            d.copy_from_slice(&[0, 0, 0, 0]);
        } else {
            let af = a as f32 / 255.0;
            d[0] = ((s[2] as f32) / af).round().clamp(0.0, 255.0) as u8;
            d[1] = ((s[1] as f32) / af).round().clamp(0.0, 255.0) as u8;
            d[2] = ((s[0] as f32) / af).round().clamp(0.0, 255.0) as u8;
            d[3] = a;
        }
    }
    image::RgbaImage::from_raw(w, h, out).expect("valid dimensions")
}

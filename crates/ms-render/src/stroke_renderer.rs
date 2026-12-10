//! Pixel-exact stroke rendering on `tiny-skia` (`Pen`, `Smooth`, `Eraser`, `Line`, `Rect`, `Circle`).

use ms_core::smooth::build_smooth_geometry;
use ms_core::{Point, Stroke, ToolType};
use tiny_skia::{
    BlendMode, Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, PixmapMut, Rect,
    Stroke as SkStroke, Transform,
};
use tracing::warn;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl LogicalRect {
    /// Bounding box of `points`, grown by `pad` on every side.
    pub fn around(points: impl IntoIterator<Item = Point>, pad: f64) -> Option<Self> {
        let mut points = points.into_iter();
        let first = points.next()?;
        let (mut x0, mut y0, mut x1, mut y1) = (first.x, first.y, first.x, first.y);
        for p in points {
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        Some(Self {
            x: x0 - pad,
            y: y0 - pad,
            w: (x1 - x0) + 2.0 * pad,
            h: (y1 - y0) + 2.0 * pad,
        })
    }

    pub fn intersects(&self, other: &Self) -> bool {
        self.x < other.x + other.w
            && other.x < self.x + self.w
            && self.y < other.y + other.h
            && other.y < self.y + self.h
    }

    pub fn union(self, other: Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.w).max(other.x + other.w);
        let y1 = (self.y + self.h).max(other.y + other.h);
        Self {
            x: x0,
            y: y0,
            w: (x1 - x0).max(0.0),
            h: (y1 - y0).max(0.0),
        }
    }
}

/// Parses `#rrggbb` into a `tiny_skia::Color`, falling back to opaque black on invalid input.
pub fn parse_hex_color(color_str: &str) -> Color {
    let trimmed = color_str.trim();
    if let Some(hex) = trimmed.strip_prefix('#')
        && hex.len() == 6
        && let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        )
    {
        return Color::from_rgba8(r, g, b, 255);
    }
    warn!("Colore non valido: {:?}, uso nero", color_str);
    Color::BLACK
}

/// Distance from a stroke's points that its ink (plus antialiasing) can reach.
pub fn stroke_pad(size: f64) -> f64 {
    size * 0.5 + 4.0
}

/// Computes the global logical bounding box of a stroke (including stroke width + AA margin).
pub fn stroke_bounds(stroke: &Stroke) -> Option<LogicalRect> {
    LogicalRect::around(stroke.points.iter().copied(), stroke_pad(stroke.size))
}

/// Renders `stroke`. With a `clip` (global logical coordinates), parts that cannot touch it
/// are skipped; callers still have to restrict the pixels they keep to that area.
pub fn render_stroke(
    pixmap: &mut PixmapMut<'_>,
    stroke: &Stroke,
    transform: Transform,
    clip: Option<LogicalRect>,
) {
    if stroke.points.is_empty() {
        return;
    }
    match stroke.tool_type {
        ToolType::Eraser => render_eraser(pixmap, stroke, transform, clip),
        ToolType::Pen => render_freehand(pixmap, stroke, transform, clip),
        ToolType::Smooth => render_smooth(pixmap, stroke, transform, clip),
        ToolType::Line => render_line(pixmap, stroke, transform),
        ToolType::Rect => render_rect(pixmap, stroke, transform),
        ToolType::Circle => render_circle(pixmap, stroke, transform),
    }
}

fn round_stroke(width: f64) -> SkStroke {
    SkStroke {
        width: width as f32,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..SkStroke::default()
    }
}

fn draw_dot(
    pixmap: &mut PixmapMut<'_>,
    pt: Point,
    radius: f32,
    paint: &Paint<'_>,
    transform: Transform,
) {
    if let Some(path) = PathBuilder::from_circle(pt.x as f32, pt.y as f32, radius.max(0.5)) {
        pixmap.fill_path(&path, paint, FillRule::Winding, transform, None);
    }
}

const STROKE_CHUNK_SEGMENTS: usize = 16;
const CAPSULE_TILE: u32 = 64;

#[derive(Clone, Copy)]
enum CapsuleBlend {
    SourceOverRgb(u8, u8, u8),
    Clear,
}

/// Fast path applies to all axis-aligned uniform scale+translate transforms (the only kind
/// used by `CanvasLayer` and screen-space rendering).
fn uniform_scale_translate(t: Transform) -> Option<(f32, f32, f32)> {
    if t.kx == 0.0 && t.ky == 0.0 && t.sx > 0.0 && (t.sx - t.sy).abs() <= 1e-4 {
        Some((t.sx, t.tx, t.ty))
    } else {
        None
    }
}

#[inline(always)]
fn tile_row_mask(x0: usize, x1: usize) -> u64 {
    if x0 >= x1 {
        return 0;
    }
    let width = x1 - x0;
    let bits = if width >= CAPSULE_TILE as usize {
        u64::MAX
    } else {
        (1u64 << width) - 1
    };
    bits << x0
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn rasterize_disk(
    cov: &mut [u8; (CAPSULE_TILE * CAPSULE_TILE) as usize],
    full_mask: &mut [u64; CAPSULE_TILE as usize],
    aa_mask: &mut [u64; CAPSULE_TILE as usize],
    tile_x0: f32,
    tile_y0: f32,
    tw: u32,
    th: u32,
    cx: f32,
    cy: f32,
    r_out: f32,
    r_out2: f32,
    r_in: f32,
    r_in2: f32,
    max_cov: f32,
    touched_y: &mut (u32, u32),
) {
    let tw_f = tw as f32;
    let th_f = th as f32;
    if cx + r_out <= tile_x0
        || cx - r_out >= tile_x0 + tw_f
        || cy + r_out <= tile_y0
        || cy - r_out >= tile_y0 + th_f
    {
        return;
    }
    let y0 = (cy - r_out - tile_y0 - 0.5).floor().max(0.0) as u32;
    let y1 = ((cy + r_out - tile_y0 - 0.5).ceil() + 1.0).clamp(0.0, th_f) as u32;
    if y0 >= y1 {
        return;
    }
    touched_y.0 = touched_y.0.min(y0);
    touched_y.1 = touched_y.1.max(y1);

    let bx0 = (cx - r_out - tile_x0 - 0.5).floor().clamp(0.0, tw_f) as usize;
    let bx1 = ((cx + r_out - tile_x0 - 0.5).ceil() + 1.0).clamp(0.0, tw_f) as usize;
    let bbox_x_mask = tile_row_mask(bx0, bx1);
    let tw_u = tw as usize;
    let rel_cx = cx - tile_x0 - 0.5;
    let mut dy = (tile_y0 + y0 as f32 + 0.5) - cy;

    for ry in y0..y1 {
        let fm = full_mask[ry as usize];
        if (fm & bbox_x_mask) != bbox_x_mask {
            let dy2 = dy * dy;
            if dy2 < r_out2 {
                let h_out = (r_out2 - dy2).sqrt();
                let ox0 = (rel_cx - h_out).floor().clamp(0.0, tw_f) as usize;
                let ox1 = ((rel_cx + h_out).ceil() + 1.0).clamp(0.0, tw_f) as usize;
                let out_mask = tile_row_mask(ox0, ox1);
                let mut todo = out_mask & !fm;
                if todo != 0 {
                    if r_in > 0.0 && dy2 < r_in2 {
                        let h_in = (r_in2 - dy2).sqrt();
                        let ix0 = (rel_cx - h_in).ceil().clamp(ox0 as f32, ox1 as f32) as usize;
                        let ix1 =
                            ((rel_cx + h_in).floor() + 1.0).clamp(ix0 as f32, ox1 as f32) as usize;
                        let in_mask = tile_row_mask(ix0, ix1);
                        full_mask[ry as usize] = fm | in_mask;
                        todo &= !in_mask;
                    }
                    if todo != 0 {
                        let row = &mut cov[ry as usize * CAPSULE_TILE as usize..][..tw_u];
                        let mut new_aa = 0u64;
                        while todo != 0 {
                            let rx = todo.trailing_zeros() as usize;
                            todo &= todo - 1;
                            let dx = rx as f32 - rel_cx;
                            let d2 = dx * dx + dy2;
                            if d2 < r_out2 {
                                let c =
                                    ((r_out - d2.sqrt()).clamp(0.0, max_cov) * 255.0 + 0.5) as u8;
                                if c > row[rx] {
                                    row[rx] = c;
                                    new_aa |= 1u64 << rx;
                                }
                            }
                        }
                        aa_mask[ry as usize] |= new_aa;
                    }
                }
            }
        }
        dy += 1.0;
    }
}

/// Analytic oriented-rectangle scanline rasterizer for segment `A -> B` of half-width `r_out`.
/// Combines with endpoint `rasterize_disk` calls to form exact round-cap/round-join capsules.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn rasterize_oriented_rect(
    cov: &mut [u8; (CAPSULE_TILE * CAPSULE_TILE) as usize],
    full_mask: &mut [u64; CAPSULE_TILE as usize],
    aa_mask: &mut [u64; CAPSULE_TILE as usize],
    tile_x0: f32,
    tile_y0: f32,
    tw: u32,
    th: u32,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    r_out: f32,
    r_in: f32,
    max_cov: f32,
    touched_y: &mut (u32, u32),
) {
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    // Chord sagitta between Disk(A) and Disk(B) is L^2 / (8 * r). When < 1/512 px (< 0.5 u8),
    // the two endpoint disks already cover the oriented rectangle identically.
    if len2 < 1e-6 || (r_in > 1.5 && len2 * 64.0 < r_in) {
        return;
    }
    let tw_f = tw as f32;
    let th_f = th as f32;
    let min_x = ax.min(bx) - r_out;
    let max_x = ax.max(bx) + r_out;
    let min_y = ay.min(by) - r_out;
    let max_y = ay.max(by) + r_out;
    if max_x <= tile_x0 || min_x >= tile_x0 + tw_f || max_y <= tile_y0 || min_y >= tile_y0 + th_f {
        return;
    }

    let len = len2.sqrt();
    let inv_len = 1.0 / len;
    let ux = dx * inv_len;
    let uy = dy * inv_len;
    let nx = -uy;
    let ny = ux;

    let nx_abs = nx.abs() * r_out;
    let ny_abs = ny.abs() * r_out;
    let ry_min = ay.min(by) - ny_abs;
    let ry_max = ay.max(by) + ny_abs;
    let y0 = (ry_min - tile_y0 - 0.5).floor().max(0.0) as u32;
    let y1 = ((ry_max - tile_y0 - 0.5).ceil() + 1.0).clamp(0.0, th_f) as u32;
    if y0 >= y1 {
        return;
    }
    let rx_min = ax.min(bx) - nx_abs;
    let rx_max = ax.max(bx) + nx_abs;
    if rx_max <= tile_x0 || rx_min >= tile_x0 + tw_f {
        return;
    }
    touched_y.0 = touched_y.0.min(y0);
    touched_y.1 = touched_y.1.max(y1);

    let bx0 = (rx_min - tile_x0 - 0.5).floor().clamp(0.0, tw_f) as usize;
    let bx1 = ((rx_max - tile_x0 - 0.5).ceil() + 1.0).clamp(0.0, tw_f) as usize;
    let bbox_x_mask = tile_row_mask(bx0, bx1);
    let tw_u = tw as usize;

    let rel_ax = ax - tile_x0 - 0.5;
    let ux_nonzero = ux.abs() > 1e-6;
    let nx_nonzero = nx.abs() > 1e-6;
    let inv_ux = if ux_nonzero { 1.0 / ux } else { 0.0 };
    let inv_nx = if nx_nonzero { 1.0 / nx } else { 0.0 };
    let half_out_x = r_out * inv_nx.abs();
    let half_in_x = r_in * inv_nx.abs();
    let ux_pos = ux > 0.0;

    let mut py_a = (tile_y0 + y0 as f32 + 0.5) - ay;
    for ry in y0..y1 {
        let fm = full_mask[ry as usize];
        if (fm & bbox_x_mask) != bbox_x_mask {
            let base_t = py_a * uy;
            let base_p = py_a * ny;

            let (al, ar) = if ux_nonzero {
                let x0 = rel_ax - base_t * inv_ux;
                let x1 = rel_ax + (len - base_t) * inv_ux;
                if ux_pos { (x0, x1) } else { (x1, x0) }
            } else if base_t >= 0.0 && base_t <= len {
                (0.0, tw_f)
            } else {
                (1.0, -1.0)
            };

            if al <= ar {
                let (ol, or, valid_in, il, ir) = if nx_nonzero {
                    let center = rel_ax - base_p * inv_nx;
                    let ol = al.max(center - half_out_x);
                    let or = ar.min(center + half_out_x);
                    let il = al.max(center - half_in_x);
                    let ir = ar.min(center + half_in_x);
                    (ol, or, r_in > 0.0 && il <= ir, il, ir)
                } else {
                    let ap = base_p.abs();
                    if ap < r_out {
                        (al, ar, r_in > 0.0 && ap <= r_in, al, ar)
                    } else {
                        (1.0, -1.0, false, 1.0, -1.0)
                    }
                };

                if ol <= or {
                    let ox0 = ol.floor().clamp(0.0, tw_f) as usize;
                    let ox1 = (or.ceil() + 1.0).clamp(0.0, tw_f) as usize;
                    let out_mask = tile_row_mask(ox0, ox1);
                    let mut todo = out_mask & !fm;
                    if todo != 0 {
                        if valid_in {
                            let ix0 = il.ceil().clamp(ox0 as f32, ox1 as f32) as usize;
                            let ix1 = (ir.floor() + 1.0).clamp(ix0 as f32, ox1 as f32) as usize;
                            let in_mask = tile_row_mask(ix0, ix1);
                            full_mask[ry as usize] = fm | in_mask;
                            todo &= !in_mask;
                        }
                        if todo != 0 {
                            let row = &mut cov[ry as usize * CAPSULE_TILE as usize..][..tw_u];
                            let mut new_aa = 0u64;
                            while todo != 0 {
                                let rx = todo.trailing_zeros() as usize;
                                todo &= todo - 1;
                                let px_a = rx as f32 - rel_ax;
                                let along = px_a * ux + base_t;
                                if along < 0.0 || along > len {
                                    continue;
                                }
                                let perp = (px_a * nx + base_p).abs();
                                if perp < r_out {
                                    let c = ((r_out - perp).min(max_cov) * 255.0 + 0.5) as u8;
                                    if c > row[rx] {
                                        row[rx] = c;
                                        new_aa |= 1u64 << rx;
                                    }
                                }
                            }
                            aa_mask[ry as usize] |= new_aa;
                        }
                    }
                }
            }
        }
        py_a += 1.0;
    }
}

#[allow(clippy::too_many_arguments)]
fn composite_tile(
    pixmap: &mut PixmapMut<'_>,
    cov: &[u8; (CAPSULE_TILE * CAPSULE_TILE) as usize],
    full_mask: &[u64; CAPSULE_TILE as usize],
    aa_mask: &[u64; CAPSULE_TILE as usize],
    tile_x0: u32,
    tile_y0: u32,
    tw: u32,
    touched_y: (u32, u32),
    blend: CapsuleBlend,
) {
    if touched_y.0 >= touched_y.1 {
        return;
    }
    let pix_w = pixmap.width() as usize;
    let dst = pixmap.data_mut();
    let tw_usize = tw as usize;
    let tile_x0 = tile_x0 as usize;
    let tile_y0 = tile_y0 as usize;

    match blend {
        CapsuleBlend::SourceOverRgb(r, g, b) => {
            let (r32, g32, b32) = (u32::from(r), u32::from(g), u32::from(b));
            let solid = [r, g, b, 255];
            for ry in touched_y.0 as usize..touched_y.1 as usize {
                let mut fm = full_mask[ry];
                let mut am = aa_mask[ry] & !fm;
                if fm == 0 && am == 0 {
                    continue;
                }
                let dst_row = &mut dst[((tile_y0 + ry) * pix_w + tile_x0) * 4..][..tw_usize * 4];
                let pixels = dst_row.as_chunks_mut::<4>().0;
                while fm != 0 {
                    let s = fm.trailing_zeros() as usize;
                    let len = (fm >> s).trailing_ones() as usize;
                    pixels[s..s + len].fill(solid);
                    if s + len >= CAPSULE_TILE as usize {
                        break;
                    }
                    fm &= !tile_row_mask(s, s + len);
                }
                let cov_row = &cov[ry * CAPSULE_TILE as usize..][..tw_usize];
                while am != 0 {
                    let rx = am.trailing_zeros() as usize;
                    am &= am - 1;
                    let a = u32::from(cov_row[rx]);
                    let inv = 255 - a;
                    let px = &mut pixels[rx];
                    px[0] = ((r32 * a + u32::from(px[0]) * inv + 127) / 255) as u8;
                    px[1] = ((g32 * a + u32::from(px[1]) * inv + 127) / 255) as u8;
                    px[2] = ((b32 * a + u32::from(px[2]) * inv + 127) / 255) as u8;
                    px[3] = ((255 * a + u32::from(px[3]) * inv + 127) / 255) as u8;
                }
            }
        }
        CapsuleBlend::Clear => {
            for ry in touched_y.0 as usize..touched_y.1 as usize {
                let mut fm = full_mask[ry];
                let mut am = aa_mask[ry] & !fm;
                if fm == 0 && am == 0 {
                    continue;
                }
                let dst_row = &mut dst[((tile_y0 + ry) * pix_w + tile_x0) * 4..][..tw_usize * 4];
                let pixels = dst_row.as_chunks_mut::<4>().0;
                while fm != 0 {
                    let s = fm.trailing_zeros() as usize;
                    let len = (fm >> s).trailing_ones() as usize;
                    pixels[s..s + len].fill([0, 0, 0, 0]);
                    if s + len >= CAPSULE_TILE as usize {
                        break;
                    }
                    fm &= !tile_row_mask(s, s + len);
                }
                let cov_row = &cov[ry * CAPSULE_TILE as usize..][..tw_usize];
                while am != 0 {
                    let rx = am.trailing_zeros() as usize;
                    am &= am - 1;
                    let inv = 255 - u32::from(cov_row[rx]);
                    let px = &mut pixels[rx];
                    px[0] = ((u32::from(px[0]) * inv + 127) / 255) as u8;
                    px[1] = ((u32::from(px[1]) * inv + 127) / 255) as u8;
                    px[2] = ((u32::from(px[2]) * inv + 127) / 255) as u8;
                    px[3] = ((u32::from(px[3]) * inv + 127) / 255) as u8;
                }
            }
        }
    }
}

/// Exact union-coverage anti-aliased capsule rasterizer in 64×64 L1-resident stack tiles.
///
/// Decomposes round-cap/round-join polylines into vertex disks + oriented segment rectangles
/// with per-row 64-bit opaque/AA bitmasks: zero path-tessellation allocations, exact union
/// coverage without self-intersection seams, and identical pixels whether clipped or unclipped.
#[allow(clippy::too_many_arguments)]
fn rasterize_polyline_capsules(
    pixmap: &mut PixmapMut<'_>,
    points: &[Point],
    width_logical: f64,
    scale: f32,
    tx: f32,
    ty: f32,
    blend: CapsuleBlend,
    clip: Option<LogicalRect>,
) {
    let pix_w = pixmap.width();
    let pix_h = pixmap.height();
    if pix_w == 0 || pix_h == 0 || points.is_empty() {
        return;
    }

    let radius = ((width_logical as f32) * 0.5 * scale).max(0.25);
    let r_out = radius + 0.5;
    let r_out2 = r_out * r_out;
    let r_in = (radius - 0.5).max(0.0);
    let r_in2 = r_in * r_in;
    let max_cov = (2.0 * radius).min(1.0);

    // Intersect physical pixmap bounds with optional logical clip.
    let (clip_x0, clip_y0, clip_x1, clip_y1) = match clip {
        Some(c) => {
            let x0 = (c.x as f32 * scale + tx).floor().clamp(0.0, pix_w as f32) as u32;
            let y0 = (c.y as f32 * scale + ty).floor().clamp(0.0, pix_h as f32) as u32;
            let x1 = ((c.x + c.w) as f32 * scale + tx)
                .ceil()
                .clamp(0.0, pix_w as f32) as u32;
            let y1 = ((c.y + c.h) as f32 * scale + ty)
                .ceil()
                .clamp(0.0, pix_h as f32) as u32;
            if x0 >= x1 || y0 >= y1 {
                return;
            }
            (x0, y0, x1, y1)
        }
        None => (0, 0, pix_w, pix_h),
    };

    let tile_cols = pix_w.div_ceil(CAPSULE_TILE);
    let clip_tx0 = clip_x0 / CAPSULE_TILE;
    let clip_ty0 = clip_y0 / CAPSULE_TILE;
    let clip_tx1 = (clip_x1 - 1) / CAPSULE_TILE;
    let clip_ty1 = (clip_y1 - 1) / CAPSULE_TILE;

    let mut cov = [0u8; (CAPSULE_TILE * CAPSULE_TILE) as usize];
    let mut full_mask = [0u64; CAPSULE_TILE as usize];
    let mut aa_mask = [0u64; CAPSULE_TILE as usize];

    // Single-point dot fast path (zero heap allocations).
    if points.len() == 1 {
        let ax = points[0].x as f32 * scale + tx;
        let ay = points[0].y as f32 * scale + ty;
        let bx0 = (ax - r_out).floor().clamp(clip_x0 as f32, clip_x1 as f32) as u32;
        let by0 = (ay - r_out).floor().clamp(clip_y0 as f32, clip_y1 as f32) as u32;
        let bx1 = (ax + r_out).ceil().clamp(clip_x0 as f32, clip_x1 as f32) as u32;
        let by1 = (ay + r_out).ceil().clamp(clip_y0 as f32, clip_y1 as f32) as u32;
        if bx0 >= bx1 || by0 >= by1 {
            return;
        }
        for ty_i in (by0 / CAPSULE_TILE)..=((by1 - 1) / CAPSULE_TILE) {
            let tile_y0 = ty_i * CAPSULE_TILE;
            let th = (pix_h - tile_y0).min(CAPSULE_TILE);
            for tx_i in (bx0 / CAPSULE_TILE)..=((bx1 - 1) / CAPSULE_TILE) {
                let tile_x0 = tx_i * CAPSULE_TILE;
                let tw = (pix_w - tile_x0).min(CAPSULE_TILE);
                cov.fill(0);
                full_mask.fill(0);
                aa_mask.fill(0);
                let mut touched_y = (th, 0u32);
                rasterize_disk(
                    &mut cov,
                    &mut full_mask,
                    &mut aa_mask,
                    tile_x0 as f32,
                    tile_y0 as f32,
                    tw,
                    th,
                    ax,
                    ay,
                    r_out,
                    r_out2,
                    r_in,
                    r_in2,
                    max_cov,
                    &mut touched_y,
                );
                composite_tile(
                    pixmap, &cov, &full_mask, &aa_mask, tile_x0, tile_y0, tw, touched_y, blend,
                );
            }
        }
        return;
    }

    // Fast stack-only path when the active clip spans only a few tiles (e.g. live pen/eraser motion).
    let clip_tiles = (clip_tx1 - clip_tx0 + 1) * (clip_ty1 - clip_ty0 + 1);
    if clip_tiles <= 4 {
        for ty_i in clip_ty0..=clip_ty1 {
            let tile_y0 = ty_i * CAPSULE_TILE;
            let th = (pix_h - tile_y0).min(CAPSULE_TILE);
            let ty0_f = tile_y0 as f32;
            let ty1_f = (tile_y0 + th) as f32;
            for tx_i in clip_tx0..=clip_tx1 {
                let tile_x0 = tx_i * CAPSULE_TILE;
                let tw = (pix_w - tile_x0).min(CAPSULE_TILE);
                let tx0_f = tile_x0 as f32;
                let tx1_f = (tile_x0 + tw) as f32;
                cov.fill(0);
                full_mask.fill(0);
                aa_mask.fill(0);
                let mut touched_y = (th, 0u32);
                let mut last_v = usize::MAX;
                let mut start = 0;
                while start + 1 < points.len() {
                    let end = (start + STROKE_CHUNK_SEGMENTS).min(points.len() - 1);
                    let (mut cmin_x, mut cmax_x) = (f32::INFINITY, f32::NEG_INFINITY);
                    let (mut cmin_y, mut cmax_y) = (f32::INFINITY, f32::NEG_INFINITY);
                    for p in &points[start..=end] {
                        let px = p.x as f32 * scale + tx;
                        let py = p.y as f32 * scale + ty;
                        cmin_x = cmin_x.min(px);
                        cmax_x = cmax_x.max(px);
                        cmin_y = cmin_y.min(py);
                        cmax_y = cmax_y.max(py);
                    }
                    if cmax_x + r_out > tx0_f
                        && cmin_x - r_out < tx1_f
                        && cmax_y + r_out > ty0_f
                        && cmin_y - r_out < ty1_f
                    {
                        let v_first = if last_v == start { start + 1 } else { start };
                        for p in &points[v_first..=end] {
                            let cx = p.x as f32 * scale + tx;
                            let cy = p.y as f32 * scale + ty;
                            rasterize_disk(
                                &mut cov,
                                &mut full_mask,
                                &mut aa_mask,
                                tx0_f,
                                ty0_f,
                                tw,
                                th,
                                cx,
                                cy,
                                r_out,
                                r_out2,
                                r_in,
                                r_in2,
                                max_cov,
                                &mut touched_y,
                            );
                        }
                        last_v = end;
                        for seg in start..end {
                            let ax = points[seg].x as f32 * scale + tx;
                            let ay = points[seg].y as f32 * scale + ty;
                            let bx = points[seg + 1].x as f32 * scale + tx;
                            let by = points[seg + 1].y as f32 * scale + ty;
                            rasterize_oriented_rect(
                                &mut cov,
                                &mut full_mask,
                                &mut aa_mask,
                                tx0_f,
                                ty0_f,
                                tw,
                                th,
                                ax,
                                ay,
                                bx,
                                by,
                                r_out,
                                r_in,
                                max_cov,
                                &mut touched_y,
                            );
                        }
                    }
                    start = end;
                }
                composite_tile(
                    pixmap, &cov, &full_mask, &aa_mask, tile_x0, tile_y0, tw, touched_y, blend,
                );
            }
        }
        return;
    }

    // General path: bin 16-segment chunks into only the 64×64 tiles they actually intersect.
    // Packing `(tile_id << 32) | chunk_start` lets us sort in one compact Vec<u64>.
    let num_chunks = (points.len() - 1).div_ceil(STROKE_CHUNK_SEGMENTS);
    let mut bins: Vec<u64> = Vec::with_capacity(num_chunks * 3);
    let mut start = 0;
    while start + 1 < points.len() {
        let end = (start + STROKE_CHUNK_SEGMENTS).min(points.len() - 1);
        let (mut min_x, mut max_x) = (f32::INFINITY, f32::NEG_INFINITY);
        let (mut min_y, mut max_y) = (f32::INFINITY, f32::NEG_INFINITY);
        for p in &points[start..=end] {
            let px = p.x as f32 * scale + tx;
            let py = p.y as f32 * scale + ty;
            min_x = min_x.min(px);
            max_x = max_x.max(px);
            min_y = min_y.min(py);
            max_y = max_y.max(py);
        }
        let bx0 = (min_x - r_out)
            .floor()
            .clamp(clip_x0 as f32, clip_x1 as f32) as u32;
        let by0 = (min_y - r_out)
            .floor()
            .clamp(clip_y0 as f32, clip_y1 as f32) as u32;
        let bx1 = (max_x + r_out).ceil().clamp(clip_x0 as f32, clip_x1 as f32) as u32;
        let by1 = (max_y + r_out).ceil().clamp(clip_y0 as f32, clip_y1 as f32) as u32;
        if bx0 < bx1 && by0 < by1 {
            let tx0 = bx0 / CAPSULE_TILE;
            let ty0 = by0 / CAPSULE_TILE;
            let tx1 = (bx1 - 1) / CAPSULE_TILE;
            let ty1 = (by1 - 1) / CAPSULE_TILE;
            for ty_i in ty0..=ty1 {
                for tx_i in tx0..=tx1 {
                    let tile_id = ty_i * tile_cols + tx_i;
                    bins.push((u64::from(tile_id) << 32) | (start as u64));
                }
            }
        }
        start = end;
    }

    if bins.is_empty() {
        return;
    }
    bins.sort_unstable();

    let mut bi = 0;
    while bi < bins.len() {
        let tile_id = (bins[bi] >> 32) as u32;
        let tx_i = tile_id % tile_cols;
        let ty_i = tile_id / tile_cols;
        let tile_x0 = tx_i * CAPSULE_TILE;
        let tile_y0 = ty_i * CAPSULE_TILE;
        let tw = (pix_w - tile_x0).min(CAPSULE_TILE);
        let th = (pix_h - tile_y0).min(CAPSULE_TILE);
        let tx0_f = tile_x0 as f32;
        let ty0_f = tile_y0 as f32;

        cov.fill(0);
        full_mask.fill(0);
        aa_mask.fill(0);
        let mut touched_y = (th, 0u32);
        let mut last_v = usize::MAX;
        let bi_start = bi;

        // Pass 1: vertex disks populate `full_mask` first so Pass 2 skips already-opaque interiors.
        while bi < bins.len() && (bins[bi] >> 32) as u32 == tile_id {
            let chunk_start = (bins[bi] & 0xFFFF_FFFF) as usize;
            let chunk_end = (chunk_start + STROKE_CHUNK_SEGMENTS).min(points.len() - 1);
            let v_first = if last_v == chunk_start {
                chunk_start + 1
            } else {
                chunk_start
            };
            for p in &points[v_first..=chunk_end] {
                let cx = p.x as f32 * scale + tx;
                let cy = p.y as f32 * scale + ty;
                rasterize_disk(
                    &mut cov,
                    &mut full_mask,
                    &mut aa_mask,
                    tx0_f,
                    ty0_f,
                    tw,
                    th,
                    cx,
                    cy,
                    r_out,
                    r_out2,
                    r_in,
                    r_in2,
                    max_cov,
                    &mut touched_y,
                );
            }
            last_v = chunk_end;
            bi += 1;
        }

        // Pass 2: oriented segment rectangles fill gaps between non-overlapping disks.
        for &entry in &bins[bi_start..bi] {
            let chunk_start = (entry & 0xFFFF_FFFF) as usize;
            let chunk_end = (chunk_start + STROKE_CHUNK_SEGMENTS).min(points.len() - 1);
            for seg in chunk_start..chunk_end {
                let ax = points[seg].x as f32 * scale + tx;
                let ay = points[seg].y as f32 * scale + ty;
                let bx = points[seg + 1].x as f32 * scale + tx;
                let by = points[seg + 1].y as f32 * scale + ty;
                rasterize_oriented_rect(
                    &mut cov,
                    &mut full_mask,
                    &mut aa_mask,
                    tx0_f,
                    ty0_f,
                    tw,
                    th,
                    ax,
                    ay,
                    bx,
                    by,
                    r_out,
                    r_in,
                    max_cov,
                    &mut touched_y,
                );
            }
        }

        composite_tile(
            pixmap, &cov, &full_mask, &aa_mask, tile_x0, tile_y0, tw, touched_y, blend,
        );
    }
}

fn touches_clip(
    points: impl IntoIterator<Item = Point>,
    pad: f64,
    clip: Option<LogicalRect>,
) -> bool {
    clip.is_none_or(|clip| {
        LogicalRect::around(points, pad).is_some_and(|bounds| bounds.intersects(&clip))
    })
}

fn stroke_polyline_chunked(
    pixmap: &mut PixmapMut<'_>,
    points: &[Point],
    paint: &Paint<'_>,
    sk_stroke: &SkStroke,
    transform: Transform,
    clip: Option<LogicalRect>,
) {
    // Short chunks let a clipped repaint skip the parts of a long stroke it cannot touch.
    let pad = stroke_pad(f64::from(sk_stroke.width));
    let mut start = 0;
    while start + 1 < points.len() {
        let end = (start + STROKE_CHUNK_SEGMENTS).min(points.len() - 1);
        let chunk = &points[start..=end];
        if !touches_clip(chunk.iter().copied(), pad, clip) {
            start = end;
            continue;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(points[start].x as f32, points[start].y as f32);
        for pt in &points[start + 1..=end] {
            pb.line_to(pt.x as f32, pt.y as f32);
        }
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, paint, sk_stroke, transform, None);
        }
        start = end;
    }
}

fn render_freehand(
    pixmap: &mut PixmapMut<'_>,
    stroke: &Stroke,
    transform: Transform,
    clip: Option<LogicalRect>,
) {
    let color = parse_hex_color(&stroke.color);
    if let Some((scale, tx, ty)) = uniform_scale_translate(transform) {
        let rgba = color.to_color_u8();
        rasterize_polyline_capsules(
            pixmap,
            &stroke.points,
            stroke.size,
            scale,
            tx,
            ty,
            CapsuleBlend::SourceOverRgb(rgba.red(), rgba.green(), rgba.blue()),
            clip,
        );
        return;
    }

    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::SourceOver;

    if stroke.points.len() == 1 {
        draw_dot(
            pixmap,
            stroke.points[0],
            (stroke.size * 0.5) as f32,
            &paint,
            transform,
        );
        return;
    }

    let sk_stroke = round_stroke(stroke.size);
    stroke_polyline_chunked(pixmap, &stroke.points, &paint, &sk_stroke, transform, clip);
}

fn render_smooth(
    pixmap: &mut PixmapMut<'_>,
    stroke: &Stroke,
    transform: Transform,
    clip: Option<LogicalRect>,
) {
    let mut paint = Paint::default();
    paint.set_color(parse_hex_color(&stroke.color));
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::SourceOver;

    let Some((start, segments, tail)) = build_smooth_geometry(&stroke.points) else {
        return;
    };
    let sk_stroke = round_stroke(stroke.size);

    if segments.is_empty() && tail.as_ref().is_none_or(|t| t.start == t.end) {
        draw_dot(pixmap, start, (stroke.size * 0.5) as f32, &paint, transform);
        return;
    }

    let pad = stroke_pad(stroke.size);
    for chunk in segments.chunks(STROKE_CHUNK_SEGMENTS) {
        let hull = chunk.iter().flat_map(|s| [s.b0, s.b1, s.b2, s.b3]);
        if !touches_clip(hull, pad, clip) {
            continue;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(chunk[0].b0.x as f32, chunk[0].b0.y as f32);
        for seg in chunk {
            pb.cubic_to(
                seg.b1.x as f32,
                seg.b1.y as f32,
                seg.b2.x as f32,
                seg.b2.y as f32,
                seg.b3.x as f32,
                seg.b3.y as f32,
            );
        }
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, &paint, &sk_stroke, transform, None);
        }
    }

    if let Some(tail) = tail {
        let mut pb = PathBuilder::new();
        pb.move_to(tail.start.x as f32, tail.start.y as f32);
        pb.quad_to(
            tail.control.x as f32,
            tail.control.y as f32,
            tail.end.x as f32,
            tail.end.y as f32,
        );
        if let Some(path) = pb.finish() {
            pixmap.stroke_path(&path, &paint, &sk_stroke, transform, None);
        }
    }
}

fn render_eraser(
    pixmap: &mut PixmapMut<'_>,
    stroke: &Stroke,
    transform: Transform,
    clip: Option<LogicalRect>,
) {
    if let Some((scale, tx, ty)) = uniform_scale_translate(transform) {
        rasterize_polyline_capsules(
            pixmap,
            &stroke.points,
            stroke.size,
            scale,
            tx,
            ty,
            CapsuleBlend::Clear,
            clip,
        );
        return;
    }

    let mut paint = Paint::default();
    paint.set_color(Color::from_rgba8(0, 0, 0, 255));
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::Clear;

    if stroke.points.len() == 1 {
        draw_dot(
            pixmap,
            stroke.points[0],
            (stroke.size * 0.5) as f32,
            &paint,
            transform,
        );
        return;
    }

    let sk_stroke = round_stroke(stroke.size);
    stroke_polyline_chunked(pixmap, &stroke.points, &paint, &sk_stroke, transform, clip);
}

fn render_line(pixmap: &mut PixmapMut<'_>, stroke: &Stroke, transform: Transform) {
    if stroke.points.len() < 2 {
        return;
    }
    let p1 = stroke.points[0];
    let p2 = *stroke.points.last().expect("len >= 2");
    let mut paint = Paint::default();
    paint.set_color(parse_hex_color(&stroke.color));
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::SourceOver;

    let mut pb = PathBuilder::new();
    pb.move_to(p1.x as f32, p1.y as f32);
    pb.line_to(p2.x as f32, p2.y as f32);
    if let Some(path) = pb.finish() {
        pixmap.stroke_path(&path, &paint, &round_stroke(stroke.size), transform, None);
    }
}

fn normalized_rect(p1: Point, p2: Point) -> Option<Rect> {
    let left = p1.x.min(p2.x) as f32;
    let top = p1.y.min(p2.y) as f32;
    let right = p1.x.max(p2.x) as f32;
    let bottom = p1.y.max(p2.y) as f32;
    Rect::from_ltrb(left, top, right, bottom)
}

fn render_rect(pixmap: &mut PixmapMut<'_>, stroke: &Stroke, transform: Transform) {
    if stroke.points.len() < 2 {
        return;
    }
    let p1 = stroke.points[0];
    let p2 = *stroke.points.last().expect("len >= 2");
    let Some(rect) = normalized_rect(p1, p2) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(parse_hex_color(&stroke.color));
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::SourceOver;

    let sk_stroke = SkStroke {
        width: stroke.size as f32,
        line_cap: LineCap::Square,
        line_join: LineJoin::Miter,
        ..SkStroke::default()
    };
    let path = PathBuilder::from_rect(rect);
    pixmap.stroke_path(&path, &paint, &sk_stroke, transform, None);
}

fn render_circle(pixmap: &mut PixmapMut<'_>, stroke: &Stroke, transform: Transform) {
    if stroke.points.len() < 2 {
        return;
    }
    let p1 = stroke.points[0];
    let p2 = *stroke.points.last().expect("len >= 2");
    if p1.x == p2.x || p1.y == p2.y {
        // An ellipse without area would be invisible.
        render_line(pixmap, stroke, transform);
        return;
    }
    let Some(rect) = normalized_rect(p1, p2) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(parse_hex_color(&stroke.color));
    paint.anti_alias = true;
    paint.blend_mode = BlendMode::SourceOver;

    let sk_stroke = SkStroke {
        width: stroke.size as f32,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..SkStroke::default()
    };
    if let Some(path) = PathBuilder::from_oval(rect) {
        pixmap.stroke_path(&path, &paint, &sk_stroke, transform, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    fn render(strokes: &[Stroke]) -> Pixmap {
        let mut pixmap = Pixmap::new(100, 100).unwrap();
        for stroke in strokes {
            render_stroke(&mut pixmap.as_mut(), stroke, Transform::identity(), None);
        }
        pixmap
    }

    #[test]
    fn a_click_is_visible_with_every_drawing_tool() {
        for tool in ToolType::ALL {
            if tool == ToolType::Eraser {
                continue;
            }
            let points = vec![Point::new(50.0, 50.0); 2];
            let pixmap = render(&[Stroke::new(tool, points, "#ff0000", 6.0)]);
            assert!(pixmap.pixel(50, 50).unwrap().alpha() > 0, "{tool:?}");
        }
    }

    fn pixel_rgba(pixmap: &Pixmap, x: u32, y: u32) -> (u8, u8, u8, u8) {
        let p = pixmap.pixel(x, y).unwrap();
        (p.red(), p.green(), p.blue(), p.alpha())
    }

    #[test]
    fn open_paths_paint_along_stroke_only() {
        let points: Vec<Point> = (10..=90).map(|x| Point::new(f64::from(x), 50.0)).collect();
        for tool in [ToolType::Pen, ToolType::Smooth, ToolType::Line] {
            let img = render(&[Stroke::new(tool, points.clone(), "#00ff00", 6.0)]);
            assert_eq!(pixel_rgba(&img, 50, 50), (0, 255, 0, 255), "{tool:?}");
            assert_eq!(pixel_rgba(&img, 50, 20).3, 0, "{tool:?}");
        }
    }

    #[test]
    fn rect_outlines_dragged_box_without_fill() {
        let img = render(&[Stroke::new(
            ToolType::Rect,
            vec![Point::new(80.0, 80.0), Point::new(20.0, 20.0)],
            "#0000ff",
            4.0,
        )]);
        assert!(pixel_rgba(&img, 20, 50).3 > 0);
        assert!(pixel_rgba(&img, 50, 80).3 > 0);
        assert_eq!(pixel_rgba(&img, 50, 50).3, 0);
    }

    #[test]
    fn circle_outlines_bounding_ellipse_without_fill() {
        let img = render(&[Stroke::new(
            ToolType::Circle,
            vec![Point::new(20.0, 20.0), Point::new(80.0, 80.0)],
            "#ff8800",
            4.0,
        )]);
        assert!(pixel_rgba(&img, 50, 20).3 > 0);
        assert!(pixel_rgba(&img, 20, 50).3 > 0);
        assert_eq!(pixel_rgba(&img, 50, 50).3, 0);
        assert_eq!(pixel_rgba(&img, 22, 22).3, 0);
    }

    #[test]
    fn shapes_need_two_points() {
        for tool in [ToolType::Line, ToolType::Rect, ToolType::Circle] {
            let img = render(&[Stroke::new(
                tool,
                vec![Point::new(50.0, 50.0)],
                "#ff0000",
                10.0,
            )]);
            assert_eq!(pixel_rgba(&img, 50, 50).3, 0, "{tool:?}");
        }
    }

    #[test]
    fn eraser_clears_earlier_strokes_only_where_it_passes() {
        let pen = Stroke::new(
            ToolType::Pen,
            vec![Point::new(10.0, 50.0), Point::new(90.0, 50.0)],
            "#ff0000",
            10.0,
        );
        let eraser = Stroke::new(
            ToolType::Eraser,
            vec![Point::new(50.0, 10.0), Point::new(50.0, 90.0)],
            "#000000",
            20.0,
        );
        let img = render(&[pen, eraser]);
        assert_eq!(pixel_rgba(&img, 50, 50).3, 0);
        assert_eq!(pixel_rgba(&img, 20, 50), (255, 0, 0, 255));
    }

    #[test]
    fn invalid_color_falls_back_to_black() {
        let img = render(&[Stroke::new(
            ToolType::Pen,
            vec![Point::new(10.0, 50.0), Point::new(90.0, 50.0)],
            "nope",
            6.0,
        )]);
        assert_eq!(pixel_rgba(&img, 50, 50), (0, 0, 0, 255));
    }

    #[test]
    fn capsule_rasterizer_matches_tiny_skia_geometry_and_clips_identically() {
        let pts = vec![
            Point::new(20.0, 25.0),
            Point::new(90.0, 35.0),
            Point::new(160.0, 140.0),
            Point::new(60.0, 165.0),
            Point::new(140.0, 60.0),
        ];
        let stroke = Stroke::new(ToolType::Pen, pts.clone(), "#ff6600", 14.0);
        let mut fast = Pixmap::new(200, 200).unwrap();
        render_stroke(&mut fast.as_mut(), &stroke, Transform::identity(), None);

        // Reference via tiny-skia stroke_path
        let mut reference = Pixmap::new(200, 200).unwrap();
        let mut paint = Paint::default();
        paint.set_color(parse_hex_color("#ff6600"));
        paint.anti_alias = true;
        let mut pb = PathBuilder::new();
        pb.move_to(pts[0].x as f32, pts[0].y as f32);
        for p in &pts[1..] {
            pb.line_to(p.x as f32, p.y as f32);
        }
        reference.stroke_path(
            &pb.finish().unwrap(),
            &paint,
            &round_stroke(14.0),
            Transform::identity(),
            None,
        );

        let mut interior_mismatches = 0usize;
        let mut rim_diffs = 0usize;
        for y in 0..200 {
            for x in 0..200 {
                let a = fast.pixel(x, y).unwrap();
                let b = reference.pixel(x, y).unwrap();
                if a != b {
                    if (a.alpha() == 255 && b.alpha() == 0) || (a.alpha() == 0 && b.alpha() == 255)
                    {
                        interior_mismatches += 1;
                    } else {
                        rim_diffs += 1;
                    }
                }
            }
        }
        assert_eq!(
            interior_mismatches, 0,
            "interior pixel mismatch vs tiny-skia"
        );
        assert!(rim_diffs < 1800, "unexpected rim differences: {rim_diffs}");

        // Verify clipped tile render is bit-for-bit identical inside the clip rect.
        let clip = LogicalRect {
            x: 50.0,
            y: 40.0,
            w: 90.0,
            h: 100.0,
        };
        let mut clipped = Pixmap::new(200, 200).unwrap();
        render_stroke(
            &mut clipped.as_mut(),
            &stroke,
            Transform::identity(),
            Some(clip),
        );
        for y in 40..140 {
            for x in 50..140 {
                assert_eq!(
                    clipped.pixel(x, y),
                    fast.pixel(x, y),
                    "clipped mismatch at ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn bitmask_rasterizer_handles_hairline_axis_aligned_narrow_and_wide_eraser() {
        // Non-multiple-of-64 dimensions + horizontal, vertical, diagonal, zero-len, hairline & wide eraser.
        for &(w, h) in &[(63u32, 65u32), (130, 17), (190, 140)] {
            let mut pix = Pixmap::new(w, h).unwrap();
            let strokes = [
                Stroke::new(
                    ToolType::Pen,
                    vec![
                        Point::new(4.0, 8.0),
                        Point::new(f64::from(w) - 5.0, 8.0),
                        Point::new(f64::from(w) - 5.0, 8.0), // zero-length segment
                        Point::new(f64::from(w) - 5.0, f64::from(h) - 5.0),
                    ],
                    "#00aa44",
                    1.0,
                ),
                Stroke::new(
                    ToolType::Pen,
                    vec![Point::new(10.0, 4.0), Point::new(50.0, 12.0)],
                    "#ff0000",
                    31.0,
                ),
                Stroke::new(
                    ToolType::Eraser,
                    vec![Point::new(20.0, 2.0), Point::new(35.0, f64::from(h) - 2.0)],
                    "#000000",
                    12.0,
                ),
            ];
            for s in &strokes {
                render_stroke(&mut pix.as_mut(), s, Transform::identity(), None);
            }
            // Verify clipped subset matches unclipped pixel-for-pixel.
            let clip = LogicalRect {
                x: 8.0,
                y: 2.0,
                w: (f64::from(w) - 16.0).max(1.0),
                h: (f64::from(h) - 4.0).max(1.0),
            };
            let mut clipped = Pixmap::new(w, h).unwrap();
            for s in &strokes {
                render_stroke(&mut clipped.as_mut(), s, Transform::identity(), Some(clip));
            }
            for y in 2..(h.saturating_sub(2)) {
                for x in 8..(w.saturating_sub(8)) {
                    assert_eq!(
                        clipped.pixel(x, y),
                        pix.pixel(x, y),
                        "mismatch at ({x},{y}) for {w}x{h}"
                    );
                }
            }
        }
    }
}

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
    let mut paint = Paint::default();
    paint.set_color(parse_hex_color(&stroke.color));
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
}

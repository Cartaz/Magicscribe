//! HiDPI double-ring circular eraser cursor rasterizer (`ui/quick/overlay_surface.py`).

use tiny_skia::{Color, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub const ERASER_CURSOR_MIN_DIAMETER: f64 = 6.0;

/// Rasterized cursor pixmap ready to attach to a Wayland `wl_surface` cursor.
#[derive(Debug, Clone)]
pub struct EraserCursorImage {
    pub pixmap: Pixmap,
    pub logical_side: u32,
    pub buffer_scale: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
}

/// Builds the double-ring (outer dark, inner light) circular eraser cursor scaled for HiDPI.
pub fn create_eraser_cursor(diameter: f64, device_pixel_ratio: f64) -> EraserCursorImage {
    let diameter = diameter.max(ERASER_CURSOR_MIN_DIAMETER);
    let ratio = device_pixel_ratio.ceil().max(1.0) as u32;
    let margin = 2.0;

    // Even logical side so ring center lands exactly on the integer hotspot.
    let mut logical_side = (diameter + 2.0 * margin).ceil() as u32;
    if !logical_side.is_multiple_of(2) {
        logical_side += 1;
    }
    let physical_side = logical_side * ratio;
    let mut pixmap = Pixmap::new(physical_side, physical_side).expect("valid cursor dimensions");

    let center = (logical_side as f32) * 0.5;
    let radius = (diameter as f32) * 0.5;
    let transform = Transform::from_scale(ratio as f32, ratio as f32);

    if let Some(circle) = PathBuilder::from_circle(center, center, radius) {
        let mut outer_paint = Paint::default();
        outer_paint.set_color(Color::from_rgba8(0, 0, 0, 160));
        outer_paint.anti_alias = true;
        let outer_stroke = Stroke {
            width: 3.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&circle, &outer_paint, &outer_stroke, transform, None);

        let mut inner_paint = Paint::default();
        inner_paint.set_color(Color::from_rgba8(255, 255, 255, 220));
        inner_paint.anti_alias = true;
        let inner_stroke = Stroke {
            width: 1.5,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(&circle, &inner_paint, &inner_stroke, transform, None);
    }

    let hotspot = (logical_side / 2) as i32;
    EraserCursorImage {
        pixmap,
        logical_side,
        buffer_scale: ratio,
        hotspot_x: hotspot,
        hotspot_y: hotspot,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eraser_cursor_uses_integer_scale_for_fractional_ratio() {
        let cursor = create_eraser_cursor(19.0, 1.5);
        assert_eq!(cursor.buffer_scale, 2);
        assert_eq!(cursor.pixmap.width() % 2, 0);
        let logical = cursor.pixmap.width() / cursor.buffer_scale;
        assert!((19..=25).contains(&logical));
    }

    #[test]
    fn eraser_cursor_is_centered_on_its_hotspot() {
        for diameter in [19.0, 20.0] {
            let cursor = create_eraser_cursor(diameter, 1.0);
            assert_eq!(cursor.pixmap.width() % 2, 0);
            assert_eq!(cursor.hotspot_x * 2, cursor.pixmap.width() as i32);
            assert_eq!(cursor.hotspot_y * 2, cursor.pixmap.height() as i32);
        }
    }

    #[test]
    fn eraser_cursor_respects_min_diameter() {
        let cursor = create_eraser_cursor(1.0, 1.0);
        assert!(cursor.logical_side >= 10);
    }
}

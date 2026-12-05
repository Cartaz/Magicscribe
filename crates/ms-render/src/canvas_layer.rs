//! Per-monitor raster cache of the committed strokes.
//!
//! - A monitor without ink holds no pixmap.
//! - Appending a stroke paints only that stroke.
//! - Undo/redo repaint only the area of the strokes that changed, replaying the strokes on top
//!   of a frozen `base` layer that holds everything beyond undo reach.

use std::rc::Rc;

use ms_core::{Point, Stroke, UNDO_MAX_DEPTH};
use tiny_skia::{Pixmap, PixmapMut, Transform};

use crate::pixels::{PxRect, copy_rect_to_argb8888, copy_tile_to_argb8888, extract_tile};
use crate::stroke_renderer::{LogicalRect, render_stroke, stroke_bounds};

/// Minimum intersecting strokes and pixel height to fan out horizontal strips across CPU cores.
const PARALLEL_MIN_STROKES: usize = 6;
const PARALLEL_MIN_HEIGHT: u32 = 256;
const PARALLEL_MAX_STRIPS: usize = 6;

#[derive(Debug, Clone, Copy)]
struct Painted {
    id: u64,
    bounds: Option<LogicalRect>,
}

pub struct CanvasLayer {
    origin: Point,
    logical_width: f64,
    logical_height: f64,
    scale: f64,
    undo_reach: usize,

    /// Strokes represented by `committed`, in order.
    painted: Vec<Painted>,
    /// `None` while no painted stroke touches this monitor.
    committed: Option<Pixmap>,
    /// Raster of `painted[..base_len]`.
    base: Option<Pixmap>,
    base_len: usize,

    /// Diagnostic counter of strokes rasterized into the cache.
    pub strokes_rasterized: usize,
}

impl CanvasLayer {
    pub fn new(origin: Point, logical_width: f64, logical_height: f64, scale: f64) -> Self {
        Self::with_undo_reach(origin, logical_width, logical_height, scale, UNDO_MAX_DEPTH)
    }

    pub fn with_undo_reach(
        origin: Point,
        logical_width: f64,
        logical_height: f64,
        scale: f64,
        undo_reach: usize,
    ) -> Self {
        Self {
            origin,
            logical_width,
            logical_height,
            scale: scale.max(1.0 / 120.0),
            undo_reach,
            painted: Vec::new(),
            committed: None,
            base: None,
            base_len: 0,
            strokes_rasterized: 0,
        }
    }

    pub fn origin(&self) -> Point {
        self.origin
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    pub fn logical_size(&self) -> (f64, f64) {
        (self.logical_width, self.logical_height)
    }

    pub fn physical_size(&self) -> (u32, u32) {
        let w = (self.logical_width * self.scale).round().max(1.0) as u32;
        let h = (self.logical_height * self.scale).round().max(1.0) as u32;
        (w, h)
    }

    pub fn holds_pixels(&self) -> bool {
        self.committed.is_some() || self.base.is_some()
    }

    /// Updates the monitor geometry; returns `true` (dropping the cache) if it changed.
    pub fn set_geometry(&mut self, origin: Point, width: f64, height: f64, scale: f64) -> bool {
        let scale = scale.max(1.0 / 120.0);
        let same = |a: f64, b: f64| (a - b).abs() <= 1e-6;
        if same(self.origin.x, origin.x)
            && same(self.origin.y, origin.y)
            && same(self.logical_width, width)
            && same(self.logical_height, height)
            && same(self.scale, scale)
        {
            return false;
        }
        self.origin = origin;
        self.logical_width = width;
        self.logical_height = height;
        self.scale = scale;
        self.painted.clear();
        self.release_layers();
        true
    }

    /// Physical pixels covered by a global logical rectangle, if it touches this monitor.
    pub fn to_px(&self, rect: LogicalRect) -> Option<PxRect> {
        let (w, h) = self.physical_size();
        let x = (rect.x - self.origin.x) * self.scale;
        let y = (rect.y - self.origin.y) * self.scale;
        PxRect::clipped(x, y, x + rect.w * self.scale, y + rect.h * self.scale, w, h)
    }

    /// Brings the cache in line with `strokes`; returns the pixels that changed.
    pub fn sync(&mut self, strokes: &[Rc<Stroke>]) -> Option<PxRect> {
        let common = self
            .painted
            .iter()
            .zip(strokes)
            .take_while(|(painted, stroke)| painted.id == stroke.id)
            .count();
        if common == self.painted.len() && common == strokes.len() {
            return None;
        }

        let removed_any = common < self.painted.len();
        let added = strokes[common..].iter().map(|stroke| Painted {
            id: stroke.id,
            bounds: stroke_bounds(stroke),
        });
        let removed = self.painted.split_off(common);
        self.painted.extend(added);
        let dirty = removed
            .iter()
            .chain(&self.painted[common..])
            .filter_map(|p| p.bounds)
            .reduce(LogicalRect::union)
            .and_then(|bounds| self.to_px(bounds));

        if strokes.is_empty() {
            self.release_layers();
            return dirty;
        }
        if self.base_len > common {
            self.base = None;
            self.base_len = 0;
        }
        let dirty = dirty?;

        if removed_any {
            self.repaint(strokes, dirty);
        } else {
            self.append(strokes, common);
        }
        self.advance_base(strokes);
        Some(dirty)
    }

    /// Writes committed ink plus the live stroke into `rect` of a full-size ARGB8888 buffer.
    pub fn paint(&self, live: Option<&Stroke>, rect: PxRect, dst: &mut [u8]) {
        let (width, _) = self.physical_size();
        let Some(live) = live else {
            match &self.committed {
                Some(layer) => copy_rect_to_argb8888(layer.data(), dst, rect, width),
                None => (0..rect.h).for_each(|row| dst[rect.row_bytes(row, width)].fill(0)),
            }
            return;
        };
        let Some(mut tile) = Self::tile(self.committed.as_ref(), rect) else {
            return;
        };
        render_stroke(
            &mut tile.as_mut(),
            live,
            self.transform(rect),
            Some(self.to_logical(rect)),
        );
        copy_tile_to_argb8888(&tile, dst, rect, width);
    }

    fn release_layers(&mut self) {
        self.committed = None;
        self.base = None;
        self.base_len = 0;
    }

    fn to_logical(&self, rect: PxRect) -> LogicalRect {
        LogicalRect {
            x: f64::from(rect.x) / self.scale + self.origin.x,
            y: f64::from(rect.y) / self.scale + self.origin.y,
            w: f64::from(rect.w) / self.scale,
            h: f64::from(rect.h) / self.scale,
        }
    }

    /// Global logical coordinates to pixels relative to the top-left corner of `rect`.
    fn transform(&self, rect: PxRect) -> Transform {
        Transform::from_translate(-(self.origin.x as f32), -(self.origin.y as f32))
            .post_scale(self.scale as f32, self.scale as f32)
            .post_translate(-(rect.x as f32), -(rect.y as f32))
    }

    fn full(&self) -> PxRect {
        let (w, h) = self.physical_size();
        PxRect::full(w, h)
    }

    /// Copy of `rect` out of a full-size layer (transparent when there is none).
    fn tile(layer: Option<&Pixmap>, rect: PxRect) -> Option<Pixmap> {
        match layer {
            Some(layer) => extract_tile(layer, rect),
            None => Pixmap::new(rect.w, rect.h),
        }
    }

    fn append(&mut self, strokes: &[Rc<Stroke>], from: usize) {
        let full = self.full();
        // When rebuilding from scratch beyond undo reach (e.g. undo of ClearAll or monitor
        // scale change with >50 strokes), rasterize the frozen prefix once into `base` and
        // copy it to `committed` instead of rasterizing the prefix twice.
        if from == 0
            && self.committed.is_none()
            && self.base.is_none()
            && strokes.len() > self.undo_reach
        {
            let target = strokes.len() - self.undo_reach;
            self.advance_base_to(strokes, target);
            let Some(mut layer) = self
                .base
                .clone()
                .or_else(|| Pixmap::new(full.w, full.h))
            else {
                return;
            };
            self.rasterize_range(&mut layer, full, strokes, target..strokes.len(), false);
            self.committed = Some(layer);
            return;
        }

        let Some(mut layer) = self
            .committed
            .take()
            .or_else(|| Pixmap::new(full.w, full.h))
        else {
            return;
        };
        self.rasterize_range(&mut layer, full, strokes, from..strokes.len(), false);
        self.committed = Some(layer);
    }

    fn repaint(&mut self, strokes: &[Rc<Stroke>], rect: PxRect) {
        let Some(mut tile) = Self::tile(self.base.as_ref(), rect) else {
            return;
        };
        self.rasterize_range(&mut tile, rect, strokes, self.base_len..strokes.len(), true);
        let full = self.full();
        if self.committed.is_none() {
            self.committed = Pixmap::new(full.w, full.h);
        }
        if let Some(layer) = &mut self.committed {
            for row in 0..rect.h {
                let src = PxRect::full(rect.w, rect.h).row_bytes(row, rect.w);
                layer.data_mut()[rect.row_bytes(row, full.w)].copy_from_slice(&tile.data()[src]);
            }
        }
    }

    /// Rasterizes every stroke in `range` whose bounds intersect `target_rect` into `target`.
    /// Splits large multi-stroke repaints into disjoint horizontal row strips across scoped
    /// threads (zero persistent threads, zero extra pixmap allocations).
    fn rasterize_range(
        &mut self,
        target: &mut Pixmap,
        target_rect: PxRect,
        strokes: &[Rc<Stroke>],
        range: std::ops::Range<usize>,
        clipped: bool,
    ) {
        let clip = self.to_logical(target_rect);
        let mut to_paint: Vec<(&Stroke, LogicalRect)> = Vec::new();
        for i in range {
            if let Some(bounds) = self.painted[i].bounds
                && bounds.intersects(&clip)
            {
                to_paint.push((&strokes[i], bounds));
            }
        }
        if to_paint.is_empty() {
            return;
        }
        self.strokes_rasterized += to_paint.len();

        let strips = if to_paint.len() >= PARALLEL_MIN_STROKES
            && target_rect.h >= PARALLEL_MIN_HEIGHT
        {
            std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(PARALLEL_MAX_STRIPS)
                .min((target_rect.h / 128) as usize)
        } else {
            1
        };

        if strips <= 1 {
            let transform = self.transform(target_rect);
            let clip_opt = clipped.then_some(clip);
            let mut pix = target.as_mut();
            for &(stroke, _) in &to_paint {
                render_stroke(&mut pix, stroke, transform, clip_opt);
            }
            return;
        }

        let origin = self.origin;
        let scale = self.scale;
        let width = target_rect.w;
        let total_h = target_rect.h;
        let rows_per_strip = total_h.div_ceil(strips as u32);
        let row_bytes = width as usize * 4;
        let jobs = &to_paint[..];

        std::thread::scope(|scope| {
            let mut chunks = target
                .data_mut()
                .chunks_mut(rows_per_strip as usize * row_bytes)
                .enumerate();
            let first = chunks.next();
            let mut handles = Vec::with_capacity(strips - 1);

            for (idx, strip_data) in chunks {
                let y0 = idx as u32 * rows_per_strip;
                let strip_h = (strip_data.len() / row_bytes) as u32;
                let strip_rect = PxRect {
                    x: target_rect.x,
                    y: target_rect.y + y0,
                    w: width,
                    h: strip_h,
                };
                handles.push(scope.spawn(move || {
                    render_strip(strip_data, strip_rect, origin, scale, jobs);
                }));
            }

            if let Some((_, first_data)) = first {
                let strip_h = (first_data.len() / row_bytes) as u32;
                let strip_rect = PxRect {
                    x: target_rect.x,
                    y: target_rect.y,
                    w: width,
                    h: strip_h,
                };
                render_strip(first_data, strip_rect, origin, scale, jobs);
            }

            for handle in handles {
                let _ = handle.join();
            }
        });
    }

    /// Incrementally freezes strokes that can no longer be undone, avoiding multi-stroke
    /// stall spikes and capping undo replay depth to `undo_reach`.
    fn advance_base(&mut self, strokes: &[Rc<Stroke>]) {
        if strokes.len() <= self.base_len + self.undo_reach {
            return;
        }
        let target = strokes.len() - self.undo_reach;
        self.advance_base_to(strokes, target);
    }

    fn advance_base_to(&mut self, strokes: &[Rc<Stroke>], target: usize) {
        let full = self.full();
        let clip = self.to_logical(full);
        let any_on_monitor = (self.base_len..target)
            .any(|i| self.painted[i].bounds.is_some_and(|b| b.intersects(&clip)));
        if !any_on_monitor {
            self.base_len = target;
            return;
        }
        let Some(mut base) = self
            .base
            .take()
            .or_else(|| Pixmap::new(full.w, full.h))
        else {
            return;
        };
        self.rasterize_range(&mut base, full, strokes, self.base_len..target, false);
        self.base = Some(base);
        self.base_len = target;
    }
}

fn render_strip(
    strip_data: &mut [u8],
    strip_rect: PxRect,
    origin: Point,
    scale: f64,
    jobs: &[(&Stroke, LogicalRect)],
) {
    let Some(mut pix) = PixmapMut::from_bytes(strip_data, strip_rect.w, strip_rect.h) else {
        return;
    };
    let strip_clip = LogicalRect {
        x: f64::from(strip_rect.x) / scale + origin.x,
        y: f64::from(strip_rect.y) / scale + origin.y,
        w: f64::from(strip_rect.w) / scale,
        h: f64::from(strip_rect.h) / scale,
    };
    let transform = Transform::from_translate(-(origin.x as f32), -(origin.y as f32))
        .post_scale(scale as f32, scale as f32)
        .post_translate(-(strip_rect.x as f32), -(strip_rect.y as f32));
    for &(stroke, bounds) in jobs {
        if bounds.intersects(&strip_clip) {
            render_stroke(&mut pix, stroke, transform, Some(strip_clip));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pixels::copy_rgba_to_argb8888;
    use ms_core::{AppController, SettingsData, ToolType};

    const SIDE: u32 = 96;

    fn layer(reach: usize) -> CanvasLayer {
        let side = f64::from(SIDE);
        CanvasLayer::with_undo_reach(Point::new(0.0, 0.0), side, side, 1.0, reach)
    }

    fn controller() -> AppController {
        AppController::new(SettingsData::default())
    }

    fn draw(controller: &mut AppController, tool: ToolType, points: &[(f64, f64)]) {
        let points = points.iter().map(|&(x, y)| Point::new(x, y)).collect();
        controller.finalize_stroke(Stroke::new(tool, points, "#ff0000", 5.0));
    }

    fn paint_full(layer: &CanvasLayer, live: Option<&Stroke>) -> Vec<u8> {
        let mut out = vec![0xAA; (SIDE * SIDE * 4) as usize];
        layer.paint(live, PxRect::full(SIDE, SIDE), &mut out);
        out
    }

    fn reference(strokes: &[Rc<Stroke>]) -> Vec<u8> {
        let mut frame = Pixmap::new(SIDE, SIDE).unwrap();
        for stroke in strokes {
            render_stroke(&mut frame.as_mut(), stroke, Transform::identity(), None);
        }
        let mut out = vec![0; frame.data().len()];
        copy_rgba_to_argb8888(frame.data(), &mut out);
        out
    }

    /// Clipping a path moves its edges by rounding errors: a few edge pixels may be off by one
    /// of the 16 coverage levels of `tiny-skia`.
    fn assert_same(actual: &[u8], expected: &[u8]) {
        let diffs: Vec<u8> = actual
            .iter()
            .zip(expected)
            .map(|(a, b)| a.abs_diff(*b))
            .filter(|diff| *diff > 1)
            .collect();
        assert!(diffs.iter().all(|diff| *diff <= 17), "{diffs:?}");
        assert!(diffs.len() < actual.len() / 400, "{} differ", diffs.len());
    }

    #[test]
    fn empty_canvas_holds_no_pixels_and_clear_releases_them() {
        let mut controller = controller();
        let mut layer = layer(2);
        assert_eq!(layer.sync(controller.strokes()), None);
        assert!(!layer.holds_pixels());

        for i in 0..8 {
            let y = 5.0 + 10.0 * f64::from(i);
            draw(&mut controller, ToolType::Pen, &[(5.0, y), (80.0, y)]);
        }
        layer.sync(controller.strokes());
        assert!(layer.holds_pixels());

        controller.clear_screen();
        assert!(layer.sync(controller.strokes()).is_some());
        assert!(!layer.holds_pixels());

        controller.undo();
        layer.sync(controller.strokes());
        assert_same(&paint_full(&layer, None), &reference(controller.strokes()));
    }

    #[test]
    fn strokes_on_another_monitor_cost_nothing() {
        let mut controller = controller();
        let mut layer = layer(50);
        draw(
            &mut controller,
            ToolType::Pen,
            &[(500.0, 500.0), (600.0, 600.0)],
        );
        assert_eq!(layer.sync(controller.strokes()), None);
        assert!(!layer.holds_pixels());

        draw(
            &mut controller,
            ToolType::Pen,
            &[(10.0, 10.0), (20.0, 20.0)],
        );
        assert!(layer.sync(controller.strokes()).is_some());
        assert_same(&paint_full(&layer, None), &reference(controller.strokes()));
    }

    #[test]
    fn appending_paints_one_stroke_and_live_frames_paint_none() {
        let mut controller = controller();
        let mut layer = layer(50);
        for y in [5.0, 15.0, 25.0] {
            draw(&mut controller, ToolType::Pen, &[(5.0, y), (20.0, y)]);
        }
        layer.sync(controller.strokes());
        assert_eq!(layer.strokes_rasterized, 3);

        let live = Stroke::new(
            ToolType::Pen,
            vec![Point::new(5.0, 40.0), Point::new(60.0, 40.0)],
            "#ff0000",
            5.0,
        );
        for _ in 0..20 {
            assert_eq!(layer.sync(controller.strokes()), None);
            paint_full(&layer, Some(&live));
        }
        assert_eq!(layer.strokes_rasterized, 3);

        controller.finalize_stroke(live.clone());
        let with_live = paint_full(&layer, Some(&live));
        layer.sync(controller.strokes());
        assert_eq!(layer.strokes_rasterized, 4);
        assert_same(&paint_full(&layer, None), &with_live);
    }

    #[test]
    fn undo_repaints_only_the_strokes_under_the_removed_one() {
        let mut controller = controller();
        let mut layer = layer(50);
        for i in 0..6 {
            let y = 5.0 + 15.0 * f64::from(i);
            draw(&mut controller, ToolType::Pen, &[(5.0, y), (80.0, y)]);
        }
        draw(
            &mut controller,
            ToolType::Eraser,
            &[(40.0, 2.0), (40.0, 25.0)],
        );
        layer.sync(controller.strokes());
        assert_same(&paint_full(&layer, None), &reference(controller.strokes()));

        let before = layer.strokes_rasterized;
        controller.undo();
        let dirty = layer.sync(controller.strokes()).unwrap();
        assert!(dirty.w < 30 && dirty.h < 50, "{dirty:?}");
        assert!(layer.strokes_rasterized - before <= 3);
        assert_same(&paint_full(&layer, None), &reference(controller.strokes()));
    }

    #[test]
    fn every_history_step_matches_a_full_render_with_bounded_work() {
        let reach = 3;
        let mut controller = controller();
        let mut layer = layer(reach);
        for i in 0..20 {
            let y = 3.0 + 4.0 * f64::from(i);
            let before = layer.strokes_rasterized;
            match i % 4 {
                0 => draw(
                    &mut controller,
                    ToolType::Pen,
                    &[(5.0, y), (90.0, 90.0 - y)],
                ),
                1 => draw(&mut controller, ToolType::Eraser, &[(y, 5.0), (y, 90.0)]),
                2 => draw(
                    &mut controller,
                    ToolType::Circle,
                    &[(y, 10.0), (90.0, 80.0)],
                ),
                _ => draw(
                    &mut controller,
                    ToolType::Smooth,
                    &[(5.0, y), (50.0, 90.0), (90.0, y)],
                ),
            }
            layer.sync(controller.strokes());
            assert!(layer.strokes_rasterized - before <= reach + 2);
            assert_same(&paint_full(&layer, None), &reference(controller.strokes()));
        }
        for undo in [true, true, false, true, true, false, false, false] {
            let before = layer.strokes_rasterized;
            if undo {
                controller.undo();
            } else {
                controller.redo();
            }
            layer.sync(controller.strokes());
            assert!(layer.strokes_rasterized - before <= 2 * reach);
            assert_same(&paint_full(&layer, None), &reference(controller.strokes()));
        }
    }

    #[test]
    fn partial_paint_leaves_the_rest_of_the_buffer_alone() {
        let mut controller = controller();
        let mut layer = layer(50);
        draw(&mut controller, ToolType::Pen, &[(5.0, 50.0), (90.0, 50.0)]);
        layer.sync(controller.strokes());
        let mut out = vec![0xAA; (SIDE * SIDE * 4) as usize];
        let rect = PxRect {
            x: 40,
            y: 45,
            w: 10,
            h: 10,
        };
        layer.paint(None, rect, &mut out);
        let full = paint_full(&layer, None);
        for y in 0..SIDE {
            for x in 0..SIDE {
                let i = ((y * SIDE + x) * 4) as usize;
                let inside = (40..50).contains(&x) && (45..55).contains(&y);
                let expected = if inside {
                    &full[i..i + 4]
                } else {
                    &[0xAA; 4][..]
                };
                assert_eq!(&out[i..i + 4], expected);
            }
        }
    }

    #[test]
    fn fractional_scale_and_offset_monitors_map_strokes_correctly() {
        let mut controller = controller();
        let mut layer = CanvasLayer::new(Point::new(1920.0, 100.0), 64.0, 64.0, 1.5);
        draw(
            &mut controller,
            ToolType::Pen,
            &[(1940.0, 110.0), (1940.0, 150.0)],
        );
        let dirty = layer.sync(controller.strokes()).unwrap();
        assert!(dirty.x <= 30 && dirty.x + dirty.w >= 31);
        let mut out = vec![0; 96 * 96 * 4];
        layer.paint(None, PxRect::full(96, 96), &mut out);
        let alpha = |x: usize, y: usize| out[(y * 96 + x) * 4 + 3];
        assert_eq!(alpha(30, 40), 255);
        assert_eq!(alpha(60, 40), 0);
        assert!(layer.set_geometry(Point::new(1920.0, 100.0), 64.0, 64.0, 2.0));
        assert!(!layer.holds_pixels());
    }

    #[test]
    fn parallel_strip_render_matches_single_threaded_reference() {
        let mut controller = controller();
        for i in 0..12 {
            let y = 20.0 + 35.0 * f64::from(i);
            let tool = match i % 4 {
                0 => ToolType::Pen,
                1 => ToolType::Smooth,
                2 => ToolType::Circle,
                _ => ToolType::Eraser,
            };
            draw(
                &mut controller,
                tool,
                &[(15.0, y), (200.0, y + 60.0), (460.0, y - 10.0)],
            );
        }
        let (w, h) = (512u32, 512u32);
        let mut layer = CanvasLayer::new(Point::new(0.0, 0.0), f64::from(w), f64::from(h), 1.0);
        layer.sync(controller.strokes());
        let mut actual = vec![0u8; (w * h * 4) as usize];
        layer.paint(None, PxRect::full(w, h), &mut actual);

        let mut frame = Pixmap::new(w, h).unwrap();
        for stroke in controller.strokes() {
            render_stroke(&mut frame.as_mut(), stroke, Transform::identity(), None);
        }
        let mut expected = vec![0u8; frame.data().len()];
        copy_rgba_to_argb8888(frame.data(), &mut expected);
        assert_same(&actual, &expected);
    }
}

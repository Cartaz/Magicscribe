//! Two-tier per-monitor stroke cache (`base_layer` beyond undo reach + incremental `committed_layer`).
//!
//! Matches `ui/quick/drawing_canvas.py` invariants:
//! - Empty canvas allocates NO full-screen pixmap (`committed_layer == None`).
//! - Appending a stroke paints only the newly added stroke onto `committed_layer`.
//! - Undo/redo/clear/resize rebuilds from `base_layer`, redrawing at most `2 * undo_reach` strokes.

use ms_core::{Point, Stroke, UNDO_MAX_DEPTH};
use tiny_skia::{Pixmap, PixmapMut, Transform};

use crate::stroke_renderer::{render_stroke, render_strokes};

#[derive(Debug, Clone, Copy, PartialEq)]
struct LayerSpec {
    phys_w: u32,
    phys_h: u32,
    scale: f64,
    origin_x: f64,
    origin_y: f64,
}

fn fits(pixmap: Option<&Pixmap>, spec: Option<LayerSpec>, target: LayerSpec) -> bool {
    pixmap.is_some()
        && spec.is_some_and(|s| {
            s.phys_w == target.phys_w
                && s.phys_h == target.phys_h
                && (s.scale - target.scale).abs() < 1e-6
                && (s.origin_x - target.origin_x).abs() < 1e-6
                && (s.origin_y - target.origin_y).abs() < 1e-6
        })
}

fn starts_with_ids(strokes: &[Stroke], prefix_ids: &[u64]) -> bool {
    prefix_ids.len() <= strokes.len()
        && prefix_ids
            .iter()
            .zip(strokes.iter())
            .all(|(&id, s)| id != 0 && s.id == id)
}

pub struct CanvasLayer {
    global_origin: Point,
    logical_width: f64,
    logical_height: f64,
    scale: f64,
    undo_reach: usize,

    committed_layer: Option<Pixmap>,
    committed_spec: Option<LayerSpec>,
    layer_stroke_ids: Vec<u64>,
    layer_stale: bool,

    base_layer: Option<Pixmap>,
    base_spec: Option<LayerSpec>,
    base_stroke_ids: Vec<u64>,

    /// Diagnostic counter incremented by the number of strokes rasterized into layers.
    pub strokes_rasterized: usize,
}

impl CanvasLayer {
    pub fn new(global_origin: Point, logical_width: f64, logical_height: f64, scale: f64) -> Self {
        Self::with_undo_reach(
            global_origin,
            logical_width,
            logical_height,
            scale,
            UNDO_MAX_DEPTH,
        )
    }

    pub fn with_undo_reach(
        global_origin: Point,
        logical_width: f64,
        logical_height: f64,
        scale: f64,
        undo_reach: usize,
    ) -> Self {
        Self {
            global_origin,
            logical_width,
            logical_height,
            scale: scale.max(1.0 / 120.0),
            undo_reach,
            committed_layer: None,
            committed_spec: None,
            layer_stroke_ids: Vec::new(),
            layer_stale: true,
            base_layer: None,
            base_spec: None,
            base_stroke_ids: Vec::new(),
            strokes_rasterized: 0,
        }
    }

    pub fn global_origin(&self) -> Point {
        self.global_origin
    }

    pub fn physical_size(&self) -> (u32, u32) {
        let w = (self.logical_width * self.scale).ceil().max(1.0) as u32;
        let h = (self.logical_height * self.scale).ceil().max(1.0) as u32;
        (w, h)
    }

    pub fn has_committed_layer(&self) -> bool {
        self.committed_layer.is_some()
    }

    pub fn set_geometry(&mut self, origin: Point, logical_w: f64, logical_h: f64, scale: f64) {
        let scale = scale.max(1.0 / 120.0);
        let changed = (self.global_origin.x - origin.x).abs() > 1e-6
            || (self.global_origin.y - origin.y).abs() > 1e-6
            || (self.logical_width - logical_w).abs() > 1e-6
            || (self.logical_height - logical_h).abs() > 1e-6
            || (self.scale - scale).abs() > 1e-6;
        if !changed {
            return;
        }
        self.global_origin = origin;
        self.logical_width = logical_w;
        self.logical_height = logical_h;
        self.scale = scale;
        self.committed_layer = None;
        self.committed_spec = None;
        self.base_layer = None;
        self.base_spec = None;
        self.base_stroke_ids.clear();
        self.layer_stale = true;
    }

    pub fn mark_history_changed(&mut self) {
        self.layer_stale = true;
    }

    fn current_spec(&self) -> LayerSpec {
        let (phys_w, phys_h) = self.physical_size();
        LayerSpec {
            phys_w,
            phys_h,
            scale: self.scale,
            origin_x: self.global_origin.x,
            origin_y: self.global_origin.y,
        }
    }

    fn world_to_physical(&self) -> Transform {
        Transform::from_translate(
            -(self.global_origin.x as f32),
            -(self.global_origin.y as f32),
        )
        .post_scale(self.scale as f32, self.scale as f32)
    }

    /// Composes `committed_layer` + optional live `current_stroke` into `target`.
    /// `target` must match `self.physical_size()`.
    pub fn compose_frame(
        &mut self,
        target: &mut PixmapMut<'_>,
        strokes: &[Stroke],
        current_stroke: Option<&Stroke>,
        annotations_visible: bool,
    ) {
        if !annotations_visible {
            target.data_mut().fill(0);
            return;
        }

        self.ensure_committed_layer(strokes);
        if let Some(layer) = &self.committed_layer
            && layer.data().len() == target.data_mut().len()
        {
            target.data_mut().copy_from_slice(layer.data());
        } else {
            target.data_mut().fill(0);
        }

        if let Some(live) = current_stroke {
            let transform = self.world_to_physical();
            render_stroke(target, live, transform);
        }
    }

    fn ensure_committed_layer(&mut self, strokes: &[Stroke]) {
        let spec = self.current_spec();
        if !self.layer_stale {
            if self.layer_stroke_ids.is_empty() {
                return;
            }
            if fits(self.committed_layer.as_ref(), self.committed_spec, spec) {
                return;
            }
        }

        let previous_ids = std::mem::take(&mut self.layer_stroke_ids);
        self.layer_stroke_ids = strokes.iter().map(|s| s.id).collect();
        self.layer_stale = false;

        if strokes.is_empty() {
            self.committed_layer = None;
            self.committed_spec = None;
            return;
        }

        let transform = self.world_to_physical();
        if fits(self.committed_layer.as_ref(), self.committed_spec, spec)
            && strokes.len() == previous_ids.len() + 1
            && starts_with_ids(strokes, &previous_ids)
        {
            if let Some(layer) = self.committed_layer.as_mut() {
                render_strokes(
                    &mut layer.as_mut(),
                    &strokes[strokes.len() - 1..],
                    transform,
                );
                self.strokes_rasterized += 1;
            }
        } else {
            self.committed_layer = None;
            self.committed_spec = None;
            let covered = self.update_frozen_base(strokes, spec, transform);
            let mut layer = if let Some(base) = &self.base_layer {
                base.clone()
            } else {
                match Pixmap::new(spec.phys_w, spec.phys_h) {
                    Some(p) => p,
                    None => return,
                }
            };
            let tail = &strokes[covered..];
            if !tail.is_empty() {
                render_strokes(&mut layer.as_mut(), tail, transform);
                self.strokes_rasterized += tail.len();
            }
            self.committed_layer = Some(layer);
            self.committed_spec = Some(spec);
        }
        let _ = self.update_frozen_base(strokes, spec, transform);
    }

    fn update_frozen_base(
        &mut self,
        strokes: &[Stroke],
        spec: LayerSpec,
        transform: Transform,
    ) -> usize {
        if !(fits(self.base_layer.as_ref(), self.base_spec, spec)
            && self.base_stroke_ids.len() <= strokes.len()
            && starts_with_ids(strokes, &self.base_stroke_ids))
        {
            self.base_layer = None;
            self.base_spec = None;
            self.base_stroke_ids.clear();
        }

        let covered = self.base_stroke_ids.len();
        let target = strokes.len().saturating_sub(self.undo_reach);
        if target.saturating_sub(covered) > self.undo_reach
            || (self.base_layer.is_none() && target > 0)
        {
            let mut advanced = if let Some(base) = &self.base_layer {
                base.clone()
            } else {
                match Pixmap::new(spec.phys_w, spec.phys_h) {
                    Some(p) => p,
                    None => return 0,
                }
            };
            let slice = &strokes[covered..target];
            if !slice.is_empty() {
                render_strokes(&mut advanced.as_mut(), slice, transform);
                self.strokes_rasterized += slice.len();
            }
            self.base_layer = Some(advanced);
            self.base_spec = Some(spec);
            self.base_stroke_ids = strokes[..target].iter().map(|s| s.id).collect();
            return target;
        }
        covered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_core::{AppController, SettingsData, ToolType};

    fn paint(layer: &mut CanvasLayer, controller: &AppController, live: Option<&Stroke>) -> Pixmap {
        let (w, h) = layer.physical_size();
        let mut frame = Pixmap::new(w, h).unwrap();
        layer.compose_frame(
            &mut frame.as_mut(),
            controller.strokes(),
            live,
            controller.is_visible(),
        );
        frame
    }

    fn reference(strokes: &[Stroke], size: u32) -> Pixmap {
        let mut frame = Pixmap::new(size, size).unwrap();
        render_strokes(&mut frame.as_mut(), strokes, Transform::identity());
        frame
    }

    #[test]
    fn empty_canvas_holds_no_layer() {
        let controller = AppController::new(SettingsData::default());
        let mut layer = CanvasLayer::new(Point::new(0.0, 0.0), 64.0, 64.0, 1.0);
        let _ = paint(&mut layer, &controller, None);
        assert!(!layer.has_committed_layer());
    }

    #[test]
    fn live_frames_reuse_committed_strokes_layer() {
        let mut controller = AppController::new(SettingsData::default());
        let mut layer = CanvasLayer::new(Point::new(0.0, 0.0), 64.0, 64.0, 1.0);
        for y in [5.0, 10.0, 15.0] {
            controller.finalize_stroke(Stroke::new(
                ToolType::Pen,
                vec![Point::new(5.0, y), Point::new(20.0, y)],
                "#ff0000",
                5.0,
            ));
        }
        layer.mark_history_changed();

        // Simulate 20 live frames
        let mut live = Stroke::new(ToolType::Pen, vec![Point::new(5.0, 40.0)], "#ff0000", 5.0);
        let mut last_img = Pixmap::new(64, 64).unwrap();
        for x in 6..26 {
            live.points.push(Point::new(f64::from(x), 40.0));
            last_img = paint(&mut layer, &controller, Some(&live));
        }
        // Only 3 history strokes rasterized once across all 20 live frames!
        assert_eq!(layer.strokes_rasterized, 3);
        assert!(last_img.pixel(10, 5).unwrap().alpha() > 0);
        assert!(last_img.pixel(20, 40).unwrap().alpha() > 0);

        // Committing appends only 1 stroke
        controller.finalize_stroke(live);
        layer.mark_history_changed();
        let img = paint(&mut layer, &controller, None);
        assert_eq!(layer.strokes_rasterized, 4);
        assert!(img.pixel(20, 40).unwrap().alpha() > 0);

        // Visibility toggle does not touch history
        controller.toggle_visibility();
        let hidden = paint(&mut layer, &controller, None);
        assert_eq!(hidden.pixel(10, 5).unwrap().alpha(), 0);
        controller.toggle_visibility();
        let _ = paint(&mut layer, &controller, None);
        assert_eq!(layer.strokes_rasterized, 4);

        // Undo rebuilds 3 strokes
        controller.undo();
        layer.mark_history_changed();
        let img = paint(&mut layer, &controller, None);
        assert_eq!(layer.strokes_rasterized, 7);
        assert_eq!(img.pixel(20, 40).unwrap().alpha(), 0);
        assert!(img.pixel(10, 15).unwrap().alpha() > 0);
    }

    #[test]
    fn history_rebuilds_are_bounded_by_undo_reach() {
        let reach = 2;
        let mut controller = AppController::new(SettingsData::default());
        let mut layer = CanvasLayer::with_undo_reach(Point::new(0.0, 0.0), 64.0, 64.0, 1.0, reach);

        for i in 0..12 {
            let y = 3.0 + 5.0 * f64::from(i);
            let before = layer.strokes_rasterized;
            controller.finalize_stroke(Stroke::new(
                ToolType::Pen,
                vec![Point::new(5.0, y), Point::new(60.0, y)],
                "#ff0000",
                3.0,
            ));
            layer.mark_history_changed();
            let img = paint(&mut layer, &controller, None);
            let delta = layer.strokes_rasterized - before;
            assert!(delta <= reach + 2, "delta={delta}");
            assert_eq!(img.data(), reference(controller.strokes(), 64).data());
        }

        for op in [0, 1, 2] {
            let before = layer.strokes_rasterized;
            if op < 2 {
                controller.undo();
            } else {
                controller.redo();
            }
            layer.mark_history_changed();
            let img = paint(&mut layer, &controller, None);
            let delta = layer.strokes_rasterized - before;
            assert!(delta <= 2 * reach, "delta={delta}");
            assert_eq!(img.data(), reference(controller.strokes(), 64).data());
        }

        let before = layer.strokes_rasterized;
        controller.clear_screen();
        layer.mark_history_changed();
        let _ = paint(&mut layer, &controller, None);
        assert_eq!(layer.strokes_rasterized - before, 0);
        assert!(!layer.has_committed_layer());

        let before = layer.strokes_rasterized;
        controller.undo();
        layer.mark_history_changed();
        let img = paint(&mut layer, &controller, None);
        assert!(layer.strokes_rasterized - before <= 2 * reach);
        assert_eq!(img.data(), reference(controller.strokes(), 64).data());
    }
}

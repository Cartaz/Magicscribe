//! The stroke being drawn right now, reporting which area each pointer event invalidates.

use ms_core::{Point, Stroke, ToolType};

use crate::stroke_renderer::{LogicalRect, stroke_pad};

#[derive(Debug, Clone)]
pub struct LiveStroke {
    stroke: Stroke,
    bounds: LogicalRect,
}

impl LiveStroke {
    pub fn begin(mut stroke: Stroke, point: Point) -> Self {
        stroke.points.push(point);
        if stroke.is_shape() {
            stroke.points.push(point);
        }
        let bounds = LogicalRect::around([point], stroke_pad(stroke.size)).expect("one point");
        Self { stroke, bounds }
    }

    pub fn stroke(&self) -> &Stroke {
        &self.stroke
    }

    /// Area covered by the stroke as currently drawn.
    pub fn bounds(&self) -> LogicalRect {
        self.bounds
    }

    pub fn tip(&self) -> Option<Point> {
        self.stroke.points.last().copied()
    }

    /// Moves the stroke tip to `point` and returns the area that has to be repainted.
    pub fn extend(&mut self, point: Point) -> LogicalRect {
        let pad = stroke_pad(self.stroke.size);
        let previous = self.stroke.points.last().copied().unwrap_or(point);
        let segment = LogicalRect::around([previous, point], pad).expect("two points");
        if self.stroke.is_shape() {
            let start = self.stroke.points[0];
            *self.stroke.points.last_mut().expect("two points") = point;
            let before = self.bounds;
            self.bounds = LogicalRect::around([start, point], pad).expect("two points");
            return before.union(self.bounds);
        }
        self.stroke.points.push(point);
        self.bounds = self.bounds.union(segment);
        if self.stroke.tool_type == ToolType::Smooth {
            // The filtered curve lags behind the pointer: any part of its end may move.
            self.bounds
        } else {
            segment
        }
    }

    /// Consumes the stroke, adding its last point; also returns the area to repaint.
    pub fn finish(mut self, point: Point) -> (Stroke, LogicalRect) {
        let dirty = self.extend(point).union(self.bounds);
        (self.stroke, dirty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn begin(tool: ToolType) -> LiveStroke {
        LiveStroke::begin(
            Stroke::new(tool, Vec::new(), "#ff0000", 10.0),
            Point::new(100.0, 100.0),
        )
    }

    #[test]
    fn pen_invalidates_only_its_newest_segment() {
        let mut live = begin(ToolType::Pen);
        live.extend(Point::new(1000.0, 100.0));
        let dirty = live.extend(Point::new(1010.0, 100.0));
        assert_eq!((dirty.x, dirty.w), (991.0, 28.0));
        assert_eq!((live.bounds().x, live.bounds().w), (91.0, 928.0));
    }

    #[test]
    fn shrinking_shape_invalidates_the_area_it_leaves() {
        let mut live = begin(ToolType::Rect);
        live.extend(Point::new(300.0, 300.0));
        let dirty = live.extend(Point::new(150.0, 150.0));
        assert!(dirty.x + dirty.w >= 300.0);
        assert!(live.bounds().x + live.bounds().w < 200.0);
        live.extend(Point::new(300.0, 300.0));
        let (stroke, dirty) = live.finish(Point::new(160.0, 160.0));
        assert!(dirty.x + dirty.w >= 300.0);
        assert_eq!(
            stroke.points,
            [Point::new(100.0, 100.0), Point::new(160.0, 160.0)]
        );
    }

    #[test]
    fn smooth_invalidates_the_whole_stroke() {
        let mut live = begin(ToolType::Smooth);
        live.extend(Point::new(300.0, 100.0));
        let dirty = live.extend(Point::new(310.0, 100.0));
        assert_eq!(dirty, live.bounds());
    }
}

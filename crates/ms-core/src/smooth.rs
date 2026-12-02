//! Append-stable smooth stroke mathematics.
//!
//! 1. Resamples raw pointer polylines at fixed arc-length spacing (`32.0` logical px),
//!    discarding trailing partial segments so appending new points never alters earlier controls.
//! 2. Applies a strong causal EMA low-pass filter (`alpha = 0.28`).
//! 3. Evaluates a local uniform cubic B-spline (`[p0, p0, *filtered]`) plus a live
//!    quadratic Bezier tail connecting the consolidated spline tip to the latest raw pointer.

use crate::models::Point;

pub const SMOOTH_CONTROL_SPACING: f64 = 32.0;
pub const SMOOTH_ALPHA: f64 = 0.28;

/// One cubic Bezier segment `b0 -> (b1, b2) -> b3` produced by the uniform B-spline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CubicSegment {
    pub b0: Point,
    pub b1: Point,
    pub b2: Point,
    pub b3: Point,
}

/// Live quadratic tail `start -> control -> end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadTail {
    pub start: Point,
    pub control: Point,
    pub end: Point,
}

/// Resamples a polyline at fixed arc-length spacing in an append-stable manner.
pub fn resample_smooth_controls(points: &[Point], spacing: f64) -> Vec<Point> {
    if points.is_empty() {
        return Vec::new();
    }
    if spacing <= 0.0 {
        return points.to_vec();
    }

    let mut sampled = vec![points[0]];
    let mut distance_since_sample = 0.0;
    let mut previous = points[0];

    for &current in &points[1..] {
        let mut start_x = previous.x;
        let mut start_y = previous.y;
        let end_x = current.x;
        let end_y = current.y;
        let mut dx = end_x - start_x;
        let mut dy = end_y - start_y;
        let mut segment_length = dx.hypot(dy);

        while segment_length > 0.0 && distance_since_sample + segment_length >= spacing {
            let needed = spacing - distance_since_sample;
            let ratio = needed / segment_length;
            let sample = Point::new(start_x + dx * ratio, start_y + dy * ratio);
            sampled.push(sample);

            start_x = sample.x;
            start_y = sample.y;
            dx = end_x - start_x;
            dy = end_y - start_y;
            segment_length = dx.hypot(dy);
            distance_since_sample = 0.0;
        }

        distance_since_sample += segment_length;
        previous = current;
    }

    sampled
}

/// Spatial arc-length resampling followed by causal EMA low-pass (`alpha = 0.28`).
pub fn smooth_points(points: &[Point]) -> Vec<Point> {
    let sampled = resample_smooth_controls(points, SMOOTH_CONTROL_SPACING);
    if sampled.is_empty() {
        return Vec::new();
    }

    let mut filtered = Vec::with_capacity(sampled.len());
    filtered.push(sampled[0]);
    let keep = 1.0 - SMOOTH_ALPHA;
    for &current in &sampled[1..] {
        let previous = *filtered.last().expect("non-empty");
        filtered.push(Point::new(
            keep * previous.x + SMOOTH_ALPHA * current.x,
            keep * previous.y + SMOOTH_ALPHA * current.y,
        ));
    }
    filtered
}

/// Uniform cubic B-spline segments from filtered control points.
/// Returns `(start_point, cubic_segments, end_point)`.
pub fn smooth_spline_segments(filtered: &[Point]) -> Option<(Point, Vec<CubicSegment>, Point)> {
    if filtered.is_empty() {
        return None;
    }
    if filtered.len() == 1 {
        return Some((filtered[0], Vec::new(), filtered[0]));
    }

    let mut controls = Vec::with_capacity(filtered.len() + 2);
    controls.push(filtered[0]);
    controls.push(filtered[0]);
    controls.extend_from_slice(filtered);

    let mut segments = Vec::with_capacity(controls.len().saturating_sub(3));
    for w in controls.windows(4) {
        let (p0, p1, p2, p3) = (w[0], w[1], w[2], w[3]);
        let b0 = Point::new(
            (p0.x + 4.0 * p1.x + p2.x) / 6.0,
            (p0.y + 4.0 * p1.y + p2.y) / 6.0,
        );
        let b1 = Point::new((2.0 * p1.x + p2.x) / 3.0, (2.0 * p1.y + p2.y) / 3.0);
        let b2 = Point::new((p1.x + 2.0 * p2.x) / 3.0, (p1.y + 2.0 * p2.y) / 3.0);
        let b3 = Point::new(
            (p1.x + 4.0 * p2.x + p3.x) / 6.0,
            (p1.y + 4.0 * p2.y + p3.y) / 6.0,
        );
        segments.push(CubicSegment { b0, b1, b2, b3 });
    }

    let start = segments.first().map(|s| s.b0).unwrap_or(filtered[0]);
    let end = segments.last().map(|s| s.b3).unwrap_or(start);
    Some((start, segments, end))
}

/// Computes the full smooth stroke geometry: consolidated B-spline body + live quadratic tail.
pub fn build_smooth_geometry(
    raw_points: &[Point],
) -> Option<(Point, Vec<CubicSegment>, Option<QuadTail>)> {
    let filtered = smooth_points(raw_points);
    let (start, segments, current_pos) = smooth_spline_segments(&filtered)?;
    let tail = raw_points
        .last()
        .zip(filtered.last())
        .map(|(&raw, &filt)| QuadTail {
            start: current_pos,
            control: filt,
            end: raw,
        });
    Some((start, segments, tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dense_polyline(vertices: &[Point], step: f64) -> Vec<Point> {
        let mut points = Vec::new();
        for w in vertices.windows(2) {
            let (start, end) = (w[0], w[1]);
            let dist = (end.x - start.x).hypot(end.y - start.y);
            let count = ((dist / step) as usize).max(1);
            for i in 0..count {
                let t = i as f64 / count as f64;
                points.push(Point::new(
                    start.x + (end.x - start.x) * t,
                    start.y + (end.y - start.y) * t,
                ));
            }
        }
        if let Some(&last) = vertices.last() {
            points.push(last);
        }
        points
    }

    fn path_elements(points: &[Point]) -> Vec<Point> {
        let filtered = smooth_points(points);
        let Some((start, segs, _)) = smooth_spline_segments(&filtered) else {
            return Vec::new();
        };
        let mut out = vec![start];
        for s in segs {
            out.push(s.b1);
            out.push(s.b2);
            out.push(s.b3);
        }
        out
    }

    #[test]
    fn smooth_path_prefix_is_stable_when_points_are_appended() {
        let vertices = [
            Point::new(0.0, 0.0),
            Point::new(80.0, 50.0),
            Point::new(160.0, 5.0),
            Point::new(240.0, 70.0),
            Point::new(320.0, 15.0),
            Point::new(400.0, 65.0),
        ];
        let base = dense_polyline(&vertices[..4], 2.0);
        let mut extended = base[..base.len() - 1].to_vec();
        extended.extend(dense_polyline(&vertices[3..], 2.0));

        let before = path_elements(&base);
        let after = path_elements(&extended);

        assert!(!before.is_empty());
        assert!(after.len() > before.len());
        for (old, new) in before.iter().zip(after.iter()) {
            assert!((new.x - old.x).abs() < 1e-6);
            assert!((new.y - old.y).abs() < 1e-6);
        }
    }

    #[test]
    fn smooth_spatial_resampling_collapses_dense_mouse_events() {
        let points = dense_polyline(&[Point::new(0.0, 0.0), Point::new(320.0, 0.0)], 1.0);
        let controls = resample_smooth_controls(&points, SMOOTH_CONTROL_SPACING);
        assert!(points.len() > 300);
        assert!((8..=12).contains(&controls.len()));
    }

    #[test]
    fn smooth_filter_softens_spatial_pointer_turns() {
        let points = dense_polyline(
            &[
                Point::new(0.0, 0.0),
                Point::new(80.0, 0.0),
                Point::new(120.0, 80.0),
                Point::new(200.0, 0.0),
            ],
            2.0,
        );
        let sampled = resample_smooth_controls(&points, SMOOTH_CONTROL_SPACING);
        let filtered = smooth_points(&points);
        assert_eq!(filtered.len(), sampled.len());
        assert!(filtered.len() >= 4);
        assert!(
            sampled[1..]
                .iter()
                .zip(filtered[1..].iter())
                .any(|(r, s)| (r.x - s.x).abs() > 1.0 || (r.y - s.y).abs() > 1.0)
        );
    }

    #[test]
    fn smooth_path_rounds_a_deliberate_corner() {
        let points = dense_polyline(
            &[
                Point::new(0.0, 0.0),
                Point::new(120.0, 0.0),
                Point::new(120.0, 120.0),
                Point::new(240.0, 120.0),
            ],
            2.0,
        );
        // The raw polyline passes through (120, 0); the smoothed body must cut that corner.
        let nearest = path_elements(&points)
            .iter()
            .map(|p| (p.x - 120.0).hypot(p.y))
            .fold(f64::INFINITY, f64::min);
        assert!(nearest > 8.0, "corner not rounded, nearest={nearest}");
    }

    #[test]
    fn dense_mouse_zigzag_becomes_visibly_sinuous() {
        let vertices = [
            Point::new(0.0, 0.0),
            Point::new(100.0, 80.0),
            Point::new(200.0, 0.0),
            Point::new(300.0, 80.0),
            Point::new(400.0, 0.0),
            Point::new(500.0, 80.0),
            Point::new(600.0, 0.0),
        ];
        let points = dense_polyline(&vertices, 2.0);
        let controls = smooth_points(&points);
        let elems = path_elements(&points);
        let min_y = elems.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let max_y = elems.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
        let height = max_y - min_y;

        assert!(points.len() > 300);
        assert!(controls.len() < points.len() / 8);
        assert!(height < 60.0, "height={height}");
        assert!(height > 20.0, "height={height}");
    }
}

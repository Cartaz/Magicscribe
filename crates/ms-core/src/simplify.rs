//! Polyline simplification for committed freehand strokes.

use crate::models::Point;

/// Maximum distance (logical px) a dropped point may have from the simplified line.
pub const SIMPLIFY_TOLERANCE: f64 = 0.1;

fn distance_to_segment(p: Point, a: Point, b: Point) -> f64 {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (p.x - (a.x + t * dx)).hypot(p.y - (a.y + t * dy))
}

/// Ramer-Douglas-Peucker: keeps both endpoints and every point farther than `tolerance`.
pub fn simplify_polyline(points: &[Point], tolerance: f64) -> Vec<Point> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let last = points.len() - 1;
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[last] = true;

    let mut spans = vec![(0, last)];
    while let Some((start, end)) = spans.pop() {
        let (mut farthest, mut distance) = (start, 0.0);
        for (i, &p) in points.iter().enumerate().take(end).skip(start + 1) {
            let d = distance_to_segment(p, points[start], points[end]);
            if d > distance {
                (farthest, distance) = (i, d);
            }
        }
        if distance > tolerance {
            keep[farthest] = true;
            spans.push((start, farthest));
            spans.push((farthest, end));
        }
    }

    points
        .iter()
        .zip(keep)
        .filter_map(|(&p, keep)| keep.then_some(p))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straight_dense_line_collapses_to_its_endpoints() {
        let points: Vec<Point> = (0..500)
            .map(|i| Point::new(f64::from(i) * 0.3, 7.0))
            .collect();
        let simplified = simplify_polyline(&points, SIMPLIFY_TOLERANCE);
        assert_eq!(simplified, vec![points[0], points[499]]);
    }

    #[test]
    fn every_dropped_point_stays_within_tolerance() {
        let points: Vec<Point> = (0..2000)
            .map(|i| {
                let t = f64::from(i) * 0.01;
                Point::new(t * 60.0, 200.0 + 90.0 * t.sin())
            })
            .collect();
        let simplified = simplify_polyline(&points, SIMPLIFY_TOLERANCE);
        assert!(simplified.len() < points.len() / 5);
        for &p in &points {
            let nearest = simplified
                .windows(2)
                .map(|w| distance_to_segment(p, w[0], w[1]))
                .fold(f64::INFINITY, f64::min);
            assert!(nearest <= SIMPLIFY_TOLERANCE + 1e-9);
        }
    }

    #[test]
    fn back_and_forth_scribble_keeps_its_extremes() {
        let points = [0.0, 50.0, 100.0, 50.0, 0.0].map(|x| Point::new(x, 0.0));
        let simplified = simplify_polyline(&points, SIMPLIFY_TOLERANCE);
        assert!(simplified.contains(&Point::new(100.0, 0.0)));
    }

    #[test]
    fn click_without_movement_keeps_both_points() {
        let points = [Point::new(3.0, 4.0); 2];
        assert_eq!(simplify_polyline(&points, SIMPLIFY_TOLERANCE), points);
    }
}

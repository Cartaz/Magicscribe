//! Rendering benchmark: `cargo run --release -p ms-render --bin bench_renderer`.

use std::time::Instant;

use ms_core::{AppController, Point, SettingsData, Stroke, ToolType};
use ms_render::{CanvasLayer, PxRect, render_stroke, stroke_bounds};
use tiny_skia::{Pixmap, Transform};

fn make_strokes(tool_type: ToolType, stroke_count: usize, points_per_stroke: usize) -> Vec<Stroke> {
    let mut strokes = Vec::with_capacity(stroke_count);
    for si in 0..stroke_count {
        let mut points = Vec::with_capacity(points_per_stroke);
        for pi in 0..points_per_stroke {
            points.push(Point::new(
                f64::from(((pi * 7 + si * 23) % 1920) as u32),
                f64::from(((pi * 5 + si * 31) % 1080) as u32),
            ));
        }
        strokes.push(Stroke::new(tool_type, points, "#ff6600", 5.0));
    }
    strokes
}

fn measure_case(name: &str, strokes: &[Stroke], repetitions: usize) {
    let mut image = Pixmap::new(1920, 1080).unwrap();
    let mut timings = Vec::with_capacity(repetitions);
    for repetition in 0..=repetitions {
        image.data_mut().fill(0);
        let t0 = Instant::now();
        for stroke in strokes {
            render_stroke(&mut image.as_mut(), stroke, Transform::identity(), None);
        }
        // The first repetition is a warmup.
        if repetition > 0 {
            timings.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    print_stats(name, strokes, &mut timings);
}

fn measure_live_frame(name: &str, history: &[Stroke], repetitions: usize) {
    let mut controller = AppController::new(SettingsData::default());
    for s in history {
        controller.finalize_stroke(s.clone());
    }
    let mut layer = CanvasLayer::new(Point::new(0.0, 0.0), 1920.0, 1080.0, 1.0);
    layer.sync(controller.strokes());

    let mut live = Stroke::new(ToolType::Pen, Vec::with_capacity(201), "#ff0000", 5.0);
    live.points.push(Point::new(100.0, 100.0));
    for i in 0..200 {
        live.points.push(Point::new(
            100.0 + f64::from(i * 3),
            100.0 + f64::from(i % 40),
        ));
    }

    let rect = layer
        .to_px(stroke_bounds(&live).expect("live stroke has points"))
        .expect("live stroke is on screen");
    let full = PxRect::full(1920, 1080);
    let mut frame = vec![0u8; full.w as usize * full.h as usize * 4];
    let mut timings = Vec::with_capacity(repetitions);
    for repetition in 0..=repetitions {
        let t0 = Instant::now();
        layer.paint(Some(&live), rect, &mut frame);
        if repetition > 0 {
            timings.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
    }
    print_stats(name, history, &mut timings);
}

/// Undoes and redoes the last stroke of `history`.
fn measure_undo(name: &str, history: &[Stroke], repetitions: usize) {
    let mut controller = AppController::new(SettingsData::default());
    for s in history {
        controller.finalize_stroke(s.clone());
    }
    let mut layer = CanvasLayer::new(Point::new(0.0, 0.0), 1920.0, 1080.0, 1.0);
    layer.sync(controller.strokes());
    let mut timings = Vec::with_capacity(repetitions);
    for _ in 0..repetitions {
        controller.undo();
        let t0 = Instant::now();
        layer.sync(controller.strokes());
        timings.push(t0.elapsed().as_secs_f64() * 1000.0);
        controller.redo();
        layer.sync(controller.strokes());
    }
    print_stats(name, history, &mut timings);
}

/// Handwriting-like strokes: 1000 points 2 px apart, spread over the screen.
fn make_handwriting(stroke_count: usize) -> Vec<Stroke> {
    (0..stroke_count)
        .map(|si| {
            let (x0, y0) = (
                (si % 8) as f64 * 220.0 + 60.0,
                (si / 8) as f64 * 140.0 + 80.0,
            );
            let points = (0..1000)
                .map(|pi| {
                    let t = f64::from(pi) * 2.0 / 40.0;
                    Point::new(x0 + t + 60.0 * (t * 0.31).cos(), y0 + 40.0 * t.sin())
                })
                .collect();
            Stroke::new(ToolType::Pen, points, "#ff6600", 5.0)
        })
        .collect()
}

fn print_stats(name: &str, strokes: &[Stroke], timings: &mut [f64]) {
    timings.sort_by(|a, b| a.total_cmp(b));
    let mean = timings.iter().sum::<f64>() / timings.len() as f64;
    let median = timings[timings.len() / 2];
    let min = timings[0];
    let max = *timings.last().unwrap();
    let pts: usize = strokes.iter().map(|s| s.points.len()).sum();
    println!(
        "{name}: strokes={} points={} mean={mean:.3}ms median={median:.3}ms min={min:.3}ms max={max:.3}ms",
        strokes.len(),
        pts
    );
}

fn main() {
    let repetitions = 5;
    let pen_strokes = make_strokes(ToolType::Pen, 50, 1000);
    let smooth_strokes = make_strokes(ToolType::Smooth, 25, 1000);

    measure_case("pen_history", &pen_strokes, repetitions);
    measure_case("smooth_history", &smooth_strokes, repetitions);
    measure_live_frame("live_frame_pen_history", &pen_strokes, repetitions);
    measure_live_frame("live_frame_smooth_history", &smooth_strokes, repetitions);
    measure_undo("undo_screen_filling_strokes", &pen_strokes, repetitions);
    measure_undo("undo_handwriting", &make_handwriting(50), repetitions);
}

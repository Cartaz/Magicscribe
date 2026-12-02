//! CPU SIMD rendering engine (`tiny-skia` + `resvg` + `ab_glyph`) for MagicScribe:
//! - Pixel-exact stroke rasterization (Pen, Smooth, Eraser `BlendMode::Clear`, Line, Rect, Circle)
//! - Two-tier per-monitor canvas cache (frozen base beyond undo reach + incremental committed layer)
//! - HiDPI double-ring circular eraser cursor
//! - Pixel-exact Dark Neumorphism toolbar & floating palette chrome renderer

pub mod canvas_layer;
pub mod chrome_renderer;
pub mod eraser_cursor;
pub mod stroke_renderer;

pub use canvas_layer::CanvasLayer;
pub use chrome_renderer::{ChromeRenderer, ControlRenderState, FloatingRenderState};
pub use eraser_cursor::{EraserCursorImage, create_eraser_cursor};
pub use stroke_renderer::{
    LogicalRect, parse_hex_color, render_stroke, render_strokes, stroke_bounds,
};

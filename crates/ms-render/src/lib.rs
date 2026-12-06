//! CPU rendering engine (`tiny-skia` + `resvg` + `ab_glyph`) for MagicScribe:
//! - Stroke rasterization (Pen, Smooth, Eraser `BlendMode::Clear`, Line, Rect, Circle)
//! - Per-monitor canvas cache with partial repaints
//! - HiDPI double-ring circular eraser cursor
//! - Dark Neumorphism toolbar, floating palette and tooltip renderer

pub mod canvas_layer;
pub mod chrome_renderer;
pub mod eraser_cursor;
pub mod gpu;
pub mod live_stroke;
pub mod pixels;
pub mod stroke_renderer;

pub use canvas_layer::CanvasLayer;
pub use chrome_renderer::{
    ChromeRenderer, ControlRenderState, FLOATING_DOT_CENTER, TOOLTIP_HEIGHT,
};
pub use eraser_cursor::{EraserCursorImage, create_eraser_cursor};
pub use gpu::{GpuCanvas, GpuContext};
pub use live_stroke::LiveStroke;
pub use pixels::{
    PxRect, copy_rect_to_argb8888, copy_rgba_to_argb8888, copy_tile_to_argb8888, extract_tile,
};
pub use stroke_renderer::{LogicalRect, parse_hex_color, render_stroke, stroke_bounds};

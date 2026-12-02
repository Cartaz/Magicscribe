//! Exact toolbar/floating-palette layout geometry, hit-testing, and 1:1 minimize/restore alignment.

use crate::constants::COLOR_PRESETS;
use crate::models::{Point, ToolType};

pub const PANEL_WIDTH: f64 = 104.0;
pub const PANEL_SURFACE_MARGIN: f64 = 12.0;
pub const PANEL_VIEWPORT_MARGIN: f64 = 4.0;
pub const PANEL_COLUMN_Y_PAD: f64 = 10.0;
pub const PANEL_COLUMN_WIDTH: f64 = 64.0;
pub const PANEL_COLUMN_SPACING: f64 = 5.0;

// Height of the toolbar column:
// 48 (logo) + 24 (toggle) + 1 (div) + 284 (6*44 + 5*4 tools) + 1 (div)
// + 188 (4*44 + 3*4 actions) + 1 (div) + 42 (size) + 32 (colors) + 8*5 (spacings) = 661
pub const TOOLBAR_COLUMN_HEIGHT: f64 = 661.0;
pub const PANEL_PREFERRED_HEIGHT: f64 = TOOLBAR_COLUMN_HEIGHT + 52.0; // 713.0

// Center of logoButton relative to toolbarHost origin:
// x = 104/2 = 52.0
// y = 12 (surface margin) + 4 (viewport margin) + 10 (column top) + 24 (half of 48) = 50.0
pub const CONTROL_LOGO_OFFSET_X: f64 = 52.0;
pub const CONTROL_LOGO_OFFSET_Y: f64 = 50.0;

pub const FLOATING_SIZE: f64 = 58.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlHitTarget {
    Logo,
    DrawingToggle,
    Tool(ToolType),
    VisibilityToggle,
    Undo,
    Redo,
    Clear,
    SizeSlider,
    ColorSwatch(usize),
    SurfaceBackground,
}

/// Precomputed logical widget rectangles inside the `104 × H` toolbar host coordinate space.
#[derive(Debug, Clone)]
pub struct ControlPanelLayout {
    pub panel_width: f64,
    pub panel_height: f64,
    pub surface_rect: Rect,
    pub viewport_rect: Rect,
    pub scroll_offset: f64,
    pub max_scroll: f64,
    pub logo_rect: Rect,
    pub drawing_toggle_rect: Rect,
    pub divider1_y: f64,
    pub tool_rects: [(ToolType, Rect); 6],
    pub divider2_y: f64,
    pub visibility_rect: Rect,
    pub undo_rect: Rect,
    pub redo_rect: Rect,
    pub clear_rect: Rect,
    pub divider3_y: f64,
    pub size_label_center: Point,
    pub slider_rect: Rect,
    pub slider_track_rect: Rect,
    pub color_rects: [Rect; 8],
}

impl ControlPanelLayout {
    pub fn compute(screen_height: f64, scroll_offset: f64) -> Self {
        let safe_height = if screen_height > 0.0 {
            screen_height
        } else {
            PANEL_PREFERRED_HEIGHT + 40.0
        };
        let panel_height = PANEL_PREFERRED_HEIGHT.min(safe_height - 40.0).max(160.0);
        let surface_rect = Rect::new(
            PANEL_SURFACE_MARGIN,
            PANEL_SURFACE_MARGIN,
            PANEL_WIDTH - 2.0 * PANEL_SURFACE_MARGIN,
            panel_height - 2.0 * PANEL_SURFACE_MARGIN,
        );
        let viewport_rect = Rect::new(
            surface_rect.x + PANEL_VIEWPORT_MARGIN,
            surface_rect.y + PANEL_VIEWPORT_MARGIN,
            surface_rect.w - 2.0 * PANEL_VIEWPORT_MARGIN,
            surface_rect.h - 2.0 * PANEL_VIEWPORT_MARGIN,
        );
        let content_height = TOOLBAR_COLUMN_HEIGHT + 2.0 * PANEL_COLUMN_Y_PAD;
        let max_scroll = (content_height - viewport_rect.h).max(0.0);
        let scroll = scroll_offset.clamp(0.0, max_scroll);

        let col_x = viewport_rect.x + (viewport_rect.w - PANEL_COLUMN_WIDTH) * 0.5;
        let center_x = col_x + PANEL_COLUMN_WIDTH * 0.5;
        let mut y = viewport_rect.y + PANEL_COLUMN_Y_PAD - scroll;

        let logo_rect = Rect::new(center_x - 24.0, y, 48.0, 48.0);
        y += 48.0 + PANEL_COLUMN_SPACING;

        let drawing_toggle_rect = Rect::new(center_x - 18.0, y, 36.0, 24.0);
        y += 24.0 + PANEL_COLUMN_SPACING;

        let divider1_y = y;
        y += 1.0 + PANEL_COLUMN_SPACING;

        let mut tool_rects = [(ToolType::Pen, Rect::new(0.0, 0.0, 0.0, 0.0)); 6];
        for (i, tool) in ToolType::ALL.iter().enumerate() {
            tool_rects[i] = (*tool, Rect::new(center_x - 22.0, y, 44.0, 44.0));
            y += 44.0;
            if i + 1 < 6 {
                y += 4.0;
            }
        }
        y += PANEL_COLUMN_SPACING;

        let divider2_y = y;
        y += 1.0 + PANEL_COLUMN_SPACING;

        let visibility_rect = Rect::new(center_x - 22.0, y, 44.0, 44.0);
        y += 44.0 + 4.0;
        let undo_rect = Rect::new(center_x - 22.0, y, 44.0, 44.0);
        y += 44.0 + 4.0;
        let redo_rect = Rect::new(center_x - 22.0, y, 44.0, 44.0);
        y += 44.0 + 4.0;
        let clear_rect = Rect::new(center_x - 22.0, y, 44.0, 44.0);
        y += 44.0 + PANEL_COLUMN_SPACING;

        let divider3_y = y;
        y += 1.0 + PANEL_COLUMN_SPACING;

        // SIZE section (height 42: label at top, 26px slider at bottom)
        let size_label_center = Point::new(center_x, y + 6.0);
        let slider_rect = Rect::new(col_x, y + 16.0, PANEL_COLUMN_WIDTH, 26.0);
        let slider_track_rect = Rect::new(
            slider_rect.x,
            slider_rect.y + (slider_rect.h - 6.0) * 0.5,
            slider_rect.w,
            6.0,
        );
        y += 42.0 + PANEL_COLUMN_SPACING;

        // 4x2 color swatches: width 60, height 32, 12x12 each, spacing 4
        let grid_x = center_x - 30.0;
        let mut color_rects = [Rect::new(0.0, 0.0, 0.0, 0.0); 8];
        for (i, rect) in color_rects.iter_mut().enumerate() {
            let col = (i % 4) as f64;
            let row = (i / 4) as f64;
            *rect = Rect::new(grid_x + col * 16.0, y + row * 16.0, 12.0, 12.0);
        }

        Self {
            panel_width: PANEL_WIDTH,
            panel_height,
            surface_rect,
            viewport_rect,
            scroll_offset: scroll,
            max_scroll,
            logo_rect,
            drawing_toggle_rect,
            divider1_y,
            tool_rects,
            divider2_y,
            visibility_rect,
            undo_rect,
            redo_rect,
            clear_rect,
            divider3_y,
            size_label_center,
            slider_rect,
            slider_track_rect,
            color_rects,
        }
    }

    /// Vertical center of a control, used to anchor its tooltip.
    pub fn target_center_y(&self, target: ControlHitTarget) -> f64 {
        let rect = match target {
            ControlHitTarget::Logo => self.logo_rect,
            ControlHitTarget::DrawingToggle => self.drawing_toggle_rect,
            ControlHitTarget::Tool(tool) => self.tool_rects[tool.index()].1,
            ControlHitTarget::VisibilityToggle => self.visibility_rect,
            ControlHitTarget::Undo => self.undo_rect,
            ControlHitTarget::Redo => self.redo_rect,
            ControlHitTarget::Clear => self.clear_rect,
            ControlHitTarget::SizeSlider => self.slider_rect,
            ControlHitTarget::ColorSwatch(i) => self.color_rects[i.min(7)],
            ControlHitTarget::SurfaceBackground => self.surface_rect,
        };
        rect.center().y
    }

    pub fn hit_test(&self, x: f64, y: f64) -> Option<ControlHitTarget> {
        if !self.surface_rect.contains(x, y) {
            return None;
        }
        if self.viewport_rect.contains(x, y) {
            if self.logo_rect.contains(x, y) {
                return Some(ControlHitTarget::Logo);
            }
            if self.drawing_toggle_rect.contains(x, y) {
                return Some(ControlHitTarget::DrawingToggle);
            }
            for (tool, rect) in self.tool_rects {
                if rect.contains(x, y) {
                    return Some(ControlHitTarget::Tool(tool));
                }
            }
            if self.visibility_rect.contains(x, y) {
                return Some(ControlHitTarget::VisibilityToggle);
            }
            if self.undo_rect.contains(x, y) {
                return Some(ControlHitTarget::Undo);
            }
            if self.redo_rect.contains(x, y) {
                return Some(ControlHitTarget::Redo);
            }
            if self.clear_rect.contains(x, y) {
                return Some(ControlHitTarget::Clear);
            }
            if self.slider_rect.contains(x, y) {
                return Some(ControlHitTarget::SizeSlider);
            }
            for (i, rect) in self.color_rects.iter().enumerate() {
                if rect.contains(x, y) {
                    return Some(ControlHitTarget::ColorSwatch(i));
                }
            }
        }
        Some(ControlHitTarget::SurfaceBackground)
    }

    /// Maps a local X pointer coordinate on the slider into an integer size `1..=100`.
    pub fn slider_value_for_x(&self, local_x: f64) -> u32 {
        let usable = (self.slider_rect.w - 14.0).max(1.0);
        let t = ((local_x - (self.slider_rect.x + 7.0)) / usable).clamp(0.0, 1.0);
        (1.0 + t * 99.0).round().clamp(1.0, 100.0) as u32
    }

    /// Center X of the 14px circular slider handle for size `1..=100`.
    pub fn slider_handle_center_x(&self, size: f64) -> f64 {
        let t = ((size - 1.0) / 99.0).clamp(0.0, 1.0);
        self.slider_rect.x + 7.0 + t * (self.slider_rect.w - 14.0)
    }

    pub fn color_preset(index: usize) -> Option<&'static str> {
        COLOR_PRESETS.get(index).copied()
    }
}

/// Shell visibility & positioning coordinator enforcing 1:1 logo <-> floating-icon alignment.
#[derive(Debug, Clone, PartialEq)]
pub struct ShellGeometry {
    pub screen_width: f64,
    pub screen_height: f64,
    pub control_x: f64,
    pub control_y: f64,
    pub floating_x: f64,
    pub floating_y: f64,
    pub control_visible: bool,
    pub floating_visible: bool,
    pub scroll_offset: f64,
}

impl ShellGeometry {
    pub fn new(screen_width: f64, screen_height: f64) -> Self {
        Self {
            screen_width,
            screen_height,
            control_x: 20.0,
            control_y: 20.0,
            floating_x: 20.0,
            floating_y: 20.0,
            control_visible: false,
            floating_visible: false,
            scroll_offset: 0.0,
        }
    }

    pub fn control_panel_height(&self) -> f64 {
        ControlPanelLayout::compute(self.screen_height, self.scroll_offset).panel_height
    }

    pub fn control_logo_center(&self) -> Point {
        Point::new(
            self.control_x + CONTROL_LOGO_OFFSET_X,
            self.control_y + CONTROL_LOGO_OFFSET_Y - self.scroll_offset,
        )
    }

    pub fn floating_center(&self) -> Point {
        Point::new(
            self.floating_x + FLOATING_SIZE * 0.5,
            self.floating_y + FLOATING_SIZE * 0.5,
        )
    }

    pub fn show_control_panel(&mut self) {
        self.floating_visible = false;
        self.control_visible = true;
    }

    pub fn minimize_to_floating(&mut self) {
        // The icon takes the place of the logo, which may be scrolled out of view.
        self.scroll_offset = 0.0;
        let logo_center = self.control_logo_center();
        self.floating_x = logo_center.x - FLOATING_SIZE * 0.5;
        self.floating_y = logo_center.y - FLOATING_SIZE * 0.5;
        self.clamp_floating();
        self.control_visible = false;
        self.floating_visible = true;
    }

    pub fn restore_control_panel(&mut self) {
        // 1:1 alignment applies ONLY when truly restoring from floating palette.
        if self.floating_visible {
            let floating_center = self.floating_center();
            let logo_center = self.control_logo_center();
            self.control_x += floating_center.x - logo_center.x;
            self.control_y += floating_center.y - logo_center.y;
            // Near the screen edges a reachable toolbar wins over perfect alignment.
            self.clamp_control();
        }
        self.show_control_panel();
    }

    pub fn move_control_to(&mut self, x: f64, y: f64) {
        self.control_x = x;
        self.control_y = y;
        self.clamp_control();
    }

    pub fn move_floating_to(&mut self, x: f64, y: f64) {
        self.floating_x = x;
        self.floating_y = y;
        self.clamp_floating();
    }

    pub fn set_screen_size(&mut self, width: f64, height: f64) {
        self.screen_width = width;
        self.screen_height = height;
        self.scroll_offset = ControlPanelLayout::compute(height, self.scroll_offset).scroll_offset;
        self.clamp_control();
        self.clamp_floating();
    }

    pub fn clamp_control(&mut self) {
        let max_x = (self.screen_width - PANEL_WIDTH).max(0.0);
        let max_y = (self.screen_height - self.control_panel_height()).max(0.0);
        self.control_x = self.control_x.clamp(0.0, max_x);
        self.control_y = self.control_y.clamp(0.0, max_y);
    }

    pub fn clamp_floating(&mut self) {
        let max_x = (self.screen_width - FLOATING_SIZE).max(0.0);
        let max_y = (self.screen_height - FLOATING_SIZE).max(0.0);
        self.floating_x = self.floating_x.clamp(0.0, max_x);
        self.floating_y = self.floating_y.clamp(0.0, max_y);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logo_center_matches_the_floating_palette_offset() {
        let layout = ControlPanelLayout::compute(1080.0, 0.0);
        assert_eq!(layout.logo_rect.center(), Point::new(52.0, 50.0));
        assert_eq!(layout.panel_height, 713.0);
    }

    #[test]
    fn minimize_and_restore_preserve_1_to_1_logo_alignment() {
        let mut geom = ShellGeometry::new(1920.0, 1080.0);
        geom.control_x = 100.0;
        geom.control_y = 200.0;
        geom.show_control_panel();

        geom.minimize_to_floating();
        assert!(!geom.control_visible);
        assert!(geom.floating_visible);
        assert_eq!(geom.floating_center(), Point::new(152.0, 250.0));

        // Drag floating icon to center (400, 300) -> top-left (371, 271)
        geom.move_floating_to(371.0, 271.0);
        geom.restore_control_panel();
        assert!(geom.control_visible);
        assert!(!geom.floating_visible);
        assert_eq!(geom.control_x, 348.0);
        assert_eq!(geom.control_y, 250.0);
    }

    #[test]
    fn restore_when_not_minimized_does_not_move_toolbar() {
        let mut geom = ShellGeometry::new(1920.0, 1080.0);
        geom.control_x = 100.0;
        geom.control_y = 200.0;
        geom.floating_x = 371.0;
        geom.floating_y = 571.0;
        geom.show_control_panel();

        geom.restore_control_panel();
        assert_eq!(geom.control_x, 100.0);
        assert_eq!(geom.control_y, 200.0);
    }

    #[test]
    fn restore_at_the_screen_bottom_keeps_the_toolbar_reachable() {
        let mut geom = ShellGeometry::new(1920.0, 1080.0);
        geom.show_control_panel();
        geom.minimize_to_floating();
        geom.move_floating_to(1900.0, 1060.0);
        geom.restore_control_panel();
        assert!(geom.control_x + PANEL_WIDTH <= 1920.0);
        assert!(geom.control_y + geom.control_panel_height() <= 1080.0);
    }

    #[test]
    fn hit_test_finds_every_control_at_its_center() {
        let layout = ControlPanelLayout::compute(1080.0, 0.0);
        let mut targets = vec![
            (layout.logo_rect, ControlHitTarget::Logo),
            (layout.drawing_toggle_rect, ControlHitTarget::DrawingToggle),
            (layout.visibility_rect, ControlHitTarget::VisibilityToggle),
            (layout.undo_rect, ControlHitTarget::Undo),
            (layout.redo_rect, ControlHitTarget::Redo),
            (layout.clear_rect, ControlHitTarget::Clear),
            (layout.slider_rect, ControlHitTarget::SizeSlider),
        ];
        targets.extend(
            layout
                .tool_rects
                .map(|(t, r)| (r, ControlHitTarget::Tool(t))),
        );
        targets.extend((0..8).map(|i| (layout.color_rects[i], ControlHitTarget::ColorSwatch(i))));
        for (rect, target) in targets {
            let center = rect.center();
            assert_eq!(layout.hit_test(center.x, center.y), Some(target));
            assert_eq!(layout.target_center_y(target), center.y);
        }
        assert_eq!(layout.hit_test(2.0, 2.0), None);
        assert_eq!(
            layout.hit_test(52.0, layout.surface_rect.y + 1.0),
            Some(ControlHitTarget::SurfaceBackground)
        );
    }

    #[test]
    fn slider_maps_its_handle_back_to_the_same_size() {
        let layout = ControlPanelLayout::compute(1080.0, 0.0);
        for size in 1..=100 {
            let x = layout.slider_handle_center_x(f64::from(size));
            assert_eq!(layout.slider_value_for_x(x), size);
        }
        assert_eq!(layout.slider_value_for_x(-500.0), 1);
        assert_eq!(layout.slider_value_for_x(500.0), 100);
    }

    #[test]
    fn short_screens_scroll_and_clamp_the_offset() {
        let tall = ControlPanelLayout::compute(1080.0, 50.0);
        assert_eq!((tall.max_scroll, tall.scroll_offset), (0.0, 0.0));

        let short = ControlPanelLayout::compute(540.0, 9999.0);
        assert_eq!(short.panel_height, 500.0);
        assert_eq!(short.scroll_offset, short.max_scroll);
        let last_swatch = short.color_rects[7];
        let bottom = short.viewport_rect.y + short.viewport_rect.h;
        assert!(last_swatch.y + last_swatch.h <= bottom);
        // Controls scrolled above the viewport must not receive clicks.
        assert!(short.logo_rect.y < short.viewport_rect.y);
        assert_eq!(
            short.hit_test(52.0, short.surface_rect.y + 1.0),
            Some(ControlHitTarget::SurfaceBackground)
        );
    }

    #[test]
    fn minimizing_a_scrolled_toolbar_does_not_move_it() {
        let mut geom = ShellGeometry::new(1920.0, 600.0);
        geom.show_control_panel();
        geom.scroll_offset = 150.0;
        geom.minimize_to_floating();
        geom.restore_control_panel();
        assert_eq!((geom.control_x, geom.control_y), (20.0, 20.0));
    }

    #[test]
    fn taller_screen_resets_the_scroll_and_keeps_the_logo_aligned() {
        let mut geom = ShellGeometry::new(1920.0, 600.0);
        geom.show_control_panel();
        geom.scroll_offset = 150.0;
        geom.set_screen_size(1920.0, 1080.0);
        assert_eq!(geom.scroll_offset, 0.0);

        let before = (geom.control_x, geom.control_y);
        geom.minimize_to_floating();
        geom.restore_control_panel();
        assert_eq!((geom.control_x, geom.control_y), before);
    }
}

//! Dark Neumorphism renderer for the toolbar, the floating palette and the tooltips.
//!
//! The pulsing status dot is drawn separately ([`ChromeRenderer::draw_status_dot`]) so that its
//! animation never re-rasterizes the rest of the toolbar.

use std::collections::HashMap;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont, point};
use ms_core::Point;
use ms_core::layout::Rect as LRect;
use ms_core::{COLOR_PRESETS, ControlHitTarget, ControlPanelLayout, ToolType};
use resvg::usvg;
use tiny_skia::{
    BlendMode, Color, FillRule, Mask, Paint, Path, PathBuilder, Pixmap, PixmapMut, PixmapPaint,
    Rect, Stroke, Transform,
};

use crate::pixels::PxRect;
use crate::stroke_renderer::parse_hex_color;

// Embedded so the binary does not depend on installed assets.
const SVG_LOGO: &[u8] = include_bytes!("../../../assets/icons/toolbar/logo.svg");
const SVG_PEN: &[u8] = include_bytes!("../../../assets/icons/toolbar/pen.svg");
const SVG_ERASER: &[u8] = include_bytes!("../../../assets/icons/toolbar/eraser.svg");
const SVG_LINE: &[u8] = include_bytes!("../../../assets/icons/toolbar/line.svg");
const SVG_RECT: &[u8] = include_bytes!("../../../assets/icons/toolbar/rect.svg");
const SVG_CIRCLE: &[u8] = include_bytes!("../../../assets/icons/toolbar/circle.svg");
const SVG_SMOOTH: &[u8] = include_bytes!("../../../assets/icons/toolbar/smooth.svg");
const SVG_EYE: &[u8] = include_bytes!("../../../assets/icons/toolbar/eye.svg");
const SVG_UNDO: &[u8] = include_bytes!("../../../assets/icons/toolbar/undo.svg");
const SVG_REDO: &[u8] = include_bytes!("../../../assets/icons/toolbar/redo.svg");
const SVG_TRASH: &[u8] = include_bytes!("../../../assets/icons/toolbar/trash.svg");

fn surface_color() -> Color {
    Color::from_rgba8(0x14, 0x14, 0x14, 0xff)
}
fn accent_color() -> Color {
    Color::from_rgba8(0xff, 0x66, 0x00, 0xff)
}
const TEXT_PRIMARY: (u8, u8, u8) = (0xe1, 0xe1, 0xe1);
const TEXT_DIM: (u8, u8, u8) = (0x5a, 0x5a, 0x5a);
const ACCENT_RGB: (u8, u8, u8) = (0xff, 0x66, 0x00);
const ACCENT_BORDER_OPACITY: f32 = 0.58;

const STATUS_DOT_DIAMETER: f64 = 10.0;
const STATUS_DOT_GLOW: f64 = 16.0;
/// Center of the status dot inside the floating palette.
pub const FLOATING_DOT_CENTER: Point = Point { x: 47.0, y: 47.0 };

pub const TOOLTIP_HEIGHT: f64 = 26.0;
const TOOLTIP_PADDING: f64 = 10.0;
const TOOLTIP_FONT_PX: f32 = 11.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum IconId {
    Logo,
    Pen,
    Eraser,
    Line,
    Rect,
    Circle,
    Smooth,
    Eye,
    Undo,
    Redo,
    Trash,
}

impl IconId {
    fn from_tool(t: ToolType) -> Self {
        match t {
            ToolType::Pen => Self::Pen,
            ToolType::Eraser => Self::Eraser,
            ToolType::Line => Self::Line,
            ToolType::Rect => Self::Rect,
            ToolType::Circle => Self::Circle,
            ToolType::Smooth => Self::Smooth,
        }
    }

    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Logo => SVG_LOGO,
            Self::Pen => SVG_PEN,
            Self::Eraser => SVG_ERASER,
            Self::Line => SVG_LINE,
            Self::Rect => SVG_RECT,
            Self::Circle => SVG_CIRCLE,
            Self::Smooth => SVG_SMOOTH,
            Self::Eye => SVG_EYE,
            Self::Undo => SVG_UNDO,
            Self::Redo => SVG_REDO,
            Self::Trash => SVG_TRASH,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ShadowKey {
    w: u32,
    h: u32,
    radius_tenths: u16,
    variant: ShadowVariant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ShadowVariant {
    RaisedSoft,
    RaisedHover,
    RaisedDisabled,
    AccentGlow,
    DotGlow,
}

#[derive(Debug, Clone)]
pub struct ControlRenderState<'a> {
    pub annotations_visible: bool,
    pub can_undo: bool,
    pub can_redo: bool,
    pub current_tool: ToolType,
    pub current_color: &'a str,
    pub current_size: f64,
    pub color_available: bool,
    pub hovered: Option<ControlHitTarget>,
    pub pressed: Option<ControlHitTarget>,
}

/// `(icon, side in pixels, tint)`.
type IconKey = (IconId, u32, Option<(u8, u8, u8)>);

pub struct ChromeRenderer {
    trees: HashMap<IconId, usvg::Tree>,
    icon_cache: HashMap<IconKey, Pixmap>,
    shadow_cache: HashMap<ShadowKey, (Pixmap, i32)>,
    font: Option<FontVec>,
}

impl Default for ChromeRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl ChromeRenderer {
    pub fn new() -> Self {
        let opt = usvg::Options::default();
        let mut trees = HashMap::new();
        for icon in [
            IconId::Logo,
            IconId::Pen,
            IconId::Eraser,
            IconId::Line,
            IconId::Rect,
            IconId::Circle,
            IconId::Smooth,
            IconId::Eye,
            IconId::Undo,
            IconId::Redo,
            IconId::Trash,
        ] {
            match usvg::Tree::from_data(icon.bytes(), &opt) {
                Ok(tree) => {
                    trees.insert(icon, tree);
                }
                Err(err) => tracing::error!("Icona {icon:?} non valida: {err}"),
            }
        }
        let font = load_font();
        if font.is_none() {
            tracing::warn!("Nessun font trovato: etichette e tooltip non verranno mostrati");
        }
        Self {
            trees,
            icon_cache: HashMap::new(),
            shadow_cache: HashMap::new(),
            font,
        }
    }

    /// Renders the toolbar, except for its status dot.
    pub fn render_control_panel(
        &mut self,
        target: &mut PixmapMut<'_>,
        layout: &ControlPanelLayout,
        state: &ControlRenderState<'_>,
        scale: f32,
    ) {
        target.data_mut().fill(0);

        // 1. Flat outer shell (#141414, radius 28) — deliberately no outer halo.
        fill_round_rect(
            target,
            layout.surface_rect,
            28.0,
            surface_color(),
            scale,
            None,
        );

        // Optional viewport clipping when screen is shorter than preferredHeight.
        let clip_mask = if layout.max_scroll > 0.0 {
            make_rect_mask(target.width(), target.height(), layout.viewport_rect, scale)
        } else {
            None
        };
        let clip_ref = clip_mask.as_ref();

        // 2. Logo button (48x48, circular, AccentGlow + #141414 + 1px #ff6600 border + 30x30 logo.svg)
        {
            let r = layout.logo_rect;
            self.draw_shadow(
                target,
                r,
                24.0,
                ShadowVariant::AccentGlow,
                scale,
                1.0,
                clip_ref,
            );
            fill_round_rect(target, r, 24.0, surface_color(), scale, clip_ref);
            let border_alpha = if matches!(state.hovered, Some(ControlHitTarget::Logo))
                || matches!(state.pressed, Some(ControlHitTarget::Logo))
            {
                1.0
            } else {
                ACCENT_BORDER_OPACITY
            };
            stroke_round_rect(
                target,
                r,
                24.0,
                1.0,
                with_alpha(accent_color(), border_alpha),
                scale,
                clip_ref,
            );
            self.draw_svg_icon(target, IconId::Logo, r, 30.0, None, 1.0, scale, clip_ref);
        }

        // 3. Drawing toggle pill
        draw_inset_surface(target, layout.drawing_toggle_rect, 12.0, scale, clip_ref);

        // 4. Divider 1
        let col_x = layout.slider_rect.x;
        let col_w = layout.slider_rect.w;
        draw_divider(target, col_x, layout.divider1_y, col_w, scale, clip_ref);

        // 5. Six tool buttons
        for (tool, rect) in layout.tool_rects {
            let selected = state.current_tool == tool;
            let hovered = state.hovered == Some(ControlHitTarget::Tool(tool));
            let pressed = state.pressed == Some(ControlHitTarget::Tool(tool));
            self.draw_neu_icon_button(
                target,
                rect,
                IconId::from_tool(tool),
                selected,
                true,
                hovered,
                pressed,
                scale,
                clip_ref,
            );
        }

        // 6. Divider 2
        draw_divider(target, col_x, layout.divider2_y, col_w, scale, clip_ref);

        // 7. Four action buttons: visibility, undo, redo, clear
        self.draw_neu_icon_button(
            target,
            layout.visibility_rect,
            IconId::Eye,
            !state.annotations_visible,
            true,
            state.hovered == Some(ControlHitTarget::VisibilityToggle),
            state.pressed == Some(ControlHitTarget::VisibilityToggle),
            scale,
            clip_ref,
        );
        self.draw_neu_icon_button(
            target,
            layout.undo_rect,
            IconId::Undo,
            false,
            state.can_undo,
            state.hovered == Some(ControlHitTarget::Undo),
            state.pressed == Some(ControlHitTarget::Undo),
            scale,
            clip_ref,
        );
        self.draw_neu_icon_button(
            target,
            layout.redo_rect,
            IconId::Redo,
            false,
            state.can_redo,
            state.hovered == Some(ControlHitTarget::Redo),
            state.pressed == Some(ControlHitTarget::Redo),
            scale,
            clip_ref,
        );
        self.draw_neu_icon_button(
            target,
            layout.clear_rect,
            IconId::Trash,
            false,
            true,
            state.hovered == Some(ControlHitTarget::Clear),
            state.pressed == Some(ControlHitTarget::Clear),
            scale,
            clip_ref,
        );

        // 8. Divider 3
        draw_divider(target, col_x, layout.divider3_y, col_w, scale, clip_ref);

        // 9. "SIZE" label + slider
        let label = TextStyle {
            logical_px: 10.2,
            letter_spacing: 0.8,
            rgb: TEXT_DIM,
        };
        let center = layout.size_label_center;
        self.draw_centered_text(
            target,
            "SIZE",
            Point::new(center.x, center.y + 2.0),
            label,
            scale,
            clip_ref,
        );
        draw_inset_surface(target, layout.slider_track_rect, 3.0, scale, clip_ref);
        let handle_cx = layout.slider_handle_center_x(state.current_size);
        let handle_cy = layout.slider_rect.y + layout.slider_rect.h * 0.5;
        let handle_rect = LRect::new(handle_cx - 7.0, handle_cy - 7.0, 14.0, 14.0);
        fill_round_rect(target, handle_rect, 7.0, surface_color(), scale, clip_ref);
        stroke_round_rect(
            target,
            handle_rect,
            7.0,
            2.0,
            accent_color(),
            scale,
            clip_ref,
        );

        // 10. 4x2 color swatches
        let grid_alpha = if state.color_available { 1.0 } else { 0.28 };
        for (i, &rect) in layout.color_rects.iter().enumerate() {
            let preset = COLOR_PRESETS[i];
            let selected = state.current_color.eq_ignore_ascii_case(preset);
            let fill = with_alpha(parse_hex_color(preset), grid_alpha);
            fill_round_rect(target, rect, 6.0, fill, scale, clip_ref);
            let (bw, bc) = if selected {
                (2.0, with_alpha(accent_color(), grid_alpha))
            } else {
                (
                    1.0,
                    Color::from_rgba8(
                        TEXT_DIM.0,
                        TEXT_DIM.1,
                        TEXT_DIM.2,
                        (255.0 * grid_alpha) as u8,
                    ),
                )
            };
            stroke_round_rect(target, rect, 6.0, bw, bc, scale, clip_ref);
        }
    }

    /// Renders the floating palette, except for its status dot.
    pub fn render_floating_palette(
        &mut self,
        target: &mut PixmapMut<'_>,
        drawing_active: bool,
        scale: f32,
    ) {
        target.data_mut().fill(0);

        let plate = LRect::new(9.0, 9.0, 40.0, 40.0);
        self.draw_shadow(
            target,
            plate,
            20.0,
            ShadowVariant::RaisedSoft,
            scale,
            1.0,
            None,
        );
        fill_round_rect(target, plate, 20.0, surface_color(), scale, None);

        if drawing_active {
            stroke_round_rect(target, plate, 20.0, 1.0, accent_color(), scale, None);
        }
        self.draw_svg_icon(target, IconId::Logo, plate, 22.0, None, 1.0, scale, None);
    }

    /// Area touched by a status dot centered on `center`, glow included.
    pub fn status_dot_bounds(center: Point) -> LRect {
        let reach = STATUS_DOT_DIAMETER * 0.5 + STATUS_DOT_GLOW;
        LRect::new(center.x - reach, center.y - reach, 2.0 * reach, 2.0 * reach)
    }

    /// Draws a status dot centered on `center` into `tile`, which shows the `tile_rect` pixels
    /// of the surface. `pulse` is `Some(alpha)` while drawing is active.
    pub fn draw_status_dot(
        &mut self,
        tile: &mut PixmapMut<'_>,
        tile_rect: PxRect,
        center: Point,
        pulse: Option<f32>,
        scale: f32,
    ) {
        let radius = STATUS_DOT_DIAMETER * 0.5;
        let dot = LRect::new(
            center.x - radius - f64::from(tile_rect.x) / f64::from(scale),
            center.y - radius - f64::from(tile_rect.y) / f64::from(scale),
            STATUS_DOT_DIAMETER,
            STATUS_DOT_DIAMETER,
        );
        let radius = radius as f32;
        let color = if let Some(alpha) = pulse {
            self.draw_shadow(
                tile,
                dot,
                radius,
                ShadowVariant::DotGlow,
                scale,
                alpha,
                None,
            );
            with_alpha(accent_color(), alpha)
        } else {
            Color::from_rgba8(TEXT_DIM.0, TEXT_DIM.1, TEXT_DIM.2, 255)
        };
        fill_round_rect(tile, dot, radius, color, scale, None);
    }

    /// Logical width of a tooltip showing `text`, or `None` without a usable font.
    pub fn tooltip_width(&self, text: &str) -> Option<f64> {
        let font = self.font.as_ref()?;
        let width = text_width(font, text, TOOLTIP_TEXT, 1.0);
        Some((f64::from(width) + 2.0 * TOOLTIP_PADDING).ceil())
    }

    /// Renders a tooltip filling `target`.
    pub fn render_tooltip(&self, target: &mut PixmapMut<'_>, text: &str, width: f64, scale: f32) {
        target.data_mut().fill(0);
        let rect = LRect::new(0.0, 0.0, width, TOOLTIP_HEIGHT);
        fill_round_rect(target, rect, 8.0, surface_color(), scale, None);
        stroke_round_rect(
            target,
            rect,
            8.0,
            1.0,
            with_alpha(accent_color(), ACCENT_BORDER_OPACITY),
            scale,
            None,
        );
        let baseline = Point::new(width * 0.5, TOOLTIP_HEIGHT * 0.5 + 4.0);
        self.draw_centered_text(target, text, baseline, TOOLTIP_TEXT, scale, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_neu_icon_button(
        &mut self,
        target: &mut PixmapMut<'_>,
        rect: LRect,
        icon: IconId,
        selected: bool,
        enabled: bool,
        hovered: bool,
        pressed: bool,
        scale: f32,
        clip: Option<&Mask>,
    ) {
        let radius = 12.0;

        if selected && enabled {
            self.draw_shadow(
                target,
                rect,
                radius,
                ShadowVariant::AccentGlow,
                scale,
                1.0,
                clip,
            );
        } else if !selected {
            let variant = if !enabled {
                ShadowVariant::RaisedDisabled
            } else if hovered {
                ShadowVariant::RaisedHover
            } else {
                ShadowVariant::RaisedSoft
            };
            self.draw_shadow(target, rect, radius, variant, scale, 1.0, clip);
        }

        // Plate
        let plate_alpha = if enabled { 1.0 } else { 0.48 };
        fill_round_rect(
            target,
            rect,
            radius,
            with_alpha(surface_color(), plate_alpha),
            scale,
            clip,
        );

        if selected {
            draw_inset_surface(target, rect, radius, scale, clip);
        }

        if selected || (pressed && enabled) {
            let border_alpha = if selected { ACCENT_BORDER_OPACITY } else { 1.0 };
            stroke_round_rect(
                target,
                rect,
                radius,
                1.0,
                with_alpha(accent_color(), border_alpha),
                scale,
                clip,
            );
        }

        // Icon 22x22 colorized
        let tint = if selected && enabled {
            ACCENT_RGB
        } else {
            TEXT_PRIMARY
        };
        let icon_alpha = if !enabled {
            0.34
        } else if pressed {
            0.62
        } else {
            0.92
        };
        self.draw_svg_icon(
            target,
            icon,
            rect,
            22.0,
            Some(tint),
            icon_alpha,
            scale,
            clip,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shadow(
        &mut self,
        target: &mut PixmapMut<'_>,
        rect: LRect,
        radius: f32,
        variant: ShadowVariant,
        scale: f32,
        opacity: f32,
        clip: Option<&Mask>,
    ) {
        let w_px = (rect.w as f32 * scale).round().max(1.0) as u32;
        let h_px = (rect.h as f32 * scale).round().max(1.0) as u32;
        let key = ShadowKey {
            w: w_px,
            h: h_px,
            radius_tenths: (radius * scale * 10.0).round() as u16,
            variant,
        };
        let (pixmap, pad) = self
            .shadow_cache
            .entry(key)
            .or_insert_with(|| rasterize_shadow(w_px, h_px, radius * scale, variant, scale));

        let x = (rect.x as f32 * scale).round() as i32 - *pad;
        let y = (rect.y as f32 * scale).round() as i32 - *pad;
        let paint = PixmapPaint {
            opacity,
            blend_mode: BlendMode::SourceOver,
            quality: tiny_skia::FilterQuality::Nearest,
        };
        target.draw_pixmap(x, y, pixmap.as_ref(), &paint, Transform::identity(), clip);
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_svg_icon(
        &mut self,
        target: &mut PixmapMut<'_>,
        icon: IconId,
        container: LRect,
        icon_logical_size: f32,
        tint_rgb: Option<(u8, u8, u8)>,
        opacity: f32,
        scale: f32,
        clip: Option<&Mask>,
    ) {
        let px_size = (icon_logical_size * scale).round().max(1.0) as u32;
        let Some(tree) = self.trees.get(&icon) else {
            return;
        };
        let bitmap = self
            .icon_cache
            .entry((icon, px_size, tint_rgb))
            .or_insert_with(|| rasterize_icon(tree, px_size, tint_rgb));

        let cx = container.center().x as f32 * scale;
        let cy = container.center().y as f32 * scale;
        let x = (cx - px_size as f32 * 0.5).round() as i32;
        let y = (cy - px_size as f32 * 0.5).round() as i32;
        let paint = PixmapPaint {
            opacity,
            blend_mode: BlendMode::SourceOver,
            quality: tiny_skia::FilterQuality::Nearest,
        };
        target.draw_pixmap(x, y, bitmap.as_ref(), &paint, Transform::identity(), clip);
    }

    /// Draws `text` horizontally centered on `baseline`.
    fn draw_centered_text(
        &self,
        target: &mut PixmapMut<'_>,
        text: &str,
        baseline: Point,
        style: TextStyle,
        scale: f32,
        clip: Option<&Mask>,
    ) {
        let Some(font) = &self.font else {
            return;
        };
        let px_scale = PxScale::from(style.logical_px * scale);
        let scaled = font.as_scaled(px_scale);
        let spacing = style.letter_spacing * scale;
        let rgb = style.rgb;
        let total_w = text_width(font, text, style, scale);

        let mut pen_x = baseline.x as f32 * scale - total_w * 0.5;
        let pen_y = baseline.y as f32 * scale;
        let target_w = target.width() as i32;
        let target_h = target.height() as i32;
        let clip_data = clip.map(|m| m.data());

        for ch in text.chars() {
            let gid = scaled.glyph_id(ch);
            let glyph = gid.with_scale_and_position(px_scale, point(pen_x, pen_y));
            if let Some(outlined) = font.outline_glyph(glyph) {
                let bounds = outlined.px_bounds();
                outlined.draw(|gx, gy, cov| {
                    if cov <= 0.01 {
                        return;
                    }
                    let px = bounds.min.x as i32 + gx as i32;
                    let py = bounds.min.y as i32 + gy as i32;
                    if px < 0 || py < 0 || px >= target_w || py >= target_h {
                        return;
                    }
                    let idx_px = (py as usize) * (target_w as usize) + (px as usize);
                    let mask_a = clip_data.map_or(1.0, |m| f32::from(m[idx_px]) / 255.0);
                    let sa = (cov * mask_a).clamp(0.0, 1.0);
                    let byte_idx = idx_px * 4;
                    let dst = &mut target.data_mut()[byte_idx..byte_idx + 4];
                    let inv = 1.0 - sa;
                    dst[0] =
                        ((f32::from(rgb.0) * sa + f32::from(dst[0]) * inv).clamp(0.0, 255.0)) as u8;
                    dst[1] =
                        ((f32::from(rgb.1) * sa + f32::from(dst[1]) * inv).clamp(0.0, 255.0)) as u8;
                    dst[2] =
                        ((f32::from(rgb.2) * sa + f32::from(dst[2]) * inv).clamp(0.0, 255.0)) as u8;
                    dst[3] = ((255.0 * sa + f32::from(dst[3]) * inv).clamp(0.0, 255.0)) as u8;
                });
            }
            pen_x += scaled.h_advance(gid) + spacing;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TextStyle {
    logical_px: f32,
    letter_spacing: f32,
    rgb: (u8, u8, u8),
}

const TOOLTIP_TEXT: TextStyle = TextStyle {
    logical_px: TOOLTIP_FONT_PX * 1.2,
    letter_spacing: 0.0,
    rgb: TEXT_PRIMARY,
};

fn text_width(font: &FontVec, text: &str, style: TextStyle, scale: f32) -> f32 {
    let scaled = font.as_scaled(PxScale::from(style.logical_px * scale));
    let spacing = style.letter_spacing * scale;
    let advance: f32 = text
        .chars()
        .map(|ch| scaled.h_advance(scaled.glyph_id(ch)) + spacing)
        .sum();
    (advance - spacing).max(0.0)
}

fn load_font() -> Option<FontVec> {
    // Arch, Debian/Ubuntu and Fedora locations.
    const CANDIDATES: &[&str] = &[
        "/usr/share/fonts/noto/NotoSans-SemiBold.ttf",
        "/usr/share/fonts/noto/NotoSans-Medium.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/google-noto/NotoSans-SemiBold.ttf",
        "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/liberation-sans/LiberationSans-Regular.ttf",
    ];
    let load = |path: &str| {
        let bytes = std::fs::read(path).ok()?;
        FontVec::try_from_vec(bytes).ok()
    };
    CANDIDATES
        .iter()
        .find_map(|path| load(path))
        .or_else(|| load(&fontconfig_sans()?))
}

/// Path of the font that fontconfig picks for `sans-serif`.
fn fontconfig_sans() -> Option<String> {
    let output = std::process::Command::new("fc-match")
        .args(["--format=%{file}", "sans-serif"])
        .output()
        .ok()?;
    String::from_utf8(output.stdout).ok()
}

fn rasterize_icon(tree: &usvg::Tree, px_size: u32, tint: Option<(u8, u8, u8)>) -> Pixmap {
    let mut bitmap = Pixmap::new(px_size, px_size).expect("non-zero icon size");
    let size = tree.size();
    let side = px_size as f32;
    let s = (side / size.width().max(1.0)).min(side / size.height().max(1.0));
    let tx = (side - size.width() * s) * 0.5;
    let ty = (side - size.height() * s) * 0.5;
    resvg::render(
        tree,
        Transform::from_scale(s, s).post_translate(tx, ty),
        &mut bitmap.as_mut(),
    );
    if let Some((r, g, b)) = tint {
        for px in bitmap.data_mut().as_chunks_mut::<4>().0 {
            let alpha = f32::from(px[3]) / 255.0;
            px[0] = (f32::from(r) * alpha + 0.5) as u8;
            px[1] = (f32::from(g) * alpha + 0.5) as u8;
            px[2] = (f32::from(b) * alpha + 0.5) as u8;
        }
    }
    bitmap
}

fn with_alpha(c: Color, alpha: f32) -> Color {
    Color::from_rgba(
        c.red(),
        c.green(),
        c.blue(),
        (c.alpha() * alpha).clamp(0.0, 1.0),
    )
    .unwrap_or(c)
}

fn round_rect_path(rect: LRect, radius: f32) -> Option<Path> {
    let x = rect.x as f32;
    let y = rect.y as f32;
    let w = rect.w as f32;
    let h = rect.h as f32;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.min(w * 0.5).min(h * 0.5).max(0.0);
    if r <= 0.01 {
        return Rect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    // Kappa for circular quarter-arc cubic Bezier approximation
    let k = r * 0.552_284_8;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_round_rect(
    target: &mut PixmapMut<'_>,
    rect: LRect,
    radius: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    let Some(path) = round_rect_path(rect, radius) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    target.fill_path(
        &path,
        &paint,
        FillRule::Winding,
        Transform::from_scale(scale, scale),
        clip,
    );
}

fn stroke_round_rect(
    target: &mut PixmapMut<'_>,
    rect: LRect,
    radius: f32,
    width: f32,
    color: Color,
    scale: f32,
    clip: Option<&Mask>,
) {
    // Inset by width/2 so border stays inside `rect`.
    let inset = f64::from(width) * 0.5;
    let inner = LRect::new(
        rect.x + inset,
        rect.y + inset,
        (rect.w - width as f64).max(0.0),
        (rect.h - width as f64).max(0.0),
    );
    let Some(path) = round_rect_path(inner, (radius - width * 0.5).max(0.0)) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = Stroke {
        width,
        ..Stroke::default()
    };
    target.stroke_path(
        &path,
        &paint,
        &stroke,
        Transform::from_scale(scale, scale),
        clip,
    );
}

/// Plate with a 4-edge inner bevel.
fn draw_inset_surface(
    target: &mut PixmapMut<'_>,
    rect: LRect,
    radius: f32,
    scale: f32,
    clip: Option<&Mask>,
) {
    fill_round_rect(target, rect, radius, surface_color(), scale, clip);
    if rect.w < 6.0 || rect.h < 6.0 {
        return;
    }
    let m = 2.0;
    // Top dark edge
    fill_round_rect(
        target,
        LRect::new(rect.x + m, rect.y + m, rect.w - 2.0 * m, 2.0),
        1.0,
        Color::from_rgba(0.0, 0.0, 0.0, 0.42).unwrap(),
        scale,
        clip,
    );
    // Left dark edge
    fill_round_rect(
        target,
        LRect::new(rect.x + m, rect.y + m, 2.0, rect.h - 2.0 * m),
        1.0,
        Color::from_rgba(0.0, 0.0, 0.0, 0.36).unwrap(),
        scale,
        clip,
    );
    // Bottom light edge
    fill_round_rect(
        target,
        LRect::new(rect.x + m, rect.y + rect.h - m - 1.0, rect.w - 2.0 * m, 1.0),
        1.0,
        Color::from_rgba(1.0, 1.0, 1.0, 0.055).unwrap(),
        scale,
        clip,
    );
    // Right light edge
    fill_round_rect(
        target,
        LRect::new(rect.x + rect.w - m - 1.0, rect.y + m, 1.0, rect.h - 2.0 * m),
        1.0,
        Color::from_rgba(1.0, 1.0, 1.0, 0.045).unwrap(),
        scale,
        clip,
    );
}

fn draw_divider(
    target: &mut PixmapMut<'_>,
    x: f64,
    y: f64,
    width: f64,
    scale: f32,
    clip: Option<&Mask>,
) {
    fill_round_rect(
        target,
        LRect::new(x, y, width, 1.0),
        0.0,
        Color::from_rgba(1.0, 1.0, 1.0, 0.07).unwrap(),
        scale,
        clip,
    );
}

fn make_rect_mask(w: u32, h: u32, rect: LRect, scale: f32) -> Option<Mask> {
    let mut mask = Mask::new(w, h)?;
    let path = round_rect_path(rect, 0.0)?;
    mask.fill_path(
        &path,
        FillRule::Winding,
        false,
        Transform::from_scale(scale, scale),
    );
    Some(mask)
}

#[inline]
fn sd_round_rect(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn erf_approx(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    let t = 1.0 / (1.0 + 0.327_591_1 * ax);
    let poly = (((((1.061_405_4 * t - 1.453_152_1) * t) + 1.421_413_8) * t - 0.284_496_72) * t
        + 0.254_829_6)
        * t;
    sign * (1.0 - poly * (-ax * ax).exp())
}

#[inline]
fn shadow_coverage(sd: f32, blur: f32) -> f32 {
    let sigma = (blur * 0.5).max(0.5);
    let x = -sd / (sigma * std::f32::consts::SQRT_2);
    0.5 * (1.0 + erf_approx(x))
}

fn rasterize_shadow(
    w_px: u32,
    h_px: u32,
    radius_px: f32,
    variant: ShadowVariant,
    scale: f32,
) -> (Pixmap, i32) {
    let pad = (16.0 * scale).ceil() as u32;
    let full_w = w_px + pad * 2;
    let full_h = h_px + pad * 2;
    let mut pixmap = Pixmap::new(full_w, full_h).expect("valid shadow pixmap");
    let data = pixmap.data_mut();

    let bx = w_px as f32 * 0.5;
    let by = h_px as f32 * 0.5;
    let r = radius_px.min(bx).min(by);
    let cx = pad as f32 + bx;
    let cy = pad as f32 + by;

    match variant {
        ShadowVariant::AccentGlow | ShadowVariant::DotGlow => {
            let (blur, spread, alpha_scale) = match variant {
                ShadowVariant::AccentGlow => (14.0 * scale, 0.0, 0.28 * 0.72),
                ShadowVariant::DotGlow => (8.0 * scale, 1.0 * scale, 0.28),
                _ => unreachable!(),
            };
            for y in 0..full_h {
                let py = (y as f32 + 0.5) - cy;
                let row = (y as usize) * (full_w as usize) * 4;
                for x in 0..full_w {
                    let px = (x as f32 + 0.5) - cx;
                    let sd = sd_round_rect(px, py, bx + spread, by + spread, r + spread);
                    let a = (alpha_scale * shadow_coverage(sd, blur)).clamp(0.0, 1.0);
                    if a <= 0.002 {
                        continue;
                    }
                    let idx = row + (x as usize) * 4;
                    // Premultiplied orange (#ff6600)
                    data[idx] = (255.0 * a + 0.5) as u8;
                    data[idx + 1] = (102.0 * a + 0.5) as u8;
                    data[idx + 2] = 0;
                    data[idx + 3] = (255.0 * a + 0.5) as u8;
                }
            }
        }
        ShadowVariant::RaisedSoft | ShadowVariant::RaisedHover | ShadowVariant::RaisedDisabled => {
            let (dark_off, dark_blur, dark_alpha, light_off, light_blur, light_alpha) =
                match variant {
                    ShadowVariant::RaisedSoft => (
                        (3.5 * scale, 3.5 * scale),
                        10.0 * scale,
                        0.46f32,
                        (-3.0 * scale, -3.0 * scale),
                        8.5 * scale,
                        0.075f32,
                    ),
                    ShadowVariant::RaisedHover => (
                        (4.5 * scale, 4.5 * scale),
                        12.0 * scale,
                        0.46f32,
                        (-3.8 * scale, -3.8 * scale),
                        10.0 * scale,
                        0.075f32,
                    ),
                    ShadowVariant::RaisedDisabled => (
                        (3.5 * scale, 3.5 * scale),
                        10.0 * scale,
                        0.46f32 * 0.28,
                        (-3.0 * scale, -3.0 * scale),
                        8.5 * scale,
                        0.075f32 * 0.24,
                    ),
                    _ => unreachable!(),
                };
            for y in 0..full_h {
                let py = (y as f32 + 0.5) - cy;
                let row = (y as usize) * (full_w as usize) * 4;
                for x in 0..full_w {
                    let px = (x as f32 + 0.5) - cx;
                    let dark_sd = sd_round_rect(px - dark_off.0, py - dark_off.1, bx, by, r);
                    let light_sd = sd_round_rect(px - light_off.0, py - light_off.1, bx, by, r);
                    let a_dark = (dark_alpha * shadow_coverage(dark_sd, dark_blur)).clamp(0.0, 1.0);
                    let a_light =
                        (light_alpha * shadow_coverage(light_sd, light_blur)).clamp(0.0, 1.0);
                    let out_a = a_light + a_dark * (1.0 - a_light);
                    if out_a <= 0.002 {
                        continue;
                    }
                    // Premultiplied: white light over black dark -> RGB_premul = a_light
                    let c = (a_light * 255.0 + 0.5) as u8;
                    let a = (out_a * 255.0 + 0.5) as u8;
                    let idx = row + (x as usize) * 4;
                    data[idx] = c;
                    data[idx + 1] = c;
                    data[idx + 2] = c;
                    data[idx + 3] = a;
                }
            }
        }
    }

    (pixmap, pad as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: ControlRenderState<'_> = ControlRenderState {
        annotations_visible: true,
        can_undo: false,
        can_redo: false,
        current_tool: ToolType::Rect,
        current_color: "#ff0000",
        current_size: 100.0,
        color_available: true,
        hovered: None,
        pressed: None,
    };

    fn render_panel(state: &ControlRenderState<'_>) -> (Pixmap, ControlPanelLayout) {
        let layout = ControlPanelLayout::compute(1080.0, 0.0);
        let mut pixmap =
            Pixmap::new(layout.panel_width as u32, layout.panel_height as u32).unwrap();
        ChromeRenderer::new().render_control_panel(&mut pixmap.as_mut(), &layout, state, 1.0);
        (pixmap, layout)
    }

    fn differs_inside(a: &Pixmap, b: &Pixmap, rect: LRect) -> bool {
        (rect.y as u32..(rect.y + rect.h) as u32).any(|y| {
            (rect.x as u32..(rect.x + rect.w) as u32).any(|x| a.pixel(x, y) != b.pixel(x, y))
        })
    }

    #[test]
    fn panel_is_an_opaque_pill_with_transparent_corners() {
        let (panel, _) = render_panel(&STATE);
        assert_eq!(panel.pixel(52, 200).unwrap().alpha(), 255);
        assert_eq!(panel.pixel(2, 2).unwrap().alpha(), 0);
    }

    #[test]
    fn every_state_change_is_visible_on_its_own_control() {
        let (before, layout) = render_panel(&STATE);
        let (selected, _) = render_panel(&ControlRenderState {
            current_tool: ToolType::Pen,
            ..STATE
        });
        assert!(differs_inside(
            &before,
            &selected,
            layout.tool_rects[ToolType::Pen.index()].1
        ));
        assert!(!differs_inside(&before, &selected, layout.undo_rect));

        let (undoable, _) = render_panel(&ControlRenderState {
            can_undo: true,
            ..STATE
        });
        assert!(differs_inside(&before, &undoable, layout.undo_rect));

        let (recolored, _) = render_panel(&ControlRenderState {
            current_color: COLOR_PRESETS[3],
            ..STATE
        });
        assert!(differs_inside(&before, &recolored, layout.color_rects[3]));
    }

    #[test]
    fn slider_track_stands_out_from_the_panel() {
        let (panel, layout) = render_panel(&STATE);
        let track = layout.slider_track_rect;
        let x = track.x as u32 + 10;
        let background = panel.pixel(x, layout.slider_rect.y as u32 + 2);
        let has_contrast =
            (track.y as u32..(track.y + track.h) as u32).any(|y| panel.pixel(x, y) != background);
        assert!(has_contrast);
    }

    #[test]
    fn status_dot_stays_inside_its_bounds_and_matches_in_a_tile() {
        let mut renderer = ChromeRenderer::new();
        let mut full = Pixmap::new(104, 104).unwrap();
        let center = Point::new(52.0, 52.0);
        let rect = PxRect::full(104, 104);
        renderer.draw_status_dot(&mut full.as_mut(), rect, center, Some(1.0), 1.0);
        let bounds = ChromeRenderer::status_dot_bounds(center);
        for y in 0..104 {
            for x in 0..104 {
                if !bounds.contains(f64::from(x) + 0.5, f64::from(y) + 0.5) {
                    assert_eq!(full.pixel(x, y).unwrap().alpha(), 0);
                }
            }
        }
        let tile_rect = PxRect {
            x: 40,
            y: 40,
            w: 24,
            h: 24,
        };
        let mut tile = Pixmap::new(24, 24).unwrap();
        renderer.draw_status_dot(&mut tile.as_mut(), tile_rect, center, Some(1.0), 1.0);
        assert_eq!(tile.pixel(12, 12), full.pixel(52, 52));
        assert_eq!(tile.pixel(3, 12), full.pixel(43, 52));
    }

    #[test]
    fn fontconfig_fallback_names_an_existing_font() {
        // Machines without fontconfig have nothing to check.
        if let Some(path) = fontconfig_sans().filter(|path| !path.is_empty()) {
            assert!(std::path::Path::new(&path).is_file(), "{path}");
        }
    }

    #[test]
    fn tooltip_fits_its_text() {
        let renderer = ChromeRenderer::new();
        let Some(width) = renderer.tooltip_width("Cancella schermo · Shift+F9") else {
            return; // No font installed on this machine.
        };
        assert!(renderer.tooltip_width("Penna").unwrap() < width);
        let mut tip = Pixmap::new(width as u32, TOOLTIP_HEIGHT as u32).unwrap();
        renderer.render_tooltip(&mut tip.as_mut(), "Cancella schermo · Shift+F9", width, 1.0);
        let bright = |x: u32| (5..21).any(|y| tip.pixel(x, y).unwrap().red() > 0x80);
        let margin = TOOLTIP_PADDING as u32 - 2;
        assert!(
            (2..margin).all(|x| !bright(x)),
            "text overflows on the left"
        );
        assert!((margin..width as u32 - margin).any(bright), "no text drawn");
    }
}

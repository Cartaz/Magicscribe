//! Toolbar tooltip texts and placement.

use crate::constants::{COLOR_PRESETS, HotkeyDefaults};
use crate::layout::{ControlHitTarget, Rect};
use crate::models::Point;

/// Gap between the toolbar pill and its tooltip.
const TOOLTIP_GAP: f64 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TooltipState {
    pub drawing_active: bool,
    pub annotations_visible: bool,
    pub size: f64,
}

pub fn tooltip_text(target: ControlHitTarget, state: TooltipState) -> Option<String> {
    let text = match target {
        ControlHitTarget::Logo => format!("Riduci · {}", HotkeyDefaults::MINIMIZE),
        ControlHitTarget::DrawingToggle => format!(
            "{} · {}",
            if state.drawing_active {
                "Disegno attivo · disattiva"
            } else {
                "Disegno disattivato · attiva"
            },
            HotkeyDefaults::TOGGLE_DRAW
        ),
        ControlHitTarget::Tool(tool) => tool.spec().label.to_owned(),
        ControlHitTarget::VisibilityToggle => format!(
            "{} · {}",
            if state.annotations_visible {
                "Nascondi annotazioni"
            } else {
                "Mostra annotazioni"
            },
            HotkeyDefaults::TOGGLE_VISIBILITY
        ),
        ControlHitTarget::Undo => format!("Annulla · {}", HotkeyDefaults::UNDO),
        ControlHitTarget::Redo => format!("Ripristina · {}", HotkeyDefaults::REDO),
        ControlHitTarget::Clear => format!("Cancella schermo · {}", HotkeyDefaults::CLEAR),
        ControlHitTarget::SizeSlider => format!("Dimensione: {}", state.size.round()),
        ControlHitTarget::ColorSwatch(index) => (*COLOR_PRESETS.get(index)?).to_owned(),
        ControlHitTarget::SurfaceBackground => return None,
    };
    Some(text)
}

/// Text whose width the tooltip must reserve, so dragging the slider never resizes it.
pub fn tooltip_widest_text(target: ControlHitTarget, text: &str) -> &str {
    match target {
        ControlHitTarget::SizeSlider => "Dimensione: 100",
        _ => text,
    }
}

/// Top-left corner of a `width × height` tooltip: right of the toolbar pill when it fits,
/// otherwise left of it, vertically centered on the hovered control and kept on screen.
pub fn tooltip_origin(
    pill: Rect,
    anchor_y: f64,
    width: f64,
    height: f64,
    screen_width: f64,
    screen_height: f64,
) -> Point {
    let right = pill.x + pill.w + TOOLTIP_GAP;
    let x = if right + width <= screen_width {
        right
    } else {
        pill.x - TOOLTIP_GAP - width
    };
    Point::new(
        x.max(0.0),
        (anchor_y - height * 0.5).clamp(0.0, (screen_height - height).max(0.0)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ToolType;

    const STATE: TooltipState = TooltipState {
        drawing_active: false,
        annotations_visible: true,
        size: 31.0,
    };

    #[test]
    fn texts_show_the_shortcut_and_follow_the_state() {
        let text = |target, state| tooltip_text(target, state).unwrap();
        assert_eq!(text(ControlHitTarget::Logo, STATE), "Riduci · Ctrl+M");
        assert_eq!(text(ControlHitTarget::Undo, STATE), "Annulla · F8");
        assert_eq!(
            text(ControlHitTarget::Tool(ToolType::Rect), STATE),
            "Rettangolo"
        );
        assert_eq!(text(ControlHitTarget::SizeSlider, STATE), "Dimensione: 31");
        assert_eq!(text(ControlHitTarget::ColorSwatch(1), STATE), "#ff8800");
        assert_eq!(
            text(ControlHitTarget::DrawingToggle, STATE),
            "Disegno disattivato · attiva · F9"
        );
        let changed = TooltipState {
            drawing_active: true,
            annotations_visible: false,
            ..STATE
        };
        assert_eq!(
            text(ControlHitTarget::DrawingToggle, changed),
            "Disegno attivo · disattiva · F9"
        );
        assert_eq!(
            text(ControlHitTarget::VisibilityToggle, changed),
            "Mostra annotazioni · Ctrl+Shift+F9"
        );
        assert!(tooltip_text(ControlHitTarget::SurfaceBackground, STATE).is_none());
    }

    #[test]
    fn tooltip_flips_to_the_left_at_the_screen_edge() {
        let left_pill = Rect::new(32.0, 32.0, 80.0, 689.0);
        let origin = tooltip_origin(left_pill, 100.0, 120.0, 24.0, 1920.0, 1080.0);
        assert_eq!(origin, Point::new(120.0, 88.0));

        let right_pill = Rect::new(1830.0, 32.0, 80.0, 689.0);
        let origin = tooltip_origin(right_pill, 5.0, 120.0, 24.0, 1920.0, 1080.0);
        assert_eq!(origin, Point::new(1702.0, 0.0));
    }
}

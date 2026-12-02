//! Application controller: single mutable domain boundary exposed to UI and infra.

use std::rc::Rc;

use crate::models::{AppState, DrawingState, Stroke, ToolConfig, ToolType};
use crate::settings::SettingsData;
use crate::simplify::{SIMPLIFY_TOLERANCE, simplify_polyline};
use crate::stroke_manager::StrokeManager;
use crate::tool_manager::ToolManager;

/// Change flags returned by controller mutations so UI/infra only update what changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StateChanges {
    pub drawing: bool,
    pub visibility: bool,
    pub history: bool,
    pub tool: bool,
    pub tool_config: bool,
    pub settings_dirty: bool,
}

#[derive(Debug, Clone)]
pub struct AppController {
    strokes: StrokeManager,
    tools: ToolManager,
    state: AppState,
}

impl AppController {
    pub fn new(settings: SettingsData) -> Self {
        Self {
            strokes: StrokeManager::default(),
            tools: ToolManager::new(settings),
            state: AppState::default(),
        }
    }

    pub fn state(&self) -> AppState {
        self.state
    }

    pub fn settings(&self) -> &SettingsData {
        self.tools.settings()
    }

    pub fn is_drawing_active(&self) -> bool {
        self.state.drawing_state == DrawingState::Active
    }

    pub fn is_visible(&self) -> bool {
        self.state.annotations_visible
    }

    pub fn can_undo(&self) -> bool {
        self.strokes.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.strokes.can_redo()
    }

    pub fn stroke_count(&self) -> usize {
        self.strokes.stroke_count()
    }

    pub fn strokes(&self) -> &[Rc<Stroke>] {
        self.strokes.strokes()
    }

    pub fn current_tool(&self) -> ToolType {
        self.tools.current_tool()
    }

    pub fn current_config(&self) -> ToolConfig {
        self.tools.current_config()
    }

    pub fn toggle_drawing(&mut self) -> StateChanges {
        self.state.drawing_state = match self.state.drawing_state {
            DrawingState::Inactive => DrawingState::Active,
            DrawingState::Active => DrawingState::Inactive,
        };
        StateChanges {
            drawing: true,
            ..Default::default()
        }
    }

    pub fn toggle_visibility(&mut self) -> StateChanges {
        self.state.annotations_visible = !self.state.annotations_visible;
        StateChanges {
            visibility: true,
            ..Default::default()
        }
    }

    pub fn clear_screen(&mut self) -> StateChanges {
        if self.strokes.clear_all() {
            StateChanges {
                history: true,
                ..Default::default()
            }
        } else {
            StateChanges::default()
        }
    }

    pub fn undo(&mut self) -> StateChanges {
        if self.strokes.undo() {
            StateChanges {
                history: true,
                ..Default::default()
            }
        } else {
            StateChanges::default()
        }
    }

    pub fn redo(&mut self) -> StateChanges {
        if self.strokes.redo() {
            StateChanges {
                history: true,
                ..Default::default()
            }
        } else {
            StateChanges::default()
        }
    }

    pub fn create_current_stroke(&self) -> Stroke {
        let config = self.current_config();
        Stroke::new(config.tool_type, Vec::new(), config.color, config.size)
    }

    /// Commits a finished stroke, dropping the points that do not affect its shape.
    pub fn finalize_stroke(&mut self, mut stroke: Stroke) -> StateChanges {
        if stroke.points.is_empty() {
            return StateChanges::default();
        }
        // Smooth strokes derive their curve from the raw arc length: keep them verbatim.
        if matches!(stroke.tool_type, ToolType::Pen | ToolType::Eraser) {
            stroke.points = simplify_polyline(&stroke.points, SIMPLIFY_TOLERANCE);
        }
        self.strokes.add_stroke(stroke);
        StateChanges {
            history: true,
            ..Default::default()
        }
    }

    pub fn set_tool(&mut self, tool_type: ToolType) -> StateChanges {
        if self.tools.set_tool(tool_type) {
            StateChanges {
                tool: true,
                tool_config: true,
                settings_dirty: true,
                ..Default::default()
            }
        } else {
            StateChanges::default()
        }
    }

    pub fn set_tool_color(&mut self, color: &str) -> StateChanges {
        let current = self.current_tool();
        if self.tools.set_color(current, color) {
            StateChanges {
                tool_config: true,
                settings_dirty: true,
                ..Default::default()
            }
        } else {
            StateChanges::default()
        }
    }

    pub fn set_tool_size(&mut self, size: f64) -> StateChanges {
        let current = self.current_tool();
        if self.tools.set_size(current, size) {
            StateChanges {
                tool_config: true,
                settings_dirty: true,
                ..Default::default()
            }
        } else {
            StateChanges::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Point;

    #[test]
    fn initial_state_is_inactive_and_visible() {
        let controller = AppController::new(SettingsData::default());
        assert_eq!(controller.state().drawing_state, DrawingState::Inactive);
        assert!(controller.state().annotations_visible);
    }

    #[test]
    fn toggle_drawing_and_visibility_emit_expected_flags() {
        let mut controller = AppController::new(SettingsData::default());
        let c1 = controller.toggle_drawing();
        assert!(c1.drawing && !c1.visibility);
        assert!(controller.is_drawing_active());

        let c2 = controller.toggle_visibility();
        assert!(c2.visibility && !c2.drawing);
        assert!(!controller.is_visible());
    }

    #[test]
    fn tool_workflow_updates_tool_and_config() {
        let mut controller = AppController::new(SettingsData::default());
        let c1 = controller.set_tool(ToolType::Circle);
        assert!(c1.tool && c1.tool_config && c1.settings_dirty);
        assert_eq!(controller.current_tool(), ToolType::Circle);
        assert_eq!(controller.current_config().size, 3.0);

        let c2 = controller.set_tool_size(12.0);
        assert!(!c2.tool && c2.tool_config && c2.settings_dirty);
        assert_eq!(controller.current_config().size, 12.0);
    }

    #[test]
    fn empty_stroke_is_not_committed() {
        let mut controller = AppController::new(SettingsData::default());
        let c = controller.finalize_stroke(Stroke::new(ToolType::Pen, vec![], "#ff0000", 5.0));
        assert!(!c.history);
        assert_eq!(controller.stroke_count(), 0);
    }

    #[test]
    fn clear_screen_can_be_undone() {
        let mut controller = AppController::new(SettingsData::default());
        controller.finalize_stroke(Stroke::new(
            ToolType::Pen,
            vec![Point::new(1.0, 2.0)],
            "#ff0000",
            5.0,
        ));
        let expected = controller.strokes().to_vec();
        assert!(controller.clear_screen().history);
        assert_eq!(controller.stroke_count(), 0);
        assert!(controller.undo().history);
        assert_eq!(controller.strokes().to_vec(), expected);
    }
}

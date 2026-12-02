//! Tool domain boundary backed by `SettingsData` as single source of truth.

use crate::models::{ToolConfig, ToolType};
use crate::settings::SettingsData;

#[derive(Debug, Clone, Default)]
pub struct ToolManager {
    settings: SettingsData,
}

impl ToolManager {
    pub fn new(settings: SettingsData) -> Self {
        Self { settings }
    }

    pub fn settings(&self) -> &SettingsData {
        &self.settings
    }

    pub fn current_tool(&self) -> ToolType {
        self.settings.last_tool
    }

    pub fn current_config(&self) -> ToolConfig {
        self.config_for(self.current_tool())
    }

    pub fn config_for(&self, tool_type: ToolType) -> ToolConfig {
        let color = self
            .settings
            .tool_color(tool_type)
            .unwrap_or("#000000")
            .to_owned();
        ToolConfig {
            tool_type,
            color,
            size: f64::from(self.settings.tool_size(tool_type)),
        }
    }

    pub fn set_tool(&mut self, tool_type: ToolType) -> bool {
        self.settings.set_last_tool(tool_type)
    }

    pub fn set_color(&mut self, tool_type: ToolType, color: &str) -> bool {
        self.settings.set_tool_color(tool_type, color) == Some(true)
    }

    pub fn set_size(&mut self, tool_type: ToolType, size: f64) -> bool {
        self.settings.set_tool_size(tool_type, size) == Some(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_are_derived_live_from_settings() {
        let mut settings = SettingsData::default();
        assert_eq!(settings.set_tool_size(ToolType::Pen, 17.0), Some(true));
        assert_eq!(
            settings.set_tool_color(ToolType::Pen, "#00ff00"),
            Some(true)
        );
        let manager = ToolManager::new(settings);
        let config = manager.config_for(ToolType::Pen);
        assert_eq!(config.size, 17.0);
        assert_eq!(config.color, "#00ff00");
    }

    #[test]
    fn mutations_validate_through_settings() {
        let mut manager = ToolManager::default();
        assert!(!manager.set_color(ToolType::Pen, "not-a-color"));
        assert!(!manager.set_size(ToolType::Pen, 0.0));
        assert_eq!(manager.config_for(ToolType::Pen).color, "#ff0000");
        assert_eq!(manager.config_for(ToolType::Pen).size, 5.0);
    }

    #[test]
    fn eraser_has_no_color_setting() {
        let mut manager = ToolManager::default();
        assert!(!manager.set_color(ToolType::Eraser, "#00ff00"));
        assert_eq!(manager.settings().tool_color(ToolType::Eraser), None);
    }

    #[test]
    fn setters_report_real_changes_only() {
        let mut manager = ToolManager::default();
        assert!(!manager.set_tool(ToolType::Pen));
        assert!(manager.set_tool(ToolType::Circle));
        assert!(manager.set_size(ToolType::Circle, 12.0));
        assert!(!manager.set_size(ToolType::Circle, 12.0));
    }
}

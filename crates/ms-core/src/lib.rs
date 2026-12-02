//! Pure domain crate for MagicScribe (zero UI, OS, Wayland, or D-Bus dependencies).

pub mod app_controller;
pub mod constants;
pub mod layout;
pub mod models;
pub mod settings;
pub mod simplify;
pub mod smooth;
pub mod stroke_manager;
pub mod tool_manager;
pub mod tooltip;

pub use app_controller::AppController;
pub use constants::{AppMeta, COLOR_PRESETS, HotkeyDefaults, LogDefaults};
pub use layout::{
    CONTROL_LOGO_OFFSET_X, CONTROL_LOGO_OFFSET_Y, ControlHitTarget, ControlPanelLayout,
    FLOATING_SIZE, PANEL_PREFERRED_HEIGHT, PANEL_WIDTH, ShellGeometry,
};
pub use models::{
    AppState, DrawingState, Point, Stroke, TOOL_SPECS, ToolConfig, ToolSpec, ToolType,
    parse_tool_type,
};
pub use settings::{SettingsData, migrate_legacy_color, normalize_color};
pub use stroke_manager::{StrokeManager, UNDO_MAX_DEPTH};
pub use tool_manager::ToolManager;
pub use tooltip::{TooltipState, tooltip_origin, tooltip_text, tooltip_widest_text};

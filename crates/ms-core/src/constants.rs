//! Application constants shared across domain, infra, and UI.

pub struct AppMeta;

impl AppMeta {
    pub const NAME: &'static str = "MagicScribe";
    pub const DISPLAY_NAME: &'static str = "MagicScribe";
    pub const VERSION: &'static str = "2.0.0";
    pub const ORG_NAME: &'static str = "magicscribe";
}

/// Single source of truth for runtime shortcuts.
pub struct HotkeyDefaults;

impl HotkeyDefaults {
    pub const TOGGLE_DRAW: &'static str = "F9";
    pub const TOGGLE_VISIBILITY: &'static str = "Ctrl+Shift+F9";
    pub const CLEAR: &'static str = "Shift+F9";
    pub const UNDO: &'static str = "F8";
    pub const REDO: &'static str = "Shift+F8";
    pub const MINIMIZE: &'static str = "Ctrl+M";
    pub const QUIT_APP: &'static str = "Ctrl+Q";
}

pub struct LogDefaults;

impl LogDefaults {
    pub const MAX_BYTES: u64 = 5 * 1024 * 1024;
    pub const BACKUP_COUNT: usize = 3;
}

/// Canonical 8 color presets shown in the 4x2 toolbar grid.
pub const COLOR_PRESETS: [&str; 8] = [
    "#ff0000", "#ff8800", "#ffcc00", "#27ae60", "#00bfa5", "#e040fb", "#ffffff", "#6b7076",
];

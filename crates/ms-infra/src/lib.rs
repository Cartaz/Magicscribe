//! Infrastructure layer for MagicScribe:
//! - XDG paths, rotating log file and panic logging
//! - Atomic JSON settings store with coalescing background writer
//! - Single-instance `flock(2)` guard that can wake the running instance
//! - XDG GlobalShortcuts Portal adapter (`suite-dbus`)
//! - System Tray (`ksni` via `suite-dbus`)

pub mod logging;
pub mod paths;
pub mod settings_store;
pub mod shortcuts;
pub mod single_instance;
pub mod tray;

pub use paths::AppPaths;
pub use settings_store::SettingsStore;
pub use shortcuts::{GlobalShortcutService, ShortcutAction};
pub use single_instance::{AcquireError, SingleInstanceGuard, wake_running_instance};
pub use tray::{TrayAction, TrayHandle, spawn_tray};

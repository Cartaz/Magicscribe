//! XDG locations used by the application.

use std::path::PathBuf;

use ms_core::AppMeta;
use suite_platform::XdgPaths;

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub settings_file: PathBuf,
    pub log_file: PathBuf,
    pub runtime_lock: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        let xdg = XdgPaths::for_app(AppMeta::ORG_NAME);

        // Never fall back to a world-writable directory for the lock.
        let runtime_lock = match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(v) if !v.is_empty() => PathBuf::from(v)
                .join(AppMeta::ORG_NAME)
                .join("runtime.lock"),
            _ => xdg.state_dir.join("runtime.lock"),
        };

        Self {
            settings_file: xdg.config_dir.join("settings.json"),
            log_file: xdg.state_dir.join("magicscribe.log"),
            runtime_lock,
        }
    }
}

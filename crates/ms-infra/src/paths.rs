//! XDG paths matching Python `config/constants.py` and `ui/native/single_instance.py`.

use std::path::PathBuf;

use ms_core::AppMeta;
use suite_platform::XdgPaths;

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub settings_file: PathBuf,
    pub log_dir: PathBuf,
    pub log_file: PathBuf,
    pub runtime_lock: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Self {
        let xdg = XdgPaths::for_app(AppMeta::ORG_NAME);
        let config_dir = xdg.config_dir;
        let settings_file = config_dir.join("settings.json");
        let log_dir = xdg.state_dir;
        let log_file = log_dir.join("magicscribe.log");

        // Match Python single_instance.py: XDG_RUNTIME_DIR/magicscribe/runtime.lock,
        // or fallback to LOG_DIR/runtime.lock when XDG_RUNTIME_DIR is unset.
        let runtime_lock = match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(v) if !v.is_empty() => PathBuf::from(v)
                .join(AppMeta::ORG_NAME)
                .join("runtime.lock"),
            _ => log_dir.join("runtime.lock"),
        };

        Self {
            config_dir,
            settings_file,
            log_dir,
            log_file,
            runtime_lock,
        }
    }
}

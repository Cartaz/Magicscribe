//! Persistent validated JSON settings store with optional coalescing background writer.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use ms_core::SettingsData;
use serde_json::Value;
use suite_platform::atomic_write_bytes;
use tracing::{debug, error, info, warn};

use crate::paths::AppPaths;

struct WriterState {
    pending: Option<SettingsData>,
    closed: bool,
}

struct BackgroundWriter {
    shared: Arc<(Mutex<WriterState>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl BackgroundWriter {
    fn spawn(path: PathBuf) -> Self {
        let shared = Arc::new((
            Mutex::new(WriterState {
                pending: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("magicscribe-settings".into())
            .spawn(move || {
                loop {
                    let snapshot = {
                        let (lock, cvar) = &*worker_shared;
                        let mut state = match lock.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        while state.pending.is_none() && !state.closed {
                            state = match cvar.wait(state) {
                                Ok(g) => g,
                                Err(p) => p.into_inner(),
                            };
                        }
                        if let Some(snap) = state.pending.take() {
                            snap
                        } else {
                            return;
                        }
                    };
                    write_snapshot_atomic(&path, &snapshot);
                }
            })
            .ok();

        Self { shared, handle }
    }

    fn enqueue(&self, snapshot: SettingsData) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut state) = lock.lock()
            && !state.closed
        {
            state.pending = Some(snapshot);
            cvar.notify_one();
        }
    }

    fn close_and_flush(&mut self, final_snapshot: SettingsData) {
        {
            let (lock, cvar) = &*self.shared;
            if let Ok(mut state) = lock.lock() {
                if state.closed {
                    return;
                }
                state.closed = true;
                state.pending = Some(final_snapshot);
                cvar.notify_one();
            }
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_snapshot_atomic(path: &Path, data: &SettingsData) {
    match serde_json::to_string_pretty(&data.to_json_value()) {
        Ok(json) => {
            if let Err(err) = atomic_write_bytes(path, json.as_bytes(), 0o644) {
                error!(
                    "Errore salvataggio impostazioni in {}: {err}",
                    path.display()
                );
            } else {
                debug!("Impostazioni salvate in {}", path.display());
            }
        }
        Err(err) => {
            error!("Errore serializzazione impostazioni: {err}");
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    data: SettingsData,
    writer: Option<BackgroundWriter>,
    closed: bool,
}

impl SettingsStore {
    pub fn new(path: Option<PathBuf>, background_persistence: bool) -> Self {
        let path = path.unwrap_or_else(|| AppPaths::resolve().settings_file);
        let writer = if background_persistence {
            Some(BackgroundWriter::spawn(path.clone()))
        } else {
            None
        };
        Self {
            path,
            data: SettingsData::default(),
            writer,
            closed: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn data(&self) -> &SettingsData {
        &self.data
    }

    pub fn load(&mut self) {
        if !self.path.exists() {
            info!("Nessun file impostazioni trovato, uso i default");
            return;
        }
        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(err) => {
                warn!("Errore caricamento impostazioni: {err}");
                return;
            }
        };
        let parsed: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(err) => {
                warn!("Errore parsing JSON impostazioni: {err}");
                return;
            }
        };
        if !parsed.is_object() {
            warn!("Configurazione ignorata: la radice JSON deve essere un oggetto");
            return;
        }
        let (loaded, migrated_any) = SettingsData::from_json_value(&parsed);
        self.data = loaded;
        info!("Impostazioni caricate da {}", self.path.display());
        if migrated_any {
            self.queue_save();
        }
    }

    pub fn persist_snapshot(&mut self, data: SettingsData) -> bool {
        if self.closed {
            warn!("SettingsStore gia' chiuso: salvataggio ignorato");
            return false;
        }
        if self.data == data {
            return true;
        }
        self.data = data;
        self.queue_save();
        true
    }

    pub fn set_by_key(&mut self, key: &str, value: &Value) -> bool {
        if self.closed {
            warn!("SettingsStore gia' chiuso: mutazione ignorata per '{key}'");
            return false;
        }
        let mut next = self.data.clone();
        if !next.set_by_key(key, value) {
            return false;
        }
        if next == self.data {
            return true;
        }
        self.data = next;
        self.queue_save();
        true
    }

    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(mut writer) = self.writer.take() {
            writer.close_and_flush(self.data.clone());
        }
    }

    fn queue_save(&self) {
        if self.closed {
            return;
        }
        if let Some(writer) = &self.writer {
            writer.enqueue(self.data.clone());
        } else {
            write_snapshot_atomic(&self.path, &self.data);
        }
    }
}

impl Drop for SettingsStore {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ms_core::ToolType;
    use serde_json::json;

    #[test]
    fn set_persists_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut store = SettingsStore::new(Some(path.clone()), false);
        assert!(store.set_by_key("pen_size", &json!(10)));

        let mut reloaded = SettingsStore::new(Some(path), false);
        reloaded.load();
        assert_eq!(reloaded.data().tool_size(ToolType::Pen), 10);
    }

    #[test]
    fn legacy_colors_are_migrated_and_rewritten_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            serde_json::to_string(&json!({
                "pen_color": "rgba(12, 34, 56, 0.5)",
                "line_color": "#80AABBCC"
            }))
            .unwrap(),
        )
        .unwrap();

        let mut store = SettingsStore::new(Some(path.clone()), false);
        store.load();
        assert_eq!(store.data().tool_color(ToolType::Pen), Some("#0c2238"));
        assert_eq!(store.data().tool_color(ToolType::Line), Some("#aabbcc"));

        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["pen_color"], "#0c2238");
        assert_eq!(saved["line_color"], "#aabbcc");
    }

    #[test]
    fn background_persistence_flushes_on_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("background.json");
        let mut store = SettingsStore::new(Some(path.clone()), true);
        assert!(store.set_by_key("pen_size", &json!(17)));
        store.close();

        let mut reloaded = SettingsStore::new(Some(path), false);
        reloaded.load();
        assert_eq!(reloaded.data().tool_size(ToolType::Pen), 17);
    }

    #[test]
    fn closed_settings_reject_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("closed.json");
        let mut store = SettingsStore::new(Some(path), true);
        store.close();
        assert!(!store.set_by_key("pen_size", &json!(22)));
    }

    #[test]
    fn loads_real_python_settings_format_compatibly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r##"{
  "show_control_on_start": true,
  "last_tool": "rect",
  "pen_size": 31,
  "pen_color": "#ff8800",
  "eraser_size": 100,
  "line_size": 3,
  "line_color": "#27ae60",
  "rect_size": 100,
  "rect_color": "#ff0000",
  "circle_size": 3,
  "circle_color": "#ff8800",
  "smooth_size": 5,
  "smooth_color": "#ff0000"
}"##,
        )
        .unwrap();

        let mut store = SettingsStore::new(Some(path), false);
        store.load();
        assert!(store.data().show_control_on_start);
        assert_eq!(store.data().last_tool, ToolType::Rect);
        assert_eq!(store.data().tool_size(ToolType::Pen), 31);
        assert_eq!(store.data().tool_color(ToolType::Pen), Some("#ff8800"));
        assert_eq!(store.data().tool_size(ToolType::Eraser), 100);
        assert_eq!(store.data().tool_size(ToolType::Rect), 100);
    }
}

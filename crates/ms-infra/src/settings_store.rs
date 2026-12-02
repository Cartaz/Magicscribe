//! Validated JSON settings persisted by a coalescing background writer.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use ms_core::SettingsData;
use serde_json::Value;
use suite_platform::atomic_write_bytes;
use tracing::{debug, error, info, warn};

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

    fn close_and_flush(mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut state = match lock.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            state.closed = true;
            cvar.notify_one();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_snapshot_atomic(path: &Path, data: &SettingsData) {
    let json = match serde_json::to_string_pretty(&data.to_json_value()) {
        Ok(json) => json,
        Err(err) => {
            error!("Errore serializzazione impostazioni: {err}");
            return;
        }
    };
    match atomic_write_bytes(path, json.as_bytes(), 0o644) {
        Ok(()) => debug!("Impostazioni salvate in {}", path.display()),
        Err(err) => error!(
            "Errore salvataggio impostazioni in {}: {err}",
            path.display()
        ),
    }
}

/// Keeps an unreadable settings file aside instead of overwriting it with the defaults.
fn set_aside(path: &Path) {
    let mut backup = path.as_os_str().to_os_string();
    backup.push(".bak");
    match fs::rename(path, &backup) {
        Ok(()) => warn!(
            "File impostazioni non valido conservato in {}",
            Path::new(&backup).display()
        ),
        Err(err) => error!("Impossibile conservare il file impostazioni non valido: {err}"),
    }
}

pub struct SettingsStore {
    path: PathBuf,
    data: SettingsData,
    /// What the file on disk already says, as far as we know.
    saved: Option<SettingsData>,
    /// Spawned on the first save.
    writer: Option<BackgroundWriter>,
    closed: bool,
}

impl SettingsStore {
    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            path,
            data: SettingsData::default(),
            saved: None,
            writer: None,
            closed: false,
        };
        let text = match fs::read_to_string(&store.path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                info!("Nessun file impostazioni trovato, uso i default");
                return store;
            }
            Err(err) => {
                warn!("Errore caricamento impostazioni: {err}");
                set_aside(&store.path);
                return store;
            }
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(parsed) if parsed.is_object() => {
                let (loaded, migrated_any) = SettingsData::from_json_value(&parsed);
                store.data = loaded.clone();
                info!("Impostazioni caricate da {}", store.path.display());
                if migrated_any {
                    store.queue_save();
                } else {
                    store.saved = Some(loaded);
                }
            }
            Ok(_) => {
                warn!("Impostazioni ignorate: la radice JSON deve essere un oggetto");
                set_aside(&store.path);
            }
            Err(err) => {
                warn!("Errore parsing JSON impostazioni: {err}");
                set_aside(&store.path);
            }
        }
        store
    }

    pub fn data(&self) -> &SettingsData {
        &self.data
    }

    pub fn persist_snapshot(&mut self, data: SettingsData) {
        if self.closed {
            warn!("SettingsStore già chiuso: salvataggio ignorato");
            return;
        }
        self.data = data;
        if self.saved.as_ref() != Some(&self.data) {
            self.queue_save();
        }
    }

    /// Waits until every queued change is on disk. Nothing is written if nothing changed.
    pub fn close(&mut self) {
        self.closed = true;
        if let Some(writer) = self.writer.take() {
            writer.close_and_flush();
        }
    }

    fn queue_save(&mut self) {
        self.saved = Some(self.data.clone());
        self.writer
            .get_or_insert_with(|| BackgroundWriter::spawn(self.path.clone()))
            .enqueue(self.data.clone());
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

    fn with_pen_size(store: &SettingsStore, size: f64) -> SettingsData {
        let mut data = store.data().clone();
        data.set_tool_size(ToolType::Pen, size);
        data
    }

    #[test]
    fn last_change_is_on_disk_after_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut store = SettingsStore::load(path.clone());
        for size in [10.0, 12.0, 17.0] {
            let data = with_pen_size(&store, size);
            store.persist_snapshot(data);
        }
        store.close();
        let data = with_pen_size(&store, 22.0);
        store.persist_snapshot(data);

        let reloaded = SettingsStore::load(path);
        assert_eq!(reloaded.data().tool_size(ToolType::Pen), 17);
    }

    #[test]
    fn unchanged_settings_do_not_touch_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut store = SettingsStore::load(path.clone());
        store.close();
        assert!(!path.exists());

        let original = r#"{"pen_size": 9, "unknown_future_key": 1}"#;
        fs::write(&path, original).unwrap();
        let mut store = SettingsStore::load(path.clone());
        let data = store.data().clone();
        store.persist_snapshot(data);
        store.close();
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn invalid_files_are_set_aside_instead_of_overwritten() {
        for content in [&b"{ not json"[..], b"[1, 2]", b"\xff\xfe"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            fs::write(&path, content).unwrap();
            let mut store = SettingsStore::load(path.clone());
            assert_eq!(store.data(), &SettingsData::default());
            let data = with_pen_size(&store, 11.0);
            store.persist_snapshot(data);
            store.close();
            let backup = dir.path().join("settings.json.bak");
            assert_eq!(fs::read(backup).unwrap(), content);
            assert_eq!(
                SettingsStore::load(path).data().tool_size(ToolType::Pen),
                11
            );
        }
    }

    #[test]
    fn legacy_colors_are_migrated_and_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r##"{"pen_color": "rgba(12, 34, 56, 0.5)", "line_color": "#80AABBCC"}"##,
        )
        .unwrap();
        let mut store = SettingsStore::load(path.clone());
        assert_eq!(store.data().tool_color(ToolType::Pen), Some("#0c2238"));
        store.close();

        let saved: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["pen_color"], "#0c2238");
        assert_eq!(saved["line_color"], "#aabbcc");
    }
}

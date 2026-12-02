//! Rotating file and console logging, including panics.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ms_core::LogDefaults;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::paths::AppPaths;

#[derive(Clone)]
struct RotatingFileWriter {
    inner: Arc<Mutex<RotatingInner>>,
}

struct RotatingInner {
    path: PathBuf,
    max_bytes: u64,
    backup_count: usize,
    file: Option<File>,
    written: u64,
}

impl RotatingInner {
    fn open(path: PathBuf, max_bytes: u64, backup_count: usize) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            max_bytes,
            backup_count,
            file: Some(file),
            written,
        })
    }

    fn rotate_if_needed(&mut self, incoming: usize) {
        if self.written.saturating_add(incoming as u64) <= self.max_bytes {
            return;
        }
        self.file = None;
        for idx in (1..=self.backup_count).rev() {
            let dst = backup_path(&self.path, idx);
            if idx == self.backup_count {
                let _ = fs::remove_file(&dst);
            }
            let src = if idx == 1 {
                self.path.clone()
            } else {
                backup_path(&self.path, idx - 1)
            };
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        if let Ok(fresh) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            self.file = Some(fresh);
            self.written = 0;
        }
    }
}

fn backup_path(base: &Path, index: usize) -> PathBuf {
    let mut name = base.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

struct WriterGuard<'a>(std::sync::MutexGuard<'a, RotatingInner>);

impl Write for WriterGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.rotate_if_needed(buf.len());
        if let Some(file) = self.0.file.as_mut() {
            let n = file.write(buf)?;
            self.0.written = self.0.written.saturating_add(n as u64);
            Ok(n)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.0.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RotatingFileWriter {
    type Writer = WriterGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        let guard = match self.inner.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        WriterGuard(guard)
    }
}

struct LocalTime;

impl FormatTime for LocalTime {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", jiff::Zoned::now().strftime("%F %T%.3f%:z"))
    }
}

/// Logs panics before the default hook runs: a release build aborts without any other trace.
fn log_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("{info}");
        default_hook(info);
    }));
}

/// Initializes tracing to rotating `$XDG_STATE_HOME/magicscribe/magicscribe.log` (DEBUG+)
/// and stderr (WARN+).
pub fn init_logging(paths: &AppPaths) {
    log_panics();
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_writer(io::stderr)
        .with_ansi(false)
        .without_time()
        .with_target(false);

    let stderr_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));

    let registry = tracing_subscriber::registry().with(tracing_subscriber::Layer::with_filter(
        stderr_layer,
        stderr_filter,
    ));

    if let Ok(inner) = RotatingInner::open(
        paths.log_file.clone(),
        LogDefaults::MAX_BYTES,
        LogDefaults::BACKUP_COUNT,
    ) {
        let file_writer = RotatingFileWriter {
            inner: Arc::new(Mutex::new(inner)),
        };
        let file_layer = tracing_subscriber::fmt::layer()
            .with_writer(file_writer)
            .with_timer(LocalTime)
            .with_ansi(false)
            .with_target(true);
        let file_filter = EnvFilter::new(
            "info,magicscribe=debug,ms_core=debug,ms_infra=debug,ms_render=debug,ms_wayland=debug,suite_dbus=debug",
        );
        let _ = registry
            .with(tracing_subscriber::Layer::with_filter(
                file_layer,
                file_filter,
            ))
            .try_init();
    } else {
        let _ = registry.try_init();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_log_rotates_and_keeps_only_the_configured_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/app.log");
        let inner = RotatingInner::open(path.clone(), 10, 2).unwrap();
        let writer = RotatingFileWriter {
            inner: Arc::new(Mutex::new(inner)),
        };
        for line in ["line-1\n", "line-2\n", "line-3\n", "line-4\n"] {
            writer.make_writer().write_all(line.as_bytes()).unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), "line-4\n");
        assert_eq!(
            fs::read_to_string(backup_path(&path, 1)).unwrap(),
            "line-3\n"
        );
        assert_eq!(
            fs::read_to_string(backup_path(&path, 2)).unwrap(),
            "line-2\n"
        );
        assert!(!backup_path(&path, 3).exists());
    }

    #[test]
    fn timestamps_carry_the_local_offset() {
        let mut text = String::new();
        LocalTime.format_time(&mut Writer::new(&mut text)).unwrap();
        let parsed = jiff::Timestamp::strptime("%F %T%.f%:z", &text).unwrap();
        assert!(jiff::Timestamp::now().duration_since(parsed).as_secs() < 60);
    }
}

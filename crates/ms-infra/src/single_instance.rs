//! Single-instance runtime guard backed by `suite_platform::FileLock`.

use std::path::{Path, PathBuf};

use suite_platform::FileLock;

use crate::paths::AppPaths;

pub struct SingleInstanceGuard {
    path: PathBuf,
    lock: Option<FileLock>,
}

impl SingleInstanceGuard {
    pub fn new(path: Option<PathBuf>) -> Self {
        let path = path.unwrap_or_else(|| AppPaths::resolve().runtime_lock);
        Self { path, lock: None }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Attempts to acquire the non-blocking exclusive lock and record current PID.
    /// Idempotent if already acquired by this guard instance.
    pub fn acquire(&mut self) -> bool {
        if self.lock.is_some() {
            return true;
        }
        match FileLock::try_acquire_with_pid(&self.path) {
            Ok(lock) => {
                self.lock = Some(lock);
                true
            }
            Err(_) => false,
        }
    }

    pub fn release(&mut self) {
        if let Some(lock) = self.lock.take() {
            lock.release();
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_instance_guard_is_exclusive_and_reusable() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("runtime.lock");
        let mut first = SingleInstanceGuard::new(Some(lock_path.clone()));
        let mut second = SingleInstanceGuard::new(Some(lock_path));

        assert!(first.acquire());
        assert!(first.acquire());
        assert!(!second.acquire());

        first.release();
        assert!(second.acquire());
        second.release();
    }

    #[test]
    fn single_instance_guard_writes_owner_pid() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("runtime.lock");
        let mut guard = SingleInstanceGuard::new(Some(lock_path.clone()));

        assert!(guard.acquire());
        let owner = std::fs::read_to_string(&lock_path).unwrap();
        assert!(owner.trim().chars().all(|c| c.is_ascii_digit()));
        assert!(!owner.trim().is_empty());
        guard.release();
    }
}

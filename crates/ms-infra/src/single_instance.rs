//! Single-instance runtime guard backed by `suite_platform::FileLock`.

use std::fs;
use std::io;
use std::path::Path;

use rustix::process::{Pid, Signal, kill_process};
use suite_platform::{FileLock, PlatformError};

#[derive(Debug)]
pub enum AcquireError {
    /// Another instance holds the lock.
    AlreadyRunning,
    /// The lock file could not be created or written.
    Io(String),
}

/// Exclusive lock held until dropped.
pub struct SingleInstanceGuard {
    _lock: FileLock,
}

impl SingleInstanceGuard {
    pub fn acquire(path: &Path) -> Result<Self, AcquireError> {
        match FileLock::try_acquire_with_pid(path) {
            Ok(lock) => Ok(Self { _lock: lock }),
            Err(PlatformError::LockBusy(_)) => Err(AcquireError::AlreadyRunning),
            Err(err) => Err(AcquireError::Io(err.to_string())),
        }
    }
}

/// Asks the instance holding the lock to show its toolbar (`SIGUSR1`).
pub fn wake_running_instance(lock_path: &Path) -> io::Result<()> {
    let recorded = fs::read_to_string(lock_path)?;
    let pid = recorded
        .trim()
        .parse()
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other("PID mancante nel file di lock"))?;
    // The default action of SIGUSR1 is to kill: only signal a process that handles it
    // through a signalfd, i.e. one that keeps it blocked.
    let status = fs::read_to_string(format!("/proc/{}/status", pid.as_raw_nonzero()))?;
    if !blocks_signal(&status, Signal::USR1) {
        return Err(io::Error::other(
            "l'istanza in esecuzione non gestisce SIGUSR1",
        ));
    }
    kill_process(pid, Signal::USR1)?;
    Ok(())
}

fn blocks_signal(proc_status: &str, signal: Signal) -> bool {
    proc_status
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask & (1 << (signal.as_raw() - 1)) != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.lock");
        let first = SingleInstanceGuard::acquire(&path).unwrap();
        assert!(matches!(
            SingleInstanceGuard::acquire(&path),
            Err(AcquireError::AlreadyRunning)
        ));
        let owner = fs::read_to_string(&path).unwrap();
        assert_eq!(owner.trim(), std::process::id().to_string());

        drop(first);
        SingleInstanceGuard::acquire(&path).unwrap();
    }

    #[test]
    fn unusable_lock_path_is_not_reported_as_another_instance() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(matches!(
            SingleInstanceGuard::acquire(&file.join("runtime.lock")),
            Err(AcquireError::Io(_))
        ));
    }

    #[test]
    fn processes_that_would_be_killed_are_not_signalled() {
        assert!(blocks_signal(
            "Name:\tx\nSigBlk:\t0000000000000200\n",
            Signal::USR1
        ));
        assert!(!blocks_signal(
            "Name:\tx\nSigBlk:\t0000000000000000\n",
            Signal::USR1
        ));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.lock");
        assert!(wake_running_instance(&path).is_err());
        fs::write(&path, "not a pid").unwrap();
        assert!(wake_running_instance(&path).is_err());
        // This very process does not block SIGUSR1: signalling it would end the test run.
        fs::write(&path, std::process::id().to_string()).unwrap();
        assert!(wake_running_instance(&path).is_err());
    }
}

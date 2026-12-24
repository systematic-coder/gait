//! Per-session RAII flock lock.
//!
//! A pure path-based file lock: no git handle, no `Repos`. Both the state layer
//! (session log, completion) and the turn engine reach it here — defining it in
//! `session/` keeps the dependency direction state←engine.
//!
//! The lock is a kernel `flock` on the lock file; the kernel releases it when
//! the holder dies, so there is no stale-lock detection. The pid written inside
//! the file is for display only. `flock` is not shared across a host-to-
//! container bind mount, so a session directory must be locked and used from
//! one kernel (host or container, never both).

use std::path::{Path, PathBuf};

// ── Session lock (RAII flock on the lock file) ───────────────────────────────

/// Another process holds the session's lock. [`SessionLock::acquire`] returns it
/// inside its `anyhow::Error`; a caller that treats "busy" differently from an
/// I/O failure checks for it with `downcast_ref`. The `pid` is read from the
/// lock file for display only — the lock itself is the kernel's `flock`.
#[derive(Debug, thiserror::Error)]
#[error("session {dir} is already running (PID {pid})")]
pub struct AlreadyRunning {
    pub dir: String,
    pub pid: String,
}

/// The lock files this process holds through an owning guard. `assume_held`
/// proves a lock only if a live guard in this process owns it, so a stale file
/// that happens to carry this pid proves nothing.
fn held_in_process() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    static HELD: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    HELD.get_or_init(Default::default)
}

const BUSY_RETRIES: u32 = 20;
const BUSY_RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(10);

/// Take an exclusive `flock` on `file`. A busy lock is retried for a fraction of a
/// second first: a process forked from another thread holds a copy of the
/// descriptor until its `exec` closes it, and an exiting process lets its locks go
/// one after the other, so a free lock can look busy for a moment.
pub fn try_lock_with_retry(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    let mut attempts_left = BUSY_RETRIES;
    loop {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) if attempts_left > 0 => {
                attempts_left -= 1;
                std::thread::sleep(BUSY_RETRY_PAUSE);
            }
            result => return result,
        }
    }
}

pub struct SessionLock {
    path: PathBuf,
    /// The open, flock-ed lock file for a lock this handle acquired. The kernel
    /// releases the lock when it closes (including when the holder dies), so
    /// there is no stale-file detection and the file is never deleted. `None`
    /// for a non-owning view of a lock a live turn already holds.
    _file: Option<std::fs::File>,
}

impl SessionLock {
    /// Read-only peek used by bulk classification: does anyone hold the lock?
    /// Takes the lock shared for an instant and drops it; never writes or removes
    /// the file. (A concurrent `acquire` landing in that instant sees the lock as
    /// busy and reports `AlreadyRunning`; the caller retries.)
    pub fn is_running(session_dir: &std::path::Path) -> bool {
        let Ok(file) = std::fs::File::open(session_dir.join("lock")) else {
            return false;
        };
        matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
    }

    /// Take the lock: an exclusive `flock` on the lock file, never released by
    /// deleting the file. The holder's pid is written inside for display only.
    /// Of any number of racing callers exactly one wins; the rest get
    /// `AlreadyRunning`, after the short wait of [`try_lock_with_retry`].
    pub fn acquire(session_dir: &Path) -> anyhow::Result<Self> {
        use std::io::Write;
        let path = session_dir.join("lock");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let busy = || {
            let raw = std::fs::read_to_string(&path).unwrap_or_default();
            anyhow::Error::from(AlreadyRunning {
                dir: format!("{}", session_dir.display()),
                pid: raw.split_whitespace().next().unwrap_or("?").to_owned(),
            })
        };
        match try_lock_with_retry(&file) {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(busy()),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        file.set_len(0)?;
        file.write_all(std::process::id().to_string().as_bytes())?;
        held_in_process().lock().unwrap().insert(path.clone());
        Ok(Self {
            path,
            _file: Some(file),
        })
    }

    /// A non-owning proof that THIS process already holds the session's lock:
    /// a caller running inside a live turn (the turn engine acquired the lock
    /// on its behalf and is parked waiting for the answer, so a second
    /// `acquire` would self-conflict) uses the returned handle as the
    /// `&SessionLock` proof for a `*_locked_by_caller` op. Fails when the
    /// lock file is missing/stale (the lock is free — use [`Self::acquire`])
    /// or when another process holds it. `Drop` does NOT remove the pid file:
    /// the turn's own handle owns it.
    pub fn assume_held(session_dir: &Path) -> anyhow::Result<Self> {
        let path = session_dir.join("lock");
        if !held_in_process().lock().unwrap().contains(&path) {
            anyhow::bail!(
                "the session lock at {} is not held by a live turn of this process",
                session_dir.display()
            );
        }
        Ok(Self { path, _file: None })
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if self._file.is_some() {
            held_in_process().lock().unwrap().remove(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AlreadyRunning, SessionLock};
    use tempfile::TempDir;

    /// True once nothing holds the lock. A lock this process just released can
    /// still read as held for a moment: another test thread that forks a child
    /// at that instant gives the child a copy of the open lock descriptor until
    /// the child's `exec` closes it, and the kernel lock lives as long as any
    /// copy. So a test that releases a lock waits on the condition, not on a
    /// single look.
    fn is_free_soon(dir: &std::path::Path) -> bool {
        for _ in 0..200 {
            if !SessionLock::is_running(dir) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn is_running_false_when_no_lock() {
        let dir = TempDir::new().unwrap();
        assert!(!SessionLock::is_running(dir.path()));
    }

    #[test]
    fn a_leftover_file_with_no_holder_is_not_running() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), std::process::id().to_string()).unwrap();
        assert!(!SessionLock::is_running(dir.path()));
        assert!(SessionLock::acquire(dir.path()).is_ok());
    }

    #[test]
    fn acquiring_a_held_lock_fails_with_the_typed_already_running_error() {
        let dir = TempDir::new().unwrap();
        let _held = SessionLock::acquire(dir.path()).unwrap();
        assert!(SessionLock::is_running(dir.path()));
        let error = SessionLock::acquire(dir.path())
            .err()
            .expect("second acquire fails");
        let busy = error
            .downcast_ref::<AlreadyRunning>()
            .expect("typed busy error");
        assert_eq!(busy.pid, std::process::id().to_string());
    }

    #[test]
    fn releasing_the_lock_frees_it_and_keeps_the_file() {
        let dir = TempDir::new().unwrap();
        let first = SessionLock::acquire(dir.path()).unwrap();
        drop(first);
        assert!(is_free_soon(dir.path()));
        assert!(
            dir.path().join("lock").exists(),
            "the file is never deleted"
        );
        assert!(SessionLock::acquire(dir.path()).is_ok());
    }

    #[test]
    fn a_lock_left_by_a_dead_holder_is_acquirable() {
        let dir = TempDir::new().unwrap();
        // A child process writes its pid into the lock file and exits; the kernel
        // holds nothing for it afterwards.
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo 4242 > \"$1/lock\"")
            .arg("sh")
            .arg(dir.path())
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!SessionLock::is_running(dir.path()));
        assert!(SessionLock::acquire(dir.path()).is_ok());
    }

    #[test]
    fn racing_acquires_leave_exactly_one_winner() {
        let dir = TempDir::new().unwrap();
        let barrier = std::sync::Barrier::new(8);
        let winners = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    barrier.wait();
                    if let Ok(lock) = SessionLock::acquire(dir.path()) {
                        winners.lock().unwrap().push(lock);
                    }
                });
            }
        });
        assert_eq!(winners.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_file_with_our_pid_but_no_guard_is_not_a_held_lock_proof() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), std::process::id().to_string()).unwrap();
        assert!(SessionLock::assume_held(dir.path()).is_err());
    }

    #[test]
    fn assume_held_proves_own_process_lock_and_leaves_the_lock() {
        let dir = TempDir::new().unwrap();
        // Free lock: no proof exists; the caller must acquire instead.
        assert!(SessionLock::assume_held(dir.path()).is_err());
        let owner = SessionLock::acquire(dir.path()).unwrap();
        let proof = SessionLock::assume_held(dir.path()).unwrap();
        assert!(SessionLock::is_running(dir.path()));
        // A non-owning proof does not release the owner's lock.
        drop(proof);
        assert!(SessionLock::is_running(dir.path()));
        drop(owner);
        assert!(is_free_soon(dir.path()));
        assert!(SessionLock::assume_held(dir.path()).is_err());
    }
}

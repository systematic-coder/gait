//! Per-session RAII PID-file lock.
//!
//! A pure path-based file lock: no git handle, no `Repos`. Both the state layer
//! (session log, completion) and the turn engine reach it here — defining it in
//! `session/` keeps the dependency direction state←engine.

use std::path::{Path, PathBuf};

// ── Session lock (RAII PID file) ─────────────────────────────────────────────

/// Another process holds the session's lock. [`SessionLock::acquire`] returns it
/// inside its `anyhow::Error`; a caller that treats "busy" differently from an
/// I/O failure checks for it with `downcast_ref`.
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

pub struct SessionLock {
    path: PathBuf,
    /// `true` for a lock this handle acquired: `Drop` removes the pid file.
    /// `false` for a non-owning view of a lock a live turn already holds —
    /// the turn's own handle owns (and later removes) the file.
    owns_file: bool,
}

/// Read-only: does a live process currently hold this session's lock?
/// No side effects — never writes or removes the lock file.
fn pid_alive(pid: u32) -> bool {
    if std::path::Path::new(&format!("/proc/{}", pid)).exists() {
        return true;
    }
    // SAFETY: kill(pid, 0) sends no signal; it only checks if the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Start time of `pid` in clock ticks since boot (field 22 of `/proc/<pid>/stat`).
/// `None` where `/proc` is unavailable (macOS) or the process is gone.
fn proc_starttime(pid: u32) -> Option<u64> {
    starttime_from_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The command name may contain spaces and parentheses; fields resume after
/// the last ')'. After it, `state` is field 3, so field 22 is index 19.
fn starttime_from_stat(stat: &str) -> Option<u64> {
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// Is the process recorded in a lock file still the one that wrote it? A pid
/// alone is not enough: the lock lives in a workspace that outlives its
/// container, and pids restart from the same numbers, so a lock left by a
/// killed process can name a pid that a different live process (even this
/// one) now holds. The recorded start time tells them apart.
fn holder_is_live(
    raw: &str,
    alive: impl Fn(u32) -> bool,
    starttime: impl Fn(u32) -> Option<u64>,
) -> bool {
    let mut fields = raw.split_whitespace();
    let Some(pid) = fields.next().and_then(|p| p.parse::<u32>().ok()) else {
        return false;
    };
    if !alive(pid) {
        return false;
    }
    match (
        fields.next().and_then(|s| s.parse::<u64>().ok()),
        starttime(pid),
    ) {
        (Some(recorded), Some(current)) => recorded == current,
        _ => true,
    }
}

fn lock_is_held(raw: &str) -> bool {
    holder_is_live(raw, pid_alive, proc_starttime)
}

impl SessionLock {
    /// Read-only peek used by bulk classification. No side effects.
    pub fn is_running(session_dir: &std::path::Path) -> bool {
        let path = session_dir.join("lock");
        std::fs::read_to_string(&path).is_ok_and(|raw| lock_is_held(&raw))
    }

    /// Take the lock. The complete pid contents are written to a private temp
    /// file and `hard_link`ed into place: the link is atomic and fails when the
    /// lock exists, so two callers cannot both succeed and nobody ever sees a
    /// half-written lock. A dead holder's file is removed, then the link is
    /// tried again; whoever loses gets `AlreadyRunning`. An empty or unreadable
    /// lock file (written by an older build mid-write) counts as held until it
    /// is a few seconds old.
    pub fn acquire(session_dir: &Path) -> anyhow::Result<Self> {
        let path = session_dir.join("lock");
        let pid = std::process::id();
        let contents = match proc_starttime(pid) {
            Some(start) => format!("{pid} {start}"),
            None => pid.to_string(),
        };
        let temp = session_dir.join(format!("lock.{pid}.tmp"));
        std::fs::write(&temp, &contents)?;
        let outcome = Self::link_into_place(&temp, &path, session_dir);
        let _removed = std::fs::remove_file(&temp);
        outcome?;
        held_in_process().lock().unwrap().insert(path.clone());
        Ok(Self {
            path,
            owns_file: true,
        })
    }

    fn link_into_place(temp: &Path, path: &Path, session_dir: &Path) -> anyhow::Result<()> {
        let already_running = |raw: &str| {
            anyhow::Error::from(AlreadyRunning {
                dir: session_dir.display().to_string(),
                pid: raw.split_whitespace().next().unwrap_or("?").to_owned(),
            })
        };
        for _ in 0..2 {
            match std::fs::hard_link(temp, path) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let raw = std::fs::read_to_string(path).unwrap_or_default();
                    if raw.trim().is_empty() {
                        let young = std::fs::metadata(path)
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_none_or(|age| age < std::time::Duration::from_secs(5));
                        if young {
                            return Err(already_running(&raw));
                        }
                    } else if lock_is_held(&raw) {
                        return Err(already_running(&raw));
                    }
                    match std::fs::remove_file(path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        let raw = std::fs::read_to_string(path).unwrap_or_default();
        Err(already_running(&raw))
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
        let raw = std::fs::read_to_string(&path)?;
        if !lock_is_held(&raw) {
            anyhow::bail!(
                "no live session lock at {} — the lock is free; acquire it instead",
                session_dir.display()
            );
        }
        if raw.split_whitespace().next() != Some(std::process::id().to_string().as_str())
            || !held_in_process().lock().unwrap().contains(&path)
        {
            anyhow::bail!(
                "the session lock at {} is not held by a live turn of this process",
                session_dir.display()
            );
        }
        Ok(Self {
            path,
            owns_file: false,
        })
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if self.owns_file {
            held_in_process().lock().unwrap().remove(&self.path);
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SessionLock;
    use tempfile::TempDir;

    #[test]
    fn is_running_false_when_no_lock() {
        let dir = TempDir::new().unwrap();
        assert!(!SessionLock::is_running(dir.path()));
    }

    #[test]
    fn is_running_false_on_stale_pid() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), "999999999").unwrap();
        assert!(!SessionLock::is_running(dir.path()));
    }

    #[test]
    fn acquiring_a_held_lock_fails_with_the_typed_already_running_error() {
        let dir = TempDir::new().unwrap();
        let _held = SessionLock::acquire(dir.path()).unwrap();
        let error = SessionLock::acquire(dir.path())
            .err()
            .expect("second acquire fails");
        let busy = error
            .downcast_ref::<super::AlreadyRunning>()
            .expect("typed busy error");
        assert_eq!(busy.pid, std::process::id().to_string());
    }

    #[test]
    fn is_running_true_for_self() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), std::process::id().to_string()).unwrap();
        assert!(SessionLock::is_running(dir.path()));
    }

    #[test]
    fn a_lock_naming_a_reused_pid_is_stale() {
        // Same pid, different start time: a different process now holds the number.
        assert!(!super::holder_is_live("7 100", |_| true, |_| Some(200)));
        assert!(super::holder_is_live("7 100", |_| true, |_| Some(100)));
    }

    #[test]
    fn a_lock_without_a_start_time_falls_back_to_the_pid() {
        assert!(super::holder_is_live("7", |_| true, |_| Some(200)));
        assert!(super::holder_is_live("7 100", |_| true, |_| None));
        assert!(!super::holder_is_live("7 100", |_| false, |_| Some(100)));
    }

    #[test]
    fn starttime_parses_a_command_name_with_spaces_and_parens() {
        // After "(name)": state, then fields 4..=21 (18 numbers), then starttime.
        let stat = format!(
            "42 (a b) c) S {} 777 23",
            (4..=21)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        );
        assert_eq!(super::starttime_from_stat(&stat), Some(777));
        assert_eq!(super::starttime_from_stat("42 (short) S 1"), None);
    }

    #[test]
    fn is_running_false_on_garbage() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), "not-a-pid").unwrap();
        assert!(!SessionLock::is_running(dir.path()));
    }

    #[test]
    fn two_acquires_cannot_both_take_the_lock() {
        let dir = TempDir::new().unwrap();
        let first = SessionLock::acquire(dir.path()).unwrap();
        let err = SessionLock::acquire(dir.path()).err().expect("second acquire fails");
        assert!(err.downcast_ref::<super::AlreadyRunning>().is_some());
        drop(first);
        assert!(SessionLock::acquire(dir.path()).is_ok());
    }

    #[test]
    fn an_empty_lock_file_is_held_not_taken() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), "").unwrap();
        let err = SessionLock::acquire(dir.path()).err().expect("acquire refuses");
        assert!(err.downcast_ref::<super::AlreadyRunning>().is_some());
        assert_eq!(std::fs::read_to_string(dir.path().join("lock")).unwrap(), "");
    }

    #[test]
    fn a_dead_holders_file_is_replaced() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lock"), "999999999").unwrap();
        let lock = SessionLock::acquire(dir.path()).unwrap();
        let raw = std::fs::read_to_string(dir.path().join("lock")).unwrap();
        assert!(raw.starts_with(&std::process::id().to_string()));
        drop(lock);
    }

    #[test]
    fn no_temp_file_is_left_behind() {
        let dir = TempDir::new().unwrap();
        let lock = SessionLock::acquire(dir.path()).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["lock".to_string()]);
        drop(lock);
    }

    #[test]
    fn a_stale_file_with_our_pid_is_not_a_held_lock_proof() {
        let dir = TempDir::new().unwrap();
        // The file names this live process but no guard owns it.
        std::fs::write(dir.path().join("lock"), std::process::id().to_string()).unwrap();
        assert!(SessionLock::assume_held(dir.path()).is_err());
    }

    #[test]
    fn assume_held_proves_own_process_lock_and_leaves_the_file() {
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
        assert!(!SessionLock::is_running(dir.path()));
    }

    #[test]
    fn assume_held_refuses_another_process_lock() {
        let dir = TempDir::new().unwrap();
        // A live pid that is not ours.
        std::fs::write(dir.path().join("lock"), "999999999").unwrap();
        assert!(SessionLock::assume_held(dir.path()).is_err());
    }
}

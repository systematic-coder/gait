//! Stopping a run that another process executes, through its run folder.
//!
//! The engine holds the folder's lock while it runs. Whoever wants the run ended
//! writes `stop_request` there; the engine sees it, stops its steps and lets the
//! lock go. The file means something only while the lock is held, so whoever takes
//! the lock removes it.

use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use gait_core::session::lock::AlreadyRunning;
use gait_core::session::SessionLock;

const REQUEST_FILE: &str = "stop_request";

/// Whether the engine of this run was asked to stop.
pub(crate) fn is_requested(run_dir: &Path) -> bool {
    run_dir.join(REQUEST_FILE).exists()
}

fn remove_request(run_dir: &Path) -> anyhow::Result<()> {
    let path = run_dir.join(REQUEST_FILE);
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Take the run folder's lock and drop a request meant for its last holder.
pub(crate) fn lock_run_dir(run_dir: &Path) -> anyhow::Result<SessionLock> {
    let lock = SessionLock::acquire(run_dir)?;
    remove_request(run_dir)?;
    Ok(lock)
}

/// Take the run folder's lock, asking the engine that holds it to stop, for up to
/// `limit`. `None`: the engine still runs, and the request is withdrawn.
pub fn stop_and_lock(run_dir: &Path, limit: Duration) -> anyhow::Result<Option<SessionLock>> {
    let started = Instant::now();
    // Not a spin: `SessionLock::acquire` waits on a busy lock before it gives up.
    loop {
        match lock_run_dir(run_dir) {
            Ok(lock) => return Ok(Some(lock)),
            Err(e) if e.is::<AlreadyRunning>() => {}
            Err(e) => return Err(e),
        }
        if started.elapsed() >= limit {
            remove_request(run_dir)?;
            return Ok(None);
        }
        // Written on every round: a new holder of the lock removes it.
        let path = run_dir.join(REQUEST_FILE);
        std::fs::write(&path, "").with_context(|| format!("cannot write {}", path.display()))?;
    }
}

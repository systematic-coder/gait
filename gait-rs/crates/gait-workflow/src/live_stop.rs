//! What a signal must stop: the turns and shell groups running now.
//!
//! The run's stop handler exits the process, which runs no drop guards, so
//! everything a step started has to be reachable from here. A turn registers its
//! kill handle, a shell step its process group; both are removed when the step
//! ends. Steps may run at the same time, so this is a set, not a slot.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use gait_core::embed::CascadeKillHandle;

#[derive(Clone)]
pub(crate) enum Live {
    Turn(CascadeKillHandle),
    Group(i32),
}

static LIVE: Mutex<BTreeMap<u64, Live>> = Mutex::new(BTreeMap::new());
static PENDING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(0);

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes its entry when dropped.
pub(crate) struct Registered(u64);

impl Drop for Registered {
    fn drop(&mut self) {
        locked(&LIVE).remove(&self.0);
    }
}

pub(crate) fn register(live: Live) -> Registered {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    locked(&LIVE).insert(id, live);
    Registered(id)
}

fn stop_group(pgid: i32) {
    // SAFETY: killpg only signals a group this run created and still tracks.
    unsafe { libc::killpg(pgid, libc::SIGTERM) };
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
}

/// SIGTERM, then SIGKILL about 300 ms later, to every turn and shell group
/// running now, all at once. Blocks through that escalation.
pub fn kill_all() {
    let live: Vec<Live> = locked(&LIVE).values().cloned().collect();
    let mut joins = Vec::new();
    for item in live {
        match item {
            Live::Turn(handle) => joins.extend(handle.kill_in_background()),
            Live::Group(pgid) => joins.push(std::thread::spawn(move || stop_group(pgid))),
        }
    }
    for join in joins {
        let _ = join.join();
    }
}

/// Keep a background stop thread to be joined before the run returns.
pub(crate) fn defer(join: JoinHandle<()>) {
    locked(&PENDING).push(join);
}

/// Wait for the stop threads of turns that timed out, so their SIGKILL is not
/// lost when the process exits right after the run.
pub fn join_pending() {
    let joins: Vec<_> = locked(&PENDING).drain(..).collect();
    for join in joins {
        let _ = join.join();
    }
}

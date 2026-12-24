//! What a stop of the run must reach: the turns and command groups running now.
//!
//! The run's stop handler exits the process, which runs no drop guards, so
//! everything a step started has to be reachable from here. A turn registers its
//! kill handle, a shell step, hook or record command its process group; both are
//! removed when it ends. Steps may run at the same time, so this is a set, not a slot.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use gait_core::embed::CascadeKillHandle;

#[derive(Clone)]
pub enum Live {
    Turn(CascadeKillHandle),
    Group(i32),
}

static LIVE: Mutex<BTreeMap<u64, Live>> = Mutex::new(BTreeMap::new());
static PENDING: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(0);
/// Set by the first `kill_all`: a step that starts after a stop is stopped as it
/// registers, so a script's next step cannot start work the signal meant to end.
static STOPPING: AtomicBool = AtomicBool::new(false);

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Removes its entry when dropped.
pub struct Registered(u64);

impl Drop for Registered {
    fn drop(&mut self) {
        locked(&LIVE).remove(&self.0);
    }
}

pub fn register(live: Live) -> Registered {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    locked(&LIVE).insert(id, live.clone());
    if STOPPING.load(Ordering::SeqCst) {
        stop_in_background(live);
    }
    Registered(id)
}

fn stop_in_background(live: Live) {
    match live {
        Live::Turn(handle) => defer_all(handle.kill_in_background()),
        Live::Group(pgid) => defer_all(Some(std::thread::spawn(move || stop_group(pgid)))),
    }
}

fn defer_all(join: Option<JoinHandle<()>>) {
    if let Some(join) = join {
        defer(join);
    }
}

/// Whether a stop has begun in this run. A step that ends by a signal while this
/// is set was stopped, not finished.
pub fn is_stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// A new run starts: an earlier run's stop does not apply to it.
pub fn reset() {
    STOPPING.store(false, Ordering::SeqCst);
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
    STOPPING.store(true, Ordering::SeqCst);
    let live: Vec<Live> = locked(&LIVE).values().cloned().collect();
    let mut joins = Vec::new();
    for item in live {
        match item {
            Live::Turn(handle) => joins.extend(handle.kill_in_background()),
            Live::Group(pgid) => joins.push(std::thread::spawn(move || stop_group(pgid))),
        }
    }
    for join in joins {
        join_stop(join);
    }
}

/// Join one stop thread. A panicked stop thread is reported, never propagated.
fn join_stop(join: JoinHandle<()>) {
    if join.join().is_err() {
        gait_core::err_line!("[gait workflow] warning: a stop thread panicked");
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
        join_stop(join);
    }
}

/// Register a bare process group (for tests that run no step).
#[doc(hidden)]
pub fn register_group_for_test(pgid: i32) -> Registered {
    register(Live::Group(pgid))
}

//! Workflow clocks: the time source, and the sleep-until-deadline seam that
//! step timeouts are driven by.
//!
//! COMPILE SEAM (task 1, turn timeouts). This module is here so the red tests in
//! `tests/turn_timeout.rs` can name the surface the timeout work needs: the
//! `Clock` trait, `SystemClock`, a public `FakeClock` and the pure `timed_out`
//! predicate. The behaviour that the timeout implementation owns — the async
//! wake path (`FakeClock::sleep_until`) and the deadline predicate
//! (`timed_out`) — is `todo!()`, so the tests stay red until it lands.

use std::sync::Mutex;
use std::time::Duration;

/// A source of time, and of "resolve once this deadline is reached".
///
/// `Send + Sync` and dyn-compatible: one clock is shared by every step of a run
/// (turns, shells, hooks, record commands and retry back-offs), which is what
/// lets a test drive all of their deadlines with one `FakeClock`.
#[async_trait::async_trait]
pub trait Clock: Send + Sync {
    /// The clock's current reading, counted from an arbitrary origin.
    fn now(&self) -> Duration;

    /// Resolve once the clock reads `deadline` (or later).
    async fn sleep_until(&self, deadline: Duration);
}

/// The real clock: wall time for `now`, a tokio timer for `sleep_until`.
#[derive(Debug, Clone, Copy)]
pub struct SystemClock {
    origin: std::time::Instant,
}

impl SystemClock {
    /// A clock whose zero is now.
    pub fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    async fn sleep_until(&self, deadline: Duration) {
        let now = self.now();
        if deadline > now {
            tokio::time::sleep(deadline - now).await;
        }
    }
}

/// A clock whose time only moves when a test calls [`FakeClock::advance`].
///
/// A test that drives a run with a `FakeClock` asserts its deadlines without
/// spending real time: nothing under test waits unless the test advances.
#[derive(Debug, Default)]
pub struct FakeClock {
    now: Mutex<Duration>,
}

impl FakeClock {
    /// A fake clock reading zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Move the clock forward by `by`, waking every sleeper whose deadline the
    /// clock has now reached (the wake path lands with the timeout
    /// implementation).
    pub fn advance(&self, by: Duration) {
        let mut now = self.now.lock().unwrap();
        *now += by;
    }
}

#[async_trait::async_trait]
impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.lock().unwrap()
    }

    async fn sleep_until(&self, deadline: Duration) {
        let _ = deadline;
        todo!("FakeClock::sleep_until lands with the turn-timeout implementation")
    }
}

/// Whether a step that started at `start` has expired at `now`, given a limit of
/// `limit_ms` milliseconds.
///
/// The limit expires exactly at `start + limit_ms`: a step is timed out when the
/// elapsed time has reached the limit, not only when it exceeds it.
pub fn timed_out(start: Duration, now: Duration, limit_ms: u64) -> bool {
    let _ = (start, now, limit_ms);
    todo!("timed_out lands with the turn-timeout implementation")
}

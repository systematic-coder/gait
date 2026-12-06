//! Workflow clocks: the time source, and the sleep-until-deadline seam that
//! step timeouts are driven by.
//!
//! Every timer a step can wait on (turn and shell timeouts, hooks, record
//! commands, retry back-offs) goes through [`Clock`], so a test can drive them
//! with a [`FakeClock`] while production keeps [`SystemClock`].

use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;

/// A source of time, and of "resolve once this deadline is reached".
///
/// `Send + Sync` and dyn-compatible: one clock is shared by every step of a run
/// (turns, shells, hooks, record commands and retry back-offs), which is what
/// lets a test drive all of their deadlines with one `FakeClock`.
// `async_trait` puts a `#[must_use]` on the boxed future it generates for the
// async method, on top of the one on `sleep_until`; one reason is enough.
#[allow(clippy::double_must_use)]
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
#[derive(Debug)]
pub struct FakeClock {
    now: watch::Sender<Duration>,
}

impl FakeClock {
    /// A fake clock reading zero.
    pub fn new() -> Self {
        Self {
            now: watch::channel(Duration::ZERO).0,
        }
    }

    /// Move the clock forward by `by`, waking every sleeper whose deadline the
    /// clock has now reached.
    pub fn advance(&self, by: Duration) {
        self.now.send_modify(|now| *now += by);
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl Clock for FakeClock {
    fn now(&self) -> Duration {
        *self.now.borrow()
    }

    async fn sleep_until(&self, deadline: Duration) {
        let mut rx = self.now.subscribe();
        // The sender is owned by `self`, so the wait cannot observe a closed channel.
        let _ = rx.wait_for(|now| *now >= deadline).await;
    }
}

/// Whether a step that started at `start` has expired at `now`, given a limit of
/// `limit_ms` milliseconds.
///
/// The limit expires exactly at `start + limit_ms`: a step is timed out when the
/// elapsed time has reached the limit, not only when it exceeds it.
pub fn timed_out(start: Duration, now: Duration, limit_ms: u64) -> bool {
    now.saturating_sub(start) >= Duration::from_millis(limit_ms)
}

/// Drive `fut` for at most `limit_ms` milliseconds on `clock`, counted from
/// now. `Some` is its output; `None` means the limit expired first and `fut`
/// has been dropped (cancelled).
pub async fn within<T>(
    clock: &dyn Clock,
    limit_ms: u64,
    fut: impl Future<Output = T>,
) -> Option<T> {
    let start = clock.now();
    let deadline = start + Duration::from_millis(limit_ms);
    tokio::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return Some(out),
            _ = clock.sleep_until(deadline) => {
                if timed_out(start, clock.now(), limit_ms) {
                    return None;
                }
            }
        }
    }
}

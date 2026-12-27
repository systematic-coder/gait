//! The adapter's only state: an in-memory table of live sessions, keyed by the
//! resolved (gait_dir, session_id). Not authoritative — the on-disk log is.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SETTLE_LIMIT: Duration = Duration::from_secs(10);

/// Discover a gait-dir from an ACP `cwd` by pure walk-up. `$GAIT_DIR` is
/// intentionally NOT consulted (that is `resolve`'s job for the single-cwd CLI):
/// the adapter is a multi-cwd process, so each session resolves from its own cwd.
pub fn discover_gait_dir_for_cwd(cwd: &Path) -> anyhow::Result<PathBuf> {
    gait_core::gait_dir::discover(cwd)
}

/// Per-session bookkeeping: the resolved workspace + the in-flight turn's kill
/// handle and joinable thread (present only while a turn runs; the cascade is
/// taken on completion/cancel, the join handle drained at connection teardown).
#[derive(Default)]
pub struct SessionEntry {
    pub closing: bool,
    pub gait_dir: PathBuf,
    pub codebase: PathBuf,
    pub cascade: Option<gait_core::embed::CascadeKillHandle>,
    /// Per-turn cancel signal, replaced by `set_cancel` each prompt. A
    /// `CancellationToken` cannot be un-cancelled, so it MUST be per-turn, not
    /// per-session, or a cancelled turn would poison later prompts.
    pub cancel: tokio_util::sync::CancellationToken,
    /// Who cancelled the current turn and why, replaced by `set_cancel` with the
    /// token so a prior turn's cause never leaks into the next.
    pub cancel_cause: crate::notice_meta::CauseSlot,
    pub join: Option<std::thread::JoinHandle<()>>,
    pub stops: Vec<std::thread::JoinHandle<()>>,
    /// True once the turn's response has been handed to the client (or the
    /// turn failed); reset by `set_cascade` at the start of the next prompt.
    pub turn_settled: bool,
    /// The running turn's `acp.prompt` span, so a cancel can note itself on it.
    pub prompt_span: Option<tracing::Span>,
    /// `gait/idempotency_key` values already seen for this session's whole
    /// lifetime (not just the current turn) — see `record_idempotency_key`.
    pub seen_idempotency_keys: std::collections::HashSet<String>,
}

#[derive(Clone, Default)]
pub struct SessionMap(
    Arc<Mutex<HashMap<String, SessionEntry>>>,
    Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
    Arc<Mutex<()>>,
    Option<PathBuf>,
);

#[must_use]
pub struct SettleOnDrop {
    map: SessionMap,
    limit: Duration,
    refreshes: Arc<gait_auth::refresh_gate::RefreshGate>,
}

impl Drop for SettleOnDrop {
    fn drop(&mut self) {
        if self.refreshes.close_and_hold() {
            self.refreshes.wait_drained();
            self.map.track_cancelled_turns();
        }
        self.map.settle(self.limit);
    }
}

/// Holds the process refresh gate while the connection is being dropped.
/// This must happen before the connection is dropped, or a turn that loses its
/// connection could record a cancel instead of being redelivered.
#[must_use]
pub struct HoldRefreshesOnDrop {
    refreshes: Arc<gait_auth::refresh_gate::RefreshGate>,
}

impl Drop for HoldRefreshesOnDrop {
    fn drop(&mut self) {
        self.refreshes.close_and_hold();
    }
}

fn join_thread(join: std::thread::JoinHandle<()>) {
    if let Err(error) = join.join() {
        tracing::debug!(?error, "turn/background thread panicked while joining");
    }
}

impl SessionMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// A map whose sessions all live in `dir`, instead of a gait-dir found by
    /// walking up from each session's cwd.
    pub fn with_gait_dir(dir: PathBuf) -> Self {
        Self(
            Default::default(),
            Default::default(),
            Default::default(),
            Some(dir),
        )
    }

    /// The gait-dir for a session rooted at `cwd`: the map's own directory when
    /// one was set, else the walk-up discovery from `cwd`.
    pub fn gait_dir_for_cwd(&self, cwd: &Path) -> anyhow::Result<PathBuf> {
        match &self.3 {
            Some(dir) => Ok(dir.clone()),
            None => discover_gait_dir_for_cwd(cwd),
        }
    }

    pub fn settle_on_drop(&self) -> SettleOnDrop {
        self.settle_guard(
            SETTLE_LIMIT,
            gait_auth::refresh_gate::RefreshGate::process(),
        )
    }

    fn settle_guard(
        &self,
        limit: Duration,
        refreshes: Arc<gait_auth::refresh_gate::RefreshGate>,
    ) -> SettleOnDrop {
        SettleOnDrop {
            map: self.clone(),
            limit,
            refreshes,
        }
    }

    /// Hold refreshes before the connection is dropped. Otherwise a turn that
    /// loses its connection could record a cancel. This guard deliberately does
    /// not wait, leaving that to `SettleOnDrop` after the connection is gone.
    pub fn hold_refreshes_on_drop(&self) -> HoldRefreshesOnDrop {
        self.hold_refreshes_guard(gait_auth::refresh_gate::RefreshGate::process())
    }

    fn hold_refreshes_guard(
        &self,
        refreshes: Arc<gait_auth::refresh_gate::RefreshGate>,
    ) -> HoldRefreshesOnDrop {
        HoldRefreshesOnDrop { refreshes }
    }

    fn settle(&self, limit: Duration) {
        let mut pending = Vec::new();
        {
            let mut sessions = self.0.lock().unwrap();
            for entry in sessions.values_mut() {
                pending.append(&mut entry.stops);
            }
        }
        pending.append(&mut *self.1.lock().unwrap());

        let deadline = Instant::now() + limit;
        loop {
            let mut unfinished = Vec::new();
            for handle in pending {
                if handle.is_finished() {
                    join_thread(handle);
                } else {
                    unfinished.push(handle);
                }
            }
            pending = unfinished;
            if pending.is_empty() {
                return;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    thread_count = pending.len(),
                    "session map settle limit reached"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn track(&self, handle: Option<std::thread::JoinHandle<()>>) {
        let mut handles = self.1.lock().unwrap();
        handles.retain(|handle| !handle.is_finished());
        if let Some(handle) = handle {
            handles.push(handle);
        }
    }

    fn track_cancelled_turns(&self) {
        let handles = {
            let mut sessions = self.0.lock().unwrap();
            sessions
                .values_mut()
                .filter(|entry| entry.cancel.is_cancelled())
                .filter_map(|entry| entry.join.take())
                .collect::<Vec<_>>()
        };
        for handle in handles {
            self.track(Some(handle));
        }
    }

    /// Record a freshly-minted session. session-ids are globally unique, so the
    /// single-key index is unambiguous; `contains` still checks the (gait_dir,
    /// session_id) pair for the Phase-1 collision test.
    pub fn insert(&self, gait_dir: PathBuf, session_id: String, codebase: PathBuf) {
        self.0.lock().unwrap().insert(
            session_id,
            SessionEntry {
                closing: false,
                gait_dir,
                codebase,
                cascade: None,
                cancel: tokio_util::sync::CancellationToken::new(),
                cancel_cause: Default::default(),
                join: None,
                stops: Vec::new(),
                turn_settled: false,
                prompt_span: None,
                seen_idempotency_keys: std::collections::HashSet::new(),
            },
        );
    }

    /// Attach a persisted session after its caller has validated the durable
    /// identity. Returns whether a new entry was inserted. Re-attaching the
    /// same idle/completed session is harmless; a conflicting or still-running
    /// entry is rejected instead of dropping its turn coordination state.
    pub fn attach_existing(
        &self,
        gait_dir: PathBuf,
        session_id: String,
        codebase: PathBuf,
    ) -> Result<bool, String> {
        let mut sessions = self.0.lock().unwrap();
        let Some(entry) = sessions.get(&session_id) else {
            sessions.insert(
                session_id,
                SessionEntry {
                    closing: false,
                    gait_dir,
                    codebase,
                    cascade: None,
                    cancel: tokio_util::sync::CancellationToken::new(),
                    cancel_cause: Default::default(),
                    join: None,
                    stops: Vec::new(),
                    turn_settled: false,
                    prompt_span: None,
                    seen_idempotency_keys: std::collections::HashSet::new(),
                },
            );
            return Ok(true);
        };

        if entry.gait_dir != gait_dir || entry.codebase != codebase {
            return Err(format!(
                "session is already attached to another workspace: {session_id}"
            ));
        }
        if entry.closing {
            return Err(format!("session is closing: {session_id}"));
        }
        if entry.join.as_ref().is_some_and(|join| !join.is_finished()) {
            return Err(format!(
                "session already has an in-flight turn: {session_id}"
            ));
        }
        Ok(false)
    }

    /// `(gait_dir, codebase)` for a known session, else `None`.
    pub fn resolve(&self, session_id: &str) -> Option<(PathBuf, PathBuf)> {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .map(|e| (e.gait_dir.clone(), e.codebase.clone()))
    }

    pub fn is_closing(&self, session_id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|e| e.closing)
    }

    pub fn set_cascade(&self, session_id: &str, handle: gait_core::embed::CascadeKillHandle) {
        if let Some(e) = self.0.lock().unwrap().get_mut(session_id) {
            e.cascade = Some(handle);
            e.turn_settled = false;
        }
    }

    /// Mark the current turn as settled: its response has been sent to the
    /// client, so the client's next prompt must not be rejected as busy even
    /// though the turn thread is still alive while it tears down. No-op for an
    /// unknown session.
    pub fn mark_turn_settled(&self, session_id: &str) {
        if let Some(e) = self.0.lock().unwrap().get_mut(session_id) {
            e.turn_settled = true;
        }
    }

    pub fn take_cascade(&self, session_id: &str) -> Option<gait_core::embed::CascadeKillHandle> {
        self.0
            .lock()
            .unwrap()
            .get_mut(session_id)
            .and_then(|e| e.cascade.take())
    }

    /// Mint-and-store the per-turn cancel token (mirrors `set_cascade`). Called
    /// at the start of each prompt so a prior turn's tripped token is discarded.
    pub fn set_cancel(&self, session_id: &str, token: tokio_util::sync::CancellationToken) {
        if let Some(e) = self.0.lock().unwrap().get_mut(session_id) {
            e.cancel = token;
            e.cancel_cause = Default::default();
        }
    }

    /// The current turn's cancel-cause slot, to hand to the turn source so
    /// cancels it initiates (a declined elicitation) record into the same place.
    pub fn cancel_cause_slot(&self, session_id: &str) -> crate::notice_meta::CauseSlot {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .map(|e| e.cancel_cause.clone())
            .unwrap_or_default()
    }

    /// Remember the running turn's `acp.prompt` span (replaced each prompt).
    pub fn set_prompt_span(&self, session_id: &str, span: tracing::Span) {
        if let Some(e) = self.0.lock().unwrap().get_mut(session_id) {
            e.prompt_span = Some(span);
        }
    }

    /// Drop the turn's `acp.prompt` span handle once the turn is over, so the
    /// span can close.
    pub fn clear_prompt_span(&self, session_id: &str) {
        if let Some(e) = self.0.lock().unwrap().get_mut(session_id) {
            e.prompt_span = None;
        }
    }

    /// The current turn's `acp.prompt` span, if the session has one.
    pub fn prompt_span(&self, session_id: &str) -> Option<tracing::Span> {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .and_then(|e| e.prompt_span.clone())
    }

    /// Who cancelled the current turn and why, if a cause was recorded.
    pub fn cancel_cause(&self, session_id: &str) -> Option<gait_state::proto::events::CancelCause> {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .and_then(|e| e.cancel_cause.lock().unwrap().clone())
    }

    /// Fire both cancel signals for an in-flight turn: trip the token (unblocks a
    /// pending permission await) and `kill()` the cascade (SIGTERM a running
    /// brain). Peeks — does NOT take the cascade, which the turn thread's own
    /// completion path still calls `take_cascade` on. No-op on unknown session.
    pub fn cancel(&self, session_id: &str, cause: Option<gait_state::proto::events::CancelCause>) {
        let cascade = {
            let guard = self.0.lock().unwrap();
            guard.get(session_id).map(|entry| {
                crate::notice_meta::record_cause(&entry.cancel_cause, cause);
                entry.cancel.cancel();
                entry.cascade.clone()
            })
        };
        if let Some(cascade) = cascade.flatten() {
            let stop = cascade.kill_in_background();
            if let Some(stop) = stop {
                let mut guard = self.0.lock().unwrap();
                if let Some(entry) = guard.get_mut(session_id) {
                    entry.stops.retain(|handle| !handle.is_finished());
                    entry.stops.push(stop);
                } else {
                    drop(guard);
                    self.track(Some(stop));
                }
            }
        }
    }

    /// Did the current turn get cancelled? Read by the completion path to force
    /// `StopReason::Cancelled` regardless of what the sink captured.
    pub fn was_cancelled(&self, session_id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|e| e.cancel.is_cancelled())
    }

    /// Whether this session already has an unfinished turn thread tracked.
    /// `PromptRequest`'s handler must check this BEFORE overwriting
    /// `cascade`/`cancel`/`join` for a session — otherwise a second concurrent
    /// request (which is going to be rejected once it reaches `SessionLock`
    /// anyway) clobbers the first turn's live bookkeeping in the window
    /// before its own rejection lands.
    ///
    /// A turn counts as live only while its join handle exists, the thread has
    /// not finished, AND the turn has not yet been marked settled. The turn
    /// thread sends the client its response before it returns from its closure
    /// and tears down its runtime/LocalSet, so `is_finished()` alone is still
    /// false in the window where the client has already seen the response and
    /// may immediately send its next prompt; without the settled flag that
    /// next prompt would spuriously fail with a transient `session_busy`.
    pub fn has_live_turn(&self, session_id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|e| e.join.as_ref().is_some_and(|j| !j.is_finished()) && !e.turn_settled)
    }

    /// Whether `key` has already been recorded as seen for `session_id` — a
    /// pure read, no mutation. The handler calls this FIRST, before any
    /// other admission check (e.g. `has_live_turn`), so a genuine repeat of
    /// an already-*admitted* prompt is always caught, regardless of what
    /// else is going on in the session. Returns `false` for an unknown
    /// session (nothing recorded there; `resolve()` rejects unknown sessions
    /// separately).
    pub fn has_seen_idempotency_key(&self, session_id: &str, key: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|e| e.seen_idempotency_keys.contains(key))
    }

    /// Record `key` as seen for `session_id`. Callers MUST call this only
    /// after a request has passed every other admission check (in
    /// particular `has_live_turn`) and is actually going to run — recording
    /// any earlier would permanently blacklist a key whose logical prompt
    /// was rejected for some unrelated reason and never executed, silently
    /// dropping a legitimate later retry of that same prompt. No-op for an
    /// unknown session — nothing to record against; `resolve()` already
    /// rejects unknown sessions separately.
    pub fn record_idempotency_key(&self, session_id: &str, key: &str) {
        if let Some(entry) = self.0.lock().unwrap().get_mut(session_id) {
            entry.seen_idempotency_keys.insert(key.to_string());
        }
    }

    /// Release a recorded `key` for `session_id`, for a turn that failed before
    /// its trigger became durable: the prompt never ran, so a retry carrying
    /// the same key must be accepted.
    pub fn forget_idempotency_key(&self, session_id: &str, key: &str) {
        if let Some(entry) = self.0.lock().unwrap().get_mut(session_id) {
            entry.seen_idempotency_keys.remove(key);
        }
    }

    /// Store the turn's joinable thread so `drain` can reap it on teardown.
    pub fn set_turn_thread(&self, session_id: &str, join: std::thread::JoinHandle<()>) {
        if let Some(e) = self.0.lock().unwrap().get_mut(session_id) {
            e.join = Some(join);
        }
    }

    /// Connection-teardown drain (design §4a): kill every in-flight brain and
    /// join its thread. Takes the handles out from under the lock FIRST, then
    /// kills+joins with the lock released — the turn threads themselves call
    /// `take_cascade`, so holding the lock across `join()` would deadlock.
    pub fn drain(&self) {
        let mut pending = Vec::new();
        {
            let mut g = self.0.lock().unwrap();
            for e in g.values_mut() {
                pending.push((
                    e.cascade.take(),
                    e.join.take(),
                    std::mem::take(&mut e.stops),
                ));
            }
        }
        let mut stops = Vec::new();
        let mut turns = Vec::new();
        for (cascade, join, mut entry_stops) in pending {
            if let Some(c) = cascade
                && let Some(stop) = c.kill_in_background()
            {
                stops.push(stop);
            }
            stops.append(&mut entry_stops);
            turns.push(join);
        }
        for stop in stops {
            join_thread(stop);
        }
        for join in turns.into_iter().flatten() {
            join_thread(join);
        }
        let tracked = std::mem::take(&mut *self.1.lock().unwrap());
        for handle in tracked {
            join_thread(handle);
        }
    }

    /// The distinct gait-dirs this connection has touched (one per workspace the
    /// client opened a session in). Used by `session/list` when the request omits
    /// a cwd filter, and by close/delete to locate a session's gait-dir.
    pub fn known_gait_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = self
            .0
            .lock()
            .unwrap()
            .values()
            .filter(|e| !e.closing)
            .map(|e| e.gait_dir.clone())
            .collect();
        dirs.sort();
        dirs.dedup();
        dirs
    }

    /// Cancel any in-flight turn, join its thread, and drop the entry. Idempotent:
    /// a session not in the map (already closed, or persisted by a prior
    /// connection) is a no-op. Returns the entry's gait_dir if it was present.
    pub fn remove(&self, session_id: &str) -> Option<PathBuf> {
        let entry = self.0.lock().unwrap().remove(session_id)?;
        // Neither removal path may skip the cascade stop, or a hung brain would
        // survive until its own deadline.
        entry.cancel.cancel();
        if let Some(cascade) = entry.cascade {
            cascade.kill();
        }
        for stop in entry.stops {
            self.track(Some(stop));
        }
        if let Some(join) = entry.join {
            join_thread(join);
        }
        Some(entry.gait_dir)
    }

    /// Stop a session, run `work`, and deliver its result. A deferred close
    /// remains visible (and marked closing) until all turn teardown is done.
    pub fn remove_then<R: Send + 'static>(
        &self,
        session_id: &str,
        work: impl FnOnce() -> R + Send + 'static,
        reply: impl FnOnce(R) + Send + 'static,
    ) {
        let (entry, deferred) = {
            let mut sessions = self.0.lock().unwrap();
            let Some(entry) = sessions.get_mut(session_id) else {
                drop(sessions);
                let result = {
                    let _work_lock = self
                        .2
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    work()
                };
                reply(result);
                return;
            };
            let finished = entry
                .join
                .as_ref()
                .is_none_or(std::thread::JoinHandle::is_finished);
            entry.stops.retain(|stop| !stop.is_finished());
            if entry.cascade.is_none() && finished && entry.stops.is_empty() {
                let entry = sessions.remove(session_id).unwrap();
                (entry, false)
            } else {
                entry.closing = true;
                (
                    SessionEntry {
                        gait_dir: entry.gait_dir.clone(),
                        codebase: entry.codebase.clone(),
                        cascade: entry.cascade.clone(),
                        cancel: entry.cancel.clone(),
                        cancel_cause: entry.cancel_cause.clone(),
                        join: entry.join.take(),
                        stops: std::mem::take(&mut entry.stops),
                        turn_settled: entry.turn_settled,
                        prompt_span: entry.prompt_span.clone(),
                        seen_idempotency_keys: entry.seen_idempotency_keys.clone(),
                        closing: true,
                    },
                    true,
                )
            }
        };
        entry.cancel.cancel();
        let stop = entry
            .cascade
            .and_then(|cascade| cascade.kill_in_background());
        let turn = entry.join;
        let mut stops = entry.stops;
        if !deferred {
            if let Some(turn) = turn {
                join_thread(turn);
            }
            let result = {
                let _work_lock = self
                    .2
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                work()
            };
            reply(result);
            return;
        }
        let map = self.clone();
        let sid = session_id.to_owned();
        let handle = std::thread::spawn(move || {
            stops.retain(|stop| !stop.is_finished());
            for stop in stops {
                join_thread(stop);
            }
            if let Some(stop) = stop {
                join_thread(stop);
            }
            if let Some(turn) = turn {
                join_thread(turn);
            }
            let result = {
                let _work_lock = map
                    .2
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                work()
            };
            let added_stops = map
                .0
                .lock()
                .unwrap()
                .remove(&sid)
                .map(|entry| entry.stops)
                .unwrap_or_default();
            for added_stop in added_stops {
                join_thread(added_stop);
            }
            reply(result);
        });
        self.track(Some(handle));
    }

    pub fn contains(&self, gait_dir: &Path, session_id: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|e| e.gait_dir == gait_dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    #[test]
    fn insert_then_contains() {
        let m = SessionMap::new();
        m.insert(
            PathBuf::from("/g/.gait"),
            "sess-1".into(),
            PathBuf::from("/g"),
        );
        assert!(m.contains(Path::new("/g/.gait"), "sess-1"));
        assert!(!m.contains(Path::new("/other/.gait"), "sess-1"));
    }

    #[test]
    fn remove_then_runs_inline_without_a_turn() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let (done_tx, done_rx) = mpsc::channel();
        map.remove_then("session", || (), move |_| done_tx.send(()).unwrap());
        assert!(done_rx.try_recv().is_ok());
    }

    #[test]
    fn removal_waits_for_a_stop_still_running() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let (release_tx, release_rx) = mpsc::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_thread = Arc::clone(&stopped);
        let stop = std::thread::spawn(move || {
            release_rx.recv().unwrap();
            stopped_thread.store(true, Ordering::SeqCst);
        });
        map.0
            .lock()
            .unwrap()
            .get_mut("session")
            .unwrap()
            .stops
            .push(stop);

        let (reply_tx, reply_rx) = mpsc::channel();
        let stopped_for_work = Arc::clone(&stopped);
        map.remove_then(
            "session",
            move || stopped_for_work.load(Ordering::SeqCst),
            move |result| reply_tx.send(result).unwrap(),
        );
        assert!(!stopped.load(Ordering::SeqCst));
        assert!(reply_rx.try_recv().is_err());

        release_tx.send(()).unwrap();
        assert!(
            reply_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        );
    }

    #[test]
    fn drain_waits_for_a_stop_still_running() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_thread = Arc::clone(&stopped);
        let stop = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            stopped_thread.store(true, Ordering::SeqCst);
        });
        map.0
            .lock()
            .unwrap()
            .get_mut("session")
            .unwrap()
            .stops
            .push(stop);

        map.drain();
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn dropping_the_settle_guard_waits_for_stops_and_removals() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "a".into(), PathBuf::from("/g"));
        map.insert(PathBuf::from("/g"), "b".into(), PathBuf::from("/g"));

        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_thread = Arc::clone(&stopped);
        let stop = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            stopped_thread.store(true, Ordering::SeqCst);
        });
        map.0.lock().unwrap().get_mut("a").unwrap().stops.push(stop);

        let removed = Arc::new(AtomicBool::new(false));
        let removed_work = Arc::clone(&removed);
        let turn = std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_millis(100)));
        map.set_turn_thread("b", turn);
        let (reply_tx, reply_rx) = mpsc::channel();
        map.remove_then(
            "b",
            move || {
                removed_work.store(true, Ordering::SeqCst);
            },
            move |_| reply_tx.send(()).unwrap(),
        );

        drop(map.settle_on_drop());
        assert!(stopped.load(Ordering::SeqCst));
        assert!(removed.load(Ordering::SeqCst));
        assert!(reply_rx.try_recv().is_ok());
    }

    #[test]
    fn settle_gives_up_after_the_limit() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let (release_tx, release_rx) = mpsc::channel();
        let stop = std::thread::spawn(move || release_rx.recv().unwrap());
        map.0
            .lock()
            .unwrap()
            .get_mut("session")
            .unwrap()
            .stops
            .push(stop);

        let started = std::time::Instant::now();
        map.settle(std::time::Duration::from_millis(100));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        release_tx.send(()).unwrap();
    }

    #[test]
    fn remove_then_runs_after_a_live_turn_ends() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let (release_tx, release_rx) = mpsc::channel();
        let turn = std::thread::spawn(move || release_rx.recv().unwrap());
        map.set_turn_thread("session", turn);
        let (done_tx, done_rx) = mpsc::channel();
        map.remove_then("session", || (), move |_| done_tx.send(()).unwrap());
        assert!(done_rx.try_recv().is_err());
        assert!(map.is_closing("session"));
        assert!(map.resolve("session").is_some());
        release_tx.send(()).unwrap();
        map.drain();
        assert!(done_rx.try_recv().is_ok());
        assert!(map.resolve("session").is_none());
    }

    #[test]
    fn removal_works_never_overlap() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session-1".into(), PathBuf::from("/g"));
        map.insert(PathBuf::from("/g"), "session-2".into(), PathBuf::from("/g"));

        let (release_1_tx, release_1_rx) = mpsc::channel();
        let (release_2_tx, release_2_rx) = mpsc::channel();
        map.set_turn_thread(
            "session-1",
            std::thread::spawn(move || release_1_rx.recv().unwrap()),
        );
        map.set_turn_thread(
            "session-2",
            std::thread::spawn(move || release_2_rx.recv().unwrap()),
        );

        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let maximum = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (reply_tx, reply_rx) = mpsc::channel();
        for session_id in ["session-1", "session-2"] {
            let running = Arc::clone(&running);
            let maximum = Arc::clone(&maximum);
            let reply_tx = reply_tx.clone();
            map.remove_then(
                session_id,
                move || {
                    let now = running.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    maximum.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                },
                move |_| reply_tx.send(()).unwrap(),
            );
        }

        release_1_tx.send(()).unwrap();
        release_2_tx.send(()).unwrap();
        map.drain();

        assert_eq!(maximum.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(reply_rx.try_recv().is_ok());
        assert!(reply_rx.try_recv().is_ok());
    }

    #[test]
    fn same_session_id_different_gait_dirs_do_not_collide() {
        let m = SessionMap::new();
        m.insert(
            PathBuf::from("/a/.gait"),
            "sess".into(),
            PathBuf::from("/a"),
        );
        assert!(!m.contains(Path::new("/b/.gait"), "sess"));
    }

    #[test]
    fn resolve_returns_gait_dir_and_codebase() {
        let m = SessionMap::new();
        m.insert(
            PathBuf::from("/g/.gait"),
            "sess-1".into(),
            PathBuf::from("/code"),
        );
        assert_eq!(
            m.resolve("sess-1"),
            Some((PathBuf::from("/g/.gait"), PathBuf::from("/code")))
        );
        assert_eq!(m.resolve("missing"), None);
    }

    #[test]
    fn attach_existing_inserts_then_is_idempotent() {
        let m = SessionMap::new();
        let gait_dir = PathBuf::from("/g/.gait");
        let codebase = PathBuf::from("/code");
        assert!(
            m.attach_existing(gait_dir.clone(), "sess-1".into(), codebase.clone())
                .unwrap()
        );
        assert!(
            !m.attach_existing(gait_dir.clone(), "sess-1".into(), codebase.clone())
                .unwrap()
        );
        assert_eq!(m.resolve("sess-1"), Some((gait_dir, codebase)));
    }

    #[test]
    fn attach_existing_rejects_conflicting_workspace() {
        let m = SessionMap::new();
        m.insert(
            PathBuf::from("/g/.gait"),
            "sess-1".into(),
            PathBuf::from("/code"),
        );
        assert!(
            m.attach_existing(
                PathBuf::from("/other/.gait"),
                "sess-1".into(),
                PathBuf::from("/other"),
            )
            .is_err()
        );
    }

    #[test]
    fn set_then_take_cascade_is_one_shot() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.set_cascade("s", gait_core::embed::CascadeKillHandle::new());
        assert!(m.take_cascade("s").is_some());
        assert!(
            m.take_cascade("s").is_none(),
            "cascade is taken exactly once"
        );
    }

    #[test]
    fn take_cascade_unknown_session_is_none() {
        let m = SessionMap::new();
        assert!(m.take_cascade("nope").is_none());
    }

    #[test]
    fn cancel_unknown_session_is_noop() {
        let m = SessionMap::new();
        m.cancel("nope", None); // must not panic
        assert!(!m.was_cancelled("nope"));
    }

    #[test]
    fn cancel_trips_the_token() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.set_cancel("s", tokio_util::sync::CancellationToken::new());
        assert!(!m.was_cancelled("s"), "fresh token is not cancelled");
        m.cancel("s", None);
        assert!(m.was_cancelled("s"), "cancel() trips the entry token");
    }

    #[test]
    fn cancel_peeks_and_leaves_the_cascade_takeable() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.set_cascade("s", gait_core::embed::CascadeKillHandle::new());
        m.cancel("s", None);
        assert!(
            m.take_cascade("s").is_some(),
            "cancel() must not consume the cascade the turn thread still takes"
        );
    }

    #[test]
    fn set_cancel_resets_a_tripped_token() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.set_cancel("s", tokio_util::sync::CancellationToken::new());
        m.cancel("s", None);
        assert!(m.was_cancelled("s"));
        // Next prompt mints a fresh token -> the session is no longer cancelled.
        m.set_cancel("s", tokio_util::sync::CancellationToken::new());
        assert!(
            !m.was_cancelled("s"),
            "a fresh per-prompt token clears cancellation"
        );
    }

    #[test]
    fn resolve_follows_gaitref_pointer() {
        // The shipped convention: `.gaitref` is the pointer FILE (not `.gait`).
        let t = tempfile::TempDir::new().unwrap();
        let gait_dir = t.path().join("home");
        std::fs::write(
            t.path().join(".gaitref"),
            format!("gaitdir: {}\n", gait_dir.display()),
        )
        .unwrap();
        let got = discover_gait_dir_for_cwd(t.path()).unwrap();
        assert_eq!(got, gait_dir);
    }

    #[test]
    fn resolve_finds_dot_gait_directory() {
        // `.gait/` is a directory in the shipped convention.
        let t = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(t.path().join(".gait")).unwrap();
        assert_eq!(
            discover_gait_dir_for_cwd(t.path()).unwrap(),
            t.path().join(".gait")
        );
    }

    #[test]
    fn resolve_errors_when_no_workspace_above() {
        let t = tempfile::TempDir::new().unwrap(); // no .gait/ or .gaitref anywhere
        assert!(discover_gait_dir_for_cwd(t.path()).is_err());
    }

    #[test]
    fn map_is_send_sync_clone() {
        fn assert_bounds<T: Send + Sync + Clone>() {}
        assert_bounds::<SessionMap>();
    }

    #[test]
    fn known_gait_dirs_dedups_and_sorts() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/b/.gait"), "s1".into(), PathBuf::from("/b"));
        m.insert(PathBuf::from("/a/.gait"), "s2".into(), PathBuf::from("/a"));
        m.insert(PathBuf::from("/a/.gait"), "s3".into(), PathBuf::from("/a"));
        assert_eq!(
            m.known_gait_dirs(),
            vec![PathBuf::from("/a/.gait"), PathBuf::from("/b/.gait")]
        );
    }

    #[test]
    fn known_gait_dirs_empty_map_is_empty() {
        let m = SessionMap::new();
        assert!(m.known_gait_dirs().is_empty());
    }

    #[test]
    fn remove_returns_gait_dir_and_drops_entry() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        assert_eq!(m.remove("s"), Some(PathBuf::from("/g/.gait")));
        assert!(!m.contains(Path::new("/g/.gait"), "s"));
        assert_eq!(m.known_gait_dirs(), Vec::<PathBuf>::new());
    }

    #[test]
    fn remove_unknown_session_is_noop() {
        let m = SessionMap::new();
        assert_eq!(m.remove("nope"), None);
    }

    #[test]
    fn has_live_turn_false_for_unknown_session() {
        let m = SessionMap::new();
        assert!(!m.has_live_turn("nope"));
    }

    #[test]
    fn has_live_turn_false_when_no_thread_set() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        assert!(!m.has_live_turn("s"));
    }

    #[test]
    fn has_live_turn_true_while_thread_running() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        m.set_turn_thread(
            "s",
            std::thread::spawn(move || {
                let _ = rx.recv();
            }),
        );
        assert!(m.has_live_turn("s"));
        drop(tx); // let the thread finish so the test doesn't leak it
    }

    #[test]
    fn has_live_turn_false_after_thread_finishes() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        let join = std::thread::spawn(|| {});
        join.join().unwrap();
        // Re-spawn a finished handle isn't possible; store a fresh already-done one.
        m.set_turn_thread("s", std::thread::spawn(|| {}));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while m.has_live_turn("s") {
            assert!(
                std::time::Instant::now() < deadline,
                "turn thread never observed as finished"
            );
            std::thread::yield_now();
        }
        assert!(!m.has_live_turn("s"));
    }

    #[test]
    fn remove_cancels_and_joins_live_turn() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.set_cancel("s", tokio_util::sync::CancellationToken::new());
        m.set_turn_thread("s", std::thread::spawn(|| {}));
        // Must not panic (join succeeds) and must return the gait_dir; the
        // thread's completion is implicit in remove() returning at all.
        assert_eq!(m.remove("s"), Some(PathBuf::from("/g/.gait")));
        assert!(
            !m.contains(Path::new("/g/.gait"), "s"),
            "entry dropped after remove"
        );
    }

    #[test]
    fn has_seen_idempotency_key_false_until_recorded() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        assert!(!m.has_seen_idempotency_key("s", "k1"));
        m.record_idempotency_key("s", "k1");
        assert!(m.has_seen_idempotency_key("s", "k1"));
    }

    #[test]
    fn forget_idempotency_key_releases_only_that_key() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.record_idempotency_key("s", "k1");
        m.record_idempotency_key("s", "k2");
        m.forget_idempotency_key("s", "k1");
        assert!(!m.has_seen_idempotency_key("s", "k1"));
        assert!(m.has_seen_idempotency_key("s", "k2"));
    }

    #[test]
    fn record_idempotency_key_distinguishes_keys() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        m.record_idempotency_key("s", "k1");
        assert!(!m.has_seen_idempotency_key("s", "k2"));
    }

    #[test]
    fn has_seen_idempotency_key_false_for_unknown_session() {
        let m = SessionMap::new();
        assert!(!m.has_seen_idempotency_key("nope", "k1"));
    }

    #[test]
    fn has_live_turn_false_once_turn_settled_even_while_thread_runs() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        m.set_turn_thread(
            "s",
            std::thread::spawn(move || {
                let _ = rx.recv();
            }),
        );
        assert!(m.has_live_turn("s"), "running, unsettled turn is live");
        m.mark_turn_settled("s");
        assert!(
            !m.has_live_turn("s"),
            "a settled turn is not live even while its thread is still running"
        );
        drop(tx); // let the thread finish so the test doesn't leak it
    }

    #[test]
    fn set_cascade_reopens_a_settled_turn() {
        let m = SessionMap::new();
        m.insert(PathBuf::from("/g/.gait"), "s".into(), PathBuf::from("/c"));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        m.set_turn_thread(
            "s",
            std::thread::spawn(move || {
                let _ = rx.recv();
            }),
        );
        m.mark_turn_settled("s");
        // A new prompt starts: set_cascade runs before the new turn thread is
        // spawned, so the turn is unsettled again even though a thread (the
        // previous one, still alive) is tracked.
        m.set_cascade("s", gait_core::embed::CascadeKillHandle::new());
        assert!(
            m.has_live_turn("s"),
            "a fresh prompt makes the turn live again"
        );
        drop(tx); // let the thread finish so the test doesn't leak it
    }

    #[test]
    fn record_idempotency_key_unknown_session_is_noop() {
        let m = SessionMap::new();
        m.record_idempotency_key("nope", "k1");
        assert!(!m.has_seen_idempotency_key("nope", "k1"));
    }

    #[test]
    fn a_settle_waits_past_its_limit_until_the_refreshed_token_is_saved() {
        use gait_auth::{AuthContext, AuthMethod};

        let runtime = std::sync::Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let server = runtime.block_on(gait_auth::testing::StubServer::new());
        server.respond_after(
            "/token",
            Duration::from_millis(600),
            200,
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
        );
        let endpoints = gait_auth::signin::Endpoints {
            authorize: format!("{}/authorize", server.base_url()),
            token: format!("{}/token", server.base_url()),
            revoke: format!("{}/revoke", server.base_url()),
        };
        let gate = Arc::new(gait_auth::refresh_gate::RefreshGate::default());
        let auth = gait_auth::signin::ChatGptSignIn::for_tests(endpoints, Arc::new(|| 100))
            .with_refresh_gate(gate.clone());
        let temp = tempfile::TempDir::new().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            temp.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let auth_path = temp.path().join("auth.json");
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(2000),
            account_label: Some("test@example.com".into()),
            secret: serde_json::json!({
                "client_id": "oaiapp_test",
                "host_id": "urn:uuid:test",
                "subject": "subject",
                "tokens": {
                    "access_token": "old-access",
                    "refresh_token": "old-refresh",
                    "id_token": "old-id",
                    "scopes": ["chatgpt.tokens.use.direct"],
                    "expires_at_unix_s": 2000,
                    "earliest_refresh_at_unix_s": null
                }
            }),
        };
        gait_state::auth::write_subscription_credential_to(
            &auth_path,
            "openai-signin",
            &credential,
        )
        .unwrap();

        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let thread_runtime = runtime.clone();
        let thread_auth = auth;
        let thread_path = auth_path.clone();
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_returned = returned.clone();
        let turn = std::thread::spawn(move || {
            let store = gait_state::auth_store::FileCredentialStore::new(thread_path);
            thread_runtime.block_on(async move {
                thread_auth
                    .ensure_fresh("openai-signin", &AuthContext { store: &store })
                    .await
                    .unwrap();
            });
            thread_returned.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        map.set_turn_thread("session", turn);

        let deadline = Instant::now() + Duration::from_secs(5);
        while !server
            .requests()
            .iter()
            .any(|request| request.path == "/token")
        {
            assert!(Instant::now() < deadline, "refresh request did not arrive");
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(map.settle_guard(Duration::from_millis(50), gate));
        std::thread::sleep(Duration::from_millis(200));

        let auth_json = std::fs::read_to_string(auth_path).unwrap();
        assert!(auth_json.contains("new-refresh"));
        assert!(!auth_json.contains("old-refresh"));
        assert!(!returned.load(std::sync::atomic::Ordering::SeqCst));
        let sessions = map.0.lock().unwrap();
        let entry = sessions.get("session").unwrap();
        assert!(entry.join.as_ref().is_some_and(|join| !join.is_finished()));
        assert!(!entry.cancel.is_cancelled());
    }

    #[test]
    fn the_hold_guard_holds_a_refresh_in_flight_without_waiting() {
        use gait_auth::{AuthContext, AuthMethod};

        let runtime = std::sync::Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let server = runtime.block_on(gait_auth::testing::StubServer::new());
        server.respond_after(
            "/token",
            Duration::from_millis(600),
            200,
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600}"#,
        );
        let endpoints = gait_auth::signin::Endpoints {
            authorize: format!("{}/authorize", server.base_url()),
            token: format!("{}/token", server.base_url()),
            revoke: format!("{}/revoke", server.base_url()),
        };
        let gate = Arc::new(gait_auth::refresh_gate::RefreshGate::default());
        let auth = gait_auth::signin::ChatGptSignIn::for_tests(endpoints, Arc::new(|| 100))
            .with_refresh_gate(gate.clone());
        let temp = tempfile::TempDir::new().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            temp.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let auth_path = temp.path().join("auth.json");
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(2000),
            account_label: Some("test@example.com".into()),
            secret: serde_json::json!({
                "client_id": "oaiapp_test",
                "host_id": "urn:uuid:test",
                "subject": "subject",
                "tokens": {
                    "access_token": "old-access",
                    "refresh_token": "old-refresh",
                    "id_token": "old-id",
                    "scopes": ["chatgpt.tokens.use.direct"],
                    "expires_at_unix_s": 2000,
                    "earliest_refresh_at_unix_s": null
                }
            }),
        };
        gait_state::auth::write_subscription_credential_to(
            &auth_path,
            "openai-signin",
            &credential,
        )
        .unwrap();

        let thread_runtime = runtime.clone();
        let thread_path = auth_path.clone();
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_returned = returned.clone();
        std::thread::spawn(move || {
            let store = gait_state::auth_store::FileCredentialStore::new(thread_path);
            thread_runtime.block_on(async move {
                auth.ensure_fresh("openai-signin", &AuthContext { store: &store })
                    .await
                    .unwrap();
            });
            thread_returned.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !server
            .requests()
            .iter()
            .any(|request| request.path == "/token")
        {
            assert!(Instant::now() < deadline, "refresh request did not arrive");
            std::thread::sleep(Duration::from_millis(10));
        }

        let map = SessionMap::new();
        let started = Instant::now();
        drop(map.hold_refreshes_guard(gate.clone()));
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "holding the refresh waited for the token request"
        );
        assert!(gate.is_holding());
        let auth_json = std::fs::read_to_string(&auth_path).unwrap();
        assert!(auth_json.contains("old-refresh"));
        assert!(!auth_json.contains("new-refresh"));

        gate.wait_drained();
        let auth_json = std::fs::read_to_string(&auth_path).unwrap();
        assert!(auth_json.contains("new-refresh"));
        assert!(!auth_json.contains("old-refresh"));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!returned.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_settle_without_a_refresh_leaves_live_turns_alone() {
        let map = SessionMap::new();
        map.insert(PathBuf::from("/g"), "session".into(), PathBuf::from("/g"));
        let (release, blocked) = mpsc::channel();
        let turn = std::thread::spawn(move || {
            blocked.recv().unwrap();
        });
        map.set_turn_thread("session", turn);
        let started = Instant::now();
        drop(map.settle_guard(
            Duration::from_millis(50),
            Arc::new(gait_auth::refresh_gate::RefreshGate::default()),
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
        let sessions = map.0.lock().unwrap();
        let join = sessions.get("session").unwrap().join.as_ref().unwrap();
        assert!(!join.is_finished());
        drop(sessions);
        release.send(()).unwrap();
        map.drain();
    }
}

//! Shared "notify parent completion" helper.
//!
//! Used for detached commands and for subagents.
//! On an idle parent, records a `*_update` event into the parent's `log.jsonl`,
//! commits, and asks the caller to spawn a `gait run` that wakes the parent. If the parent
//! is busy (a turn holds the session lock), the call is a no-op for the wake —
//! Part 2's per-step poll will surface the completion. Safe to call
//! speculatively: if a `*_update` for this completion is already present,
//! the call returns `AlreadySurfaced` without writing or waking.
//!
//! Concurrency contract: ONE-SHOT lock acquire (no retry). We hold the lock
//! for the duration of the append+commit, then drop it before spawning the
//! wake — the wake re-acquires. The append+commit path uses `wire::append`
//! directly (NOT `SessionLog::open`, which would re-acquire and deadlock).
//! This mirrors the "already hold the lock" pattern in `harness.rs:118-128`.

use std::path::{Path, PathBuf};

use crate::git::{build_trace_message, TraceTrailers};
use crate::proto::gait::log::v1 as pb;
use crate::proto::gait::log::v1::event::Body;
use crate::session::process_machine::State;
use crate::session::processes::{self, NotifiedOutcome};

/// Pure-data wake intent returned by [`notify_parent`] on the `Woke` path.
/// The state layer builds this; the *engine* caller turns it into a
/// `WakeLaunch` + process spawn. Carrying intent rather than spawning here
/// keeps `session/` free of the engine `launch` module — the
/// state→engine dependency inversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeRequest {
    pub gait_dir: PathBuf,
    pub parent_session: String,
}

/// A completion event to surface to a parent session.
///
/// `idempotency_key` is the producer-supplied stable identity of the specific
/// completion being reported (a process *run*, or an agent's state *at a given
/// log-tail event*) — NOT derived from payload field values. Two completions
/// with identical `payload` content but different `idempotency_key`s are
/// genuinely distinct events (e.g. two separate runs of a same-named process)
/// and must never be deduped against each other; see `matches()` below.
#[derive(Debug, Clone)]
pub struct Completion {
    /// Matches what `events::agent_update`/`events::process_update` already
    /// return — no extraction/wrapping needed.
    pub payload: crate::proto::gait::log::v1::event::Body,
    pub idempotency_key: String,
}

/// Why a notice was not sent. None of these says anything about the parent, so
/// the delivery can be tried again.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.state.notify")]
pub enum NotifyError {
    #[error("no agent identity configured")]
    #[coded(code = "no_identity", class = Logical)]
    NoIdentity,
    #[error("load the identity: {0:#}")]
    #[coded(code = "identity_load_failed", class = Infrastructure)]
    LoadIdentity(#[source] anyhow::Error),
    #[error("read the process registry: {0}")]
    #[coded(code = "registry_read_failed", class = Infrastructure)]
    ReadRegistry(#[source] std::io::Error),
    #[error("no process {id} in the registry")]
    #[coded(code = "unknown_process", class = Logical)]
    UnknownProcess { id: String },
    #[error("process {id} has not ended")]
    #[coded(code = "process_not_ended", class = Logical)]
    NotEnded { id: String },
    #[error("record the notice for {id}: {source}")]
    #[coded(code = "notice_record_failed", class = Infrastructure)]
    RecordNotice {
        id: String,
        #[source]
        source: std::io::Error,
    },
    #[error("lock the parent session: {0}")]
    #[coded(code = "parent_lock_failed", class = Infrastructure)]
    LockParent(#[source] anyhow::Error),
    #[error("create {}: {source}", path.display())]
    #[coded(code = "session_dir_failed", class = Infrastructure)]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("read {}: {source}", path.display())]
    #[coded(code = "parent_log_read_failed", class = Infrastructure)]
    ReadLog {
        path: PathBuf,
        #[source]
        source: anyhow::Error,
    },
    #[error("append to {}: {source}", path.display())]
    #[coded(code = "parent_log_append_failed", class = Infrastructure)]
    Append {
        path: PathBuf,
        #[source]
        source: anyhow::Error,
    },
}

/// The outcome of `notify_parent`. Tells the caller what actually happened
/// so it can decide whether to log a warning (e.g. busy parent) or proceed.
#[derive(Debug)]
pub enum NotifyOutcome {
    /// Idle parent → event written + commit done; the caller should spawn the
    /// wake using the carried [`WakeRequest`] (the engine builds the
    /// `WakeLaunch` from it).
    Woke(WakeRequest),
    /// A turn holds the session lock; do nothing (Part 2's poll will surface).
    ParentBusy,
    /// The parent session is not there (unrecoverable: skip).
    NoParent,
    /// Nothing was written, for a reason that says nothing about the parent:
    /// no identity to sign with, an I/O error, a failed append. Try again.
    Failed(NotifyError),
    /// The completion has already been surfaced for this parent (dedup hit);
    /// no write, no wake — caller may treat as success.
    AlreadySurfaced,
}

impl Completion {
    /// Build the proto event body for this completion.
    pub fn body(&self) -> Body {
        self.payload.clone()
    }

    /// True if `ev` is a `*_update` event for this completion, compared by
    /// `idempotency_key` alone — NOT by payload field values (that was the
    /// bug: a legitimately-repeated status report with identical field
    /// values but a distinct idempotency_key must NOT be deduped away). Used
    /// for the speculative dedup check: after we acquire the lock we scan the
    /// parent log for a matching event and return `AlreadySurfaced` instead
    /// of writing + waking a second time.
    fn matches(&self, ev: &crate::proto::gait::log::v1::Event) -> bool {
        use crate::proto::gait::log::v1::payload;
        match crate::proto::event_kind(ev) {
            Some(payload::Kind::AgentUpdate(au)) => au.idempotency_key == self.idempotency_key,
            Some(payload::Kind::ProcessUpdate(du)) => du.idempotency_key == self.idempotency_key,
            _ => false,
        }
    }
}

/// Idle parent → write the completion event + commit, then spawn a wake turn.
/// Busy parent (lock held) → do nothing (the live turn polls — Part 2).
/// If a `*_update` for this completion is already in the parent log, return
/// `AlreadySurfaced` without writing or waking (safe to call speculatively).
pub fn notify_parent(
    gait_dir: &Path,
    repos: &crate::git::Repos,
    parent_session: &str,
    c: &Completion,
    ctx: Option<&gait_identity::IdentityContext>,
    now: &dyn Fn() -> i64,
) -> NotifyOutcome {
    let Some(ctx) = ctx else {
        return NotifyOutcome::Failed(NotifyError::NoIdentity);
    };
    notify(gait_dir, repos, parent_session, c, Some((ctx, now)))
}

/// The completion for the ended run `rec`.
pub fn process_completion(rec: &pb::ProcessStart, exit_code: i32) -> Completion {
    let idempotency_key = processes::process_id(&rec.name, rec.started_at);
    Completion {
        payload: crate::proto::events::with_process_trace(
            crate::proto::events::process_update(
                rec.name.clone(),
                exit_code,
                processes::classify_exit(exit_code),
                rec.log_path.clone(),
                idempotency_key.clone(),
            ),
            rec,
        ),
        idempotency_key,
    }
}

/// Send the notice for the ended process `id` to its parent, and record
/// `notified` once nothing more has to be sent. The notice is signed by
/// `signer`; pass `None` only when no identity is configured. The caller holds
/// the process's lock. On `Woke` the caller spawns the wake.
pub fn deliver_notice(
    gait_dir: &Path,
    repos: &crate::git::Repos,
    id: &str,
    signer: Option<(&gait_identity::IdentityContext, &dyn Fn() -> i64)>,
) -> NotifyOutcome {
    let runs = match processes::state_of(gait_dir) {
        Ok(runs) => runs,
        Err(e) => return NotifyOutcome::Failed(NotifyError::ReadRegistry(e)),
    };
    let Some((rec, state, exit)) = runs
        .into_iter()
        .rev()
        .find(|run| processes::process_id(&run.0.name, run.0.started_at) == id)
    else {
        return NotifyOutcome::Failed(NotifyError::UnknownProcess { id: id.to_owned() });
    };
    let exit = match (state, exit) {
        (State::Closed(_), _) => return NotifyOutcome::AlreadySurfaced,
        (State::Ended(_), Some(exit)) => exit,
        _ => return NotifyOutcome::Failed(NotifyError::NotEnded { id: id.to_owned() }),
    };
    let outcome = if rec.session.is_empty() {
        NotifyOutcome::NoParent
    } else {
        let completion = process_completion(&rec, exit);
        notify(gait_dir, repos, &rec.session, &completion, signer)
    };
    let noted = match outcome {
        NotifyOutcome::Woke(_) | NotifyOutcome::AlreadySurfaced => NotifiedOutcome::Sent,
        NotifyOutcome::NoParent => NotifiedOutcome::NoParent,
        NotifyOutcome::ParentBusy | NotifyOutcome::Failed(_) => return outcome,
    };
    if let Err(source) = processes::append_notified(gait_dir, id, noted) {
        let why = NotifyError::RecordNotice {
            id: id.to_owned(),
            source,
        };
        // The notice is written, so the wake must still happen; the next
        // delivery finds it in the log and records it.
        if !matches!(outcome, NotifyOutcome::Woke(_)) {
            return NotifyOutcome::Failed(why);
        }
        crate::err_line!("[gait] deliver_notice: {why}");
    }
    outcome
}

/// Append the completion to the idle parent's log, signed by `signer`. With no
/// signer the event has no provenance and the receiver shows it as unverified.
pub(crate) fn notify(
    gait_dir: &Path,
    repos: &crate::git::Repos,
    parent_session: &str,
    c: &Completion,
    signer: Option<(&gait_identity::IdentityContext, &dyn Fn() -> i64)>,
) -> NotifyOutcome {
    let target_dir = crate::session::live::worktree_dir(gait_dir, parent_session);
    if !target_dir.exists() {
        return NotifyOutcome::NoParent;
    }
    let tx_path = crate::session::live::log_path(gait_dir, parent_session);
    let surfaced = || {
        crate::proto::wire::read_events(&tx_path)
            .map(|events| events.iter().any(|ev| c.matches(ev)))
    };
    // One-shot lock acquire — the lock IS the "is a turn running?" check.
    let lock = match crate::session::SessionLock::acquire(&target_dir) {
        Ok(l) => l,
        Err(e) if e.is::<crate::session::lock::AlreadyRunning>() => {
            // The running turn may have recorded it already. A read that
            // races its writer fails and counts as not yet.
            return match surfaced() {
                Ok(true) => NotifyOutcome::AlreadySurfaced,
                _ => NotifyOutcome::ParentBusy,
            };
        }
        Err(e) => {
            return match e.downcast_ref::<std::io::Error>() {
                Some(io) if io.kind() == std::io::ErrorKind::NotFound => NotifyOutcome::NoParent,
                _ => NotifyOutcome::Failed(NotifyError::LockParent(e)),
            }
        }
    };
    // Dedup: if the parent's log already has a matching *_update for this
    // completion, drop the lock and report it. Lets the caller be sure
    // notify_parent is safe to call speculatively (Part 2's post-drop scan
    // and final-drain coexist).
    // Unlike the old flat log.jsonl (a sibling of the always-present worktree
    // root), the nested sessions/<id>/ directory may not exist yet — wire::append
    // opens the file directly with no create_dir_all of its own (see
    // gait-proto's write_to_transcript). Ensure it exists before appending.
    if let Some(parent) = tx_path.parent() {
        if let Err(source) = std::fs::create_dir_all(parent) {
            return NotifyOutcome::Failed(NotifyError::CreateDir {
                path: parent.to_path_buf(),
                source,
            });
        }
    }
    match surfaced() {
        Ok(true) => return NotifyOutcome::AlreadySurfaced,
        Ok(false) => {}
        Err(source) => {
            return NotifyOutcome::Failed(NotifyError::ReadLog {
                path: tx_path,
                source,
            })
        }
    }
    // Append the *_update event + commit. We hold the lock, so writing
    // directly via `wire::append` is the legal path (NOT SessionLog::open,
    // which would re-acquire and deadlock). Mirrors harness.rs:118-128.
    let appended = match signer {
        Some((ctx, now)) => crate::proto::wire::append_with_signed(
            &tx_path,
            c.body(),
            crate::proto::envelope::EventScope::Session,
            |ev| gait_identity::sign_direct_event(ctx, ev, parent_session, 60, now),
        )
        .map(|_| ()),
        None => crate::proto::wire::append(&tx_path, c.body()).map(|_| ()),
    };
    if let Err(source) = appended {
        return NotifyOutcome::Failed(NotifyError::Append {
            path: tx_path,
            source,
        });
    }
    let (subagent_session, status) = {
        use crate::proto::gait::log::v1::{event, payload, AgentStatus};
        match &c.payload {
            event::Body::Payload(p) => match &p.kind {
                Some(payload::Kind::AgentUpdate(au)) => {
                    let status_str = AgentStatus::try_from(au.status)
                        .map(|s| match s {
                            AgentStatus::Done => "done",
                            AgentStatus::Clarify => "clarify",
                            AgentStatus::Inform => "inform",
                            AgentStatus::Unspecified => "unspecified",
                        })
                        .unwrap_or("unspecified");
                    (Some(au.session_id.clone()), Some(status_str.to_string()))
                }
                _ => (None, None),
            },
            _ => (None, None),
        }
    };
    if let Err(e) = repos.traces.commit_session(
        gait_dir,
        parent_session,
        &build_trace_message(
            &format!("session({}): completion", parent_session),
            &TraceTrailers {
                phase: "completion".to_string(),
                subagent_session,
                status,
                ..Default::default()
            },
        ),
    ) {
        crate::err_line!("[gait] notify_parent: commit_session failed: {e}");
    }
    drop(lock); // release before the wake re-acquires (the caller spawns it)
    NotifyOutcome::Woke(WakeRequest {
        gait_dir: gait_dir.to_path_buf(),
        parent_session: parent_session.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use identity_keyfile::testkit::TempIdentityDir;
    use tempfile::TempDir;

    /// A real agent identity in its own directory, separate from the gait dir.
    /// The returned fixture must stay alive for as long as the context is used.
    fn identity_fixture() -> (TempIdentityDir, gait_identity::IdentityContext) {
        let now = wall_clock();
        let agent = TempIdentityDir::new(now, 3_600);
        let ctx = gait_identity::IdentityContext::new(agent.path()).unwrap();
        (agent, ctx)
    }

    fn wall_clock() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    #[test]
    fn notify_error_codes_are_unique() {
        coded_error::check_codes("gait.state.notify.", &[NotifyError::ALL_CODES]).unwrap();
    }

    #[test]
    fn completion_carries_idempotency_key_not_derived_from_payload_values() {
        let c1 = Completion {
            payload: crate::proto::events::process_update(
                "build".into(),
                0,
                "done",
                "/l".into(),
                "build@12345".into(),
            ),
            idempotency_key: "build@12345".into(),
        };
        let c2 = Completion {
            idempotency_key: "build@67890".into(), // same name, different started_at — a genuinely
            // distinct run of the same-named process
            ..c1.clone()
        };
        assert_ne!(
            c1.idempotency_key, c2.idempotency_key,
            "distinct runs must not share a key even with identical payload values"
        );
    }

    fn init_parent(gait_dir: &std::path::Path, id: &str) {
        let dir = crate::session::live::worktree_dir(gait_dir, id);
        std::fs::create_dir_all(&dir).unwrap();
    }

    /// Verifier for the agent in `ctx`, checking a signature made for `session`.
    fn verify_as(
        ctx: &gait_identity::IdentityContext,
        ev: &crate::proto::gait::log::v1::Event,
        session: &str,
    ) -> Option<identity_crypto::PrincipalId> {
        let verifier = gait_identity::DirectVerifier::from_context(ctx).unwrap();
        gait_identity::ProvenanceVerifier::verify_direct(&verifier, ev, session)
    }

    #[test]
    fn notify_parent_signs_the_appended_event() {
        let dir = TempDir::new().unwrap();
        let gait_dir = dir.path();
        init_parent(gait_dir, "parent1");
        let (_agent, ctx) = identity_fixture();

        let c = Completion {
            payload: crate::proto::events::agent_update(
                "child1".to_string(),
                "done",
                "did the thing".to_string(),
                None,
                "child1-evt1".to_string(),
            ),
            idempotency_key: "child1-evt1".to_string(),
        };
        let repos = crate::git::Repos::production();
        let outcome = notify_parent(gait_dir, &repos, "parent1", &c, Some(&ctx), &wall_clock);
        assert!(matches!(outcome, NotifyOutcome::Woke(_)));

        let tx_path = crate::session::live::log_path(gait_dir, "parent1");
        let events = crate::proto::wire::read_events(&tx_path).unwrap();
        let appended = events.last().unwrap();
        assert_eq!(
            verify_as(&ctx, appended, "parent1"),
            Some(ctx.agent_id().clone()),
            "the appended completion must verify as this agent for the parent session"
        );
    }

    #[test]
    fn a_notice_without_a_signer_has_no_provenance_and_wakes() {
        let dir = TempDir::new().unwrap();
        let gait_dir = dir.path();
        init_parent(gait_dir, "parent-unsigned");

        let c = Completion {
            payload: crate::proto::events::process_update(
                "svc".to_string(),
                0,
                "done",
                "/tmp/svc.log".to_string(),
                "svc@1".to_string(),
            ),
            idempotency_key: "svc@1".to_string(),
        };
        let repos = crate::git::Repos::production();
        let outcome = notify(gait_dir, &repos, "parent-unsigned", &c, None);
        assert!(matches!(outcome, NotifyOutcome::Woke(_)), "got {outcome:?}");

        let tx_path = crate::session::live::log_path(gait_dir, "parent-unsigned");
        let events = crate::proto::wire::read_events(&tx_path).unwrap();
        assert!(events.last().unwrap().provenance.is_empty());
    }

    #[test]
    fn notify_parent_signs_with_audience_of_the_parent_session() {
        let dir = TempDir::new().unwrap();
        let gait_dir = dir.path();
        init_parent(gait_dir, "parent-aud");
        let (_agent, ctx) = identity_fixture();

        let c = agent_completion("child-aud", "done", "audience check");
        let repos = crate::git::Repos::production();
        let outcome = notify_parent(gait_dir, &repos, "parent-aud", &c, Some(&ctx), &wall_clock);
        assert!(matches!(outcome, NotifyOutcome::Woke(_)), "got {outcome:?}");

        let tx_path = crate::session::live::log_path(gait_dir, "parent-aud");
        let events = crate::proto::wire::read_events(&tx_path).unwrap();
        let appended = events.last().unwrap();
        assert_eq!(
            verify_as(&ctx, appended, "parent-aud"),
            Some(ctx.agent_id().clone()),
            "the signature must be bound to the parent session"
        );
        assert_eq!(
            verify_as(&ctx, appended, "some-other-session"),
            None,
            "a completion signed for one parent must not verify for another session"
        );
    }

    #[test]
    fn notify_parent_fails_without_an_identity() {
        let dir = TempDir::new().unwrap();
        let gait_dir = dir.path();
        init_parent(gait_dir, "parent-noid");

        let c = agent_completion("child-noid", "done", "no identity");
        let repos = crate::git::Repos::production();
        let outcome = notify_parent(gait_dir, &repos, "parent-noid", &c, None, &wall_clock);
        assert!(
            matches!(outcome, NotifyOutcome::Failed(_)),
            "without an agent identity the completion must fail hard, got {outcome:?}"
        );

        let tx_path = crate::session::live::log_path(gait_dir, "parent-noid");
        let appended = if tx_path.exists() {
            crate::proto::wire::read_events(&tx_path).unwrap()
        } else {
            Vec::new()
        };
        assert!(
            appended.is_empty(),
            "nothing may be appended to the parent log without a signing identity"
        );
    }

    fn fixture_completion(name: &str, exit_code: i32, status: &str, log_path: &str) -> Completion {
        Completion {
            payload: crate::proto::events::process_update(
                name.to_string(),
                exit_code,
                status,
                log_path.to_string(),
                format!("{name}@1"),
            ),
            idempotency_key: format!("{name}@1"),
        }
    }

    fn agent_completion(from: &str, status: &str, summary: &str) -> Completion {
        Completion {
            payload: crate::proto::events::agent_update(
                from.to_string(),
                status,
                summary.to_string(),
                None,
                format!("{from}-evt1"),
            ),
            idempotency_key: format!("{from}-evt1"),
        }
    }

    #[test]
    fn idle_parent_gets_event_and_wake() {
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        init_parent(gd.path(), "sparent");
        let repos = crate::git::Repos::production();
        let c = fixture_completion("build", 0, "done", "/tmp/build.log");
        let outcome = notify_parent(gd.path(), &repos, "sparent", &c, Some(&ctx), &wall_clock);
        assert!(
            matches!(outcome, NotifyOutcome::Woke(_)),
            "expected Woke, got {outcome:?}"
        );
        let log =
            std::fs::read_to_string(crate::session::live::log_path(gd.path(), "sparent")).unwrap();
        assert!(
            log.contains("\"processUpdate\""),
            "expected processUpdate in log, got: {log}"
        );
    }

    #[test]
    fn busy_parent_is_left_alone() {
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        init_parent(gd.path(), "sbusy");
        // Hold the lock to simulate a live turn.
        let _held = crate::session::SessionLock::acquire(&crate::session::live::worktree_dir(
            gd.path(),
            "sbusy",
        ))
        .unwrap();
        let repos = crate::git::Repos::production();
        let c = fixture_completion("x", 0, "done", "/tmp/x.log");
        let outcome = notify_parent(gd.path(), &repos, "sbusy", &c, Some(&ctx), &wall_clock);
        assert!(
            matches!(outcome, NotifyOutcome::ParentBusy),
            "expected ParentBusy, got {outcome:?}"
        );
    }

    #[test]
    fn missing_parent_returns_no_parent() {
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        let repos = crate::git::Repos::production();
        let c = fixture_completion("x", 0, "done", "/tmp/x.log");
        let outcome = notify_parent(
            gd.path(),
            &repos,
            "does_not_exist",
            &c,
            Some(&ctx),
            &wall_clock,
        );
        assert!(
            matches!(outcome, NotifyOutcome::NoParent),
            "expected NoParent, got {outcome:?}"
        );
    }

    #[test]
    fn second_notify_for_same_completion_returns_already_surfaced() {
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        init_parent(gd.path(), "sdup");
        let repos = crate::git::Repos::production();
        let c = fixture_completion("build", 0, "done", "/tmp/build.log");
        let first = notify_parent(gd.path(), &repos, "sdup", &c, Some(&ctx), &wall_clock);
        assert!(matches!(first, NotifyOutcome::Woke(_)), "got {first:?}");
        // Second call for the same completion must dedup, not double-write/wake.
        let second = notify_parent(gd.path(), &repos, "sdup", &c, Some(&ctx), &wall_clock);
        assert!(
            matches!(second, NotifyOutcome::AlreadySurfaced),
            "expected AlreadySurfaced, got {second:?}"
        );
        let log =
            std::fs::read_to_string(crate::session::live::log_path(gd.path(), "sdup")).unwrap();
        // Exactly one event line: the dedup hit must not append a duplicate.
        let event_lines = log.lines().filter(|l| l.contains("processUpdate")).count();
        assert_eq!(event_lines, 1, "expected 1 event line, got: {log}");
    }

    #[test]
    fn agent_completion_commit_has_subagent_session_and_status_trailers() {
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        crate::git::Repos::production()
            .traces
            .init_workspace(gd.path())
            .unwrap();
        crate::git::Repos::production()
            .traces
            .create_session_worktree(gd.path(), "sparent2")
            .unwrap();
        let repos = crate::git::Repos::production();
        let c = agent_completion("schild99", "done", "finished the task");
        let outcome = notify_parent(gd.path(), &repos, "sparent2", &c, Some(&ctx), &wall_clock);
        assert!(matches!(outcome, NotifyOutcome::Woke(_)), "got {outcome:?}");

        let parent_dir = crate::session::live::worktree_dir(gd.path(), "sparent2");
        let repo = git2::Repository::open(&parent_dir).unwrap();
        let msg = repo
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .message()
            .unwrap()
            .to_string();
        assert!(msg.contains("Phase: completion"), "got: {msg}");
        assert!(msg.contains("Subagent-Session: schild99"), "got: {msg}");
        assert!(msg.contains("Status: done"), "got: {msg}");
    }

    #[test]
    fn process_completion_commit_has_no_subagent_session_trailer() {
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        crate::git::Repos::production()
            .traces
            .init_workspace(gd.path())
            .unwrap();
        crate::git::Repos::production()
            .traces
            .create_session_worktree(gd.path(), "sparent3")
            .unwrap();
        let repos = crate::git::Repos::production();
        let c = fixture_completion("build", 0, "done", "/tmp/build.log");
        let outcome = notify_parent(gd.path(), &repos, "sparent3", &c, Some(&ctx), &wall_clock);
        assert!(matches!(outcome, NotifyOutcome::Woke(_)), "got {outcome:?}");

        let parent_dir = crate::session::live::worktree_dir(gd.path(), "sparent3");
        let repo = git2::Repository::open(&parent_dir).unwrap();
        let msg = repo
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .message()
            .unwrap()
            .to_string();
        assert!(msg.contains("Phase: completion"), "got: {msg}");
        assert!(
            !msg.contains("Subagent-Session:"),
            "process completion must not carry a subagent-session trailer, got: {msg}"
        );
    }

    #[test]
    fn a_busy_parent_that_already_has_the_notice_is_surfaced() {
        let gd = TempDir::new().unwrap();
        init_parent(gd.path(), "sseen");
        let repos = crate::git::Repos::production();
        let c = fixture_completion("x", 0, "done", "/tmp/x.log");
        let first = notify(gd.path(), &repos, "sseen", &c, None);
        assert!(matches!(first, NotifyOutcome::Woke(_)), "got {first:?}");
        let _held = crate::session::SessionLock::acquire(&crate::session::live::worktree_dir(
            gd.path(),
            "sseen",
        ))
        .unwrap();
        let second = notify(gd.path(), &repos, "sseen", &c, None);
        assert!(
            matches!(second, NotifyOutcome::AlreadySurfaced),
            "got {second:?}"
        );
    }

    #[test]
    fn a_parent_log_that_cannot_be_read_is_a_failure_not_a_missing_parent() {
        let gd = TempDir::new().unwrap();
        init_parent(gd.path(), "sbad");
        std::fs::create_dir_all(crate::session::live::log_path(gd.path(), "sbad")).unwrap();
        let repos = crate::git::Repos::production();
        let c = fixture_completion("x", 0, "done", "/tmp/x.log");
        let outcome = notify(gd.path(), &repos, "sbad", &c, None);
        assert!(
            matches!(outcome, NotifyOutcome::Failed(_)),
            "got {outcome:?}"
        );
    }

    #[test]
    fn a_delivered_notice_is_signed_and_marked_once() {
        use crate::session::processes;
        let gd = TempDir::new().unwrap();
        let (_agent, ctx) = identity_fixture();
        init_parent(gd.path(), "sdel");
        let rec = crate::proto::gait::log::v1::ProcessStart {
            name: "build".into(),
            started_at: 7,
            session: "sdel".into(),
            log_path: "/l/output.log".into(),
            ..Default::default()
        };
        processes::append_start(gd.path(), &rec).unwrap();
        let repos = crate::git::Repos::production();
        let signer: Option<(&gait_identity::IdentityContext, &dyn Fn() -> i64)> =
            Some((&ctx, &wall_clock));

        let early = deliver_notice(gd.path(), &repos, "build@7", signer);
        assert!(matches!(early, NotifyOutcome::Failed(_)), "got {early:?}");

        processes::append_stop_if_open(gd.path(), "build", 7, 0).unwrap();
        let sent = deliver_notice(gd.path(), &repos, "build@7", signer);
        assert!(matches!(sent, NotifyOutcome::Woke(_)), "got {sent:?}");
        let again = deliver_notice(gd.path(), &repos, "build@7", signer);
        assert!(
            matches!(again, NotifyOutcome::AlreadySurfaced),
            "got {again:?}"
        );

        let events =
            crate::proto::wire::read_events(&crate::session::live::log_path(gd.path(), "sdel"))
                .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            verify_as(&ctx, &events[0], "sdel"),
            Some(ctx.agent_id().clone())
        );
        let raw = std::fs::read_to_string(gd.path().join("processes.jsonl")).unwrap();
        assert_eq!(raw.matches("notified").count(), 1, "{raw}");
    }

    #[test]
    fn the_notice_of_an_unknown_exit_says_so() {
        let rec = crate::proto::gait::log::v1::ProcessStart {
            name: "old".into(),
            ..Default::default()
        };
        let body = process_completion(&rec, crate::session::processes::EXIT_UNKNOWN).body();
        let events = [crate::proto::envelope::mint(
            body,
            None,
            crate::proto::envelope::EventScope::Session,
        )];
        let messages = crate::session::retrace::messages(&events).unwrap();
        assert!(
            format!("{messages:?}").contains("ended, exit unknown"),
            "{messages:?}"
        );
    }
}

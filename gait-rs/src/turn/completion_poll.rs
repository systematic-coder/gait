//! Per-step completion poll for the in-flight turn.
//!
//! The turn loop calls into this module at the top of each step, just before
//! building the next LLM request. The job is narrow:
//!
//! * Compute which process completions and child-agent completions are ready to
//!   surface to the parent right now.
//! * Filter out completions that are already represented by a `*_update`
//!   event in the parent log (the dedup ledger).
//! * Hand the canonical `Completion` values back to the loop, which records the
//!   event via `emitter.record(c.body())`. No `messages.push(...)` — the
//!   LLM's request is rebuilt from `coalesce(retrace(log))`, so writing the
//!   event is the only injection that matters.
//!
//! The helper is split out of the turn loop so the impure log/registry reads
//! stay behind pure-ish functions in this module, which keeps the loop body
//! flat and makes the dedup scan unit-testable.

use std::collections::HashSet;
use std::path::Path;

use crate::proto::event_kind;
use crate::proto::gait::log::v1::payload;
use crate::proto::gait::log::v1::Event;
use crate::session::completion::{process_completion, Completion};
use crate::session::process_machine::State;

/// Idempotency keys (see `Completion`, `gait-state::session::completion`) for
/// processes that already have a `ProcessUpdate` event in this session's log.
///
/// Used as the dedup ledger: the per-step poll reads this set and a completion
/// whose idempotency_key is in the set has already been surfaced in a prior
/// step or by the producer's `notify_parent` call, so it must NOT be
/// re-injected. Renamed from `surfaced_process_names` — the old name implied
/// (and the old implementation enforced) that a process's NAME alone was
/// sufficient identity, which is wrong: two separate runs of a same-named
/// process are two distinct completions, not duplicates of each other.
pub fn surfaced_process_idempotency_keys(events: &[Event]) -> HashSet<String> {
    let mut out = HashSet::new();
    for ev in events {
        if let Some(payload::Kind::ProcessUpdate(du)) = event_kind(ev) {
            out.insert(du.idempotency_key.clone());
        }
    }
    out
}

/// The completions of the processes `session_id` owns that are recorded as
/// ended, not yet noticed, and not in `already`.
///
/// Only a `stop` line says that a command ended; whoever holds its lock writes
/// it.
pub fn pending_process_completions(
    gait_dir: &Path,
    session_id: &str,
    already: &HashSet<String>,
) -> Vec<Completion> {
    let runs = match crate::session::processes::state_of(gait_dir) {
        Ok(runs) => runs,
        Err(e) => {
            crate::err_line!("[gait] poll: read the process registry: {e}");
            return Vec::new();
        }
    };
    runs.into_iter()
        .filter(|(rec, _, _)| rec.session == session_id)
        .filter(|(rec, _, _)| crate::session::supervise_dir::is_supervised(gait_dir, rec))
        .filter_map(|run| match run {
            (rec, State::Ended(_), Some(exit)) => Some(process_completion(&rec, exit)),
            _ => None,
        })
        .filter(|c| !already.contains(&c.idempotency_key))
        .collect()
}

/// Idempotency keys (see `Completion`) for child agents that already have an
/// `AgentUpdate` event in this session's log.
///
/// Symmetric to `surfaced_process_idempotency_keys`: the per-step poll reads
/// this set and a completion whose idempotency_key is in the set has already
/// been surfaced, so it must NOT be re-injected. Renamed from
/// `surfaced_agent_ids` for the same reason as the process version — child
/// `session_id` alone is not stable identity.
pub fn surfaced_agent_idempotency_keys(events: &[Event]) -> HashSet<String> {
    let mut out = HashSet::new();
    for ev in events {
        if let Some(payload::Kind::AgentUpdate(au)) = event_kind(ev) {
            out.insert(au.idempotency_key.clone());
        }
    }
    out
}

/// Child sessions of `session_id` that have finished AND are not yet surfaced.
///
/// "Finished" = the child's session lock is absent or stale (dead PID). The
/// summary comes from the child's last `AssistantText` event.
pub fn pending_agent_completions(
    gait_dir: &Path,
    session_id: &str,
    already: &HashSet<String>,
) -> Vec<Completion> {
    let mut out = Vec::new();
    for child in crate::session::children_of(gait_dir, session_id) {
        // "Already surfaced" = the completion's idempotency_key (the child's
        // own log-tail event id at detection time) is in the ledger set
        // returned by `surfaced_agent_idempotency_keys`.
        if already.contains(&child.last_event_id) {
            continue;
        }
        if child.is_done {
            let idempotency_key = child.last_event_id.clone();
            out.push(Completion {
                payload: crate::proto::events::agent_update(
                    child.id.clone(),
                    "done",
                    child.summary.unwrap_or_default(),
                    None,
                    idempotency_key.clone(),
                ),
                idempotency_key,
            });
        }
    }
    out
}

// =============================================================================
// tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::envelope::mint;

    /// Wrap a `Body` in a fresh `Event` (seq is irrelevant for these scans).
    fn ev(body: crate::proto::gait::log::v1::event::Body) -> Event {
        mint(
            body,
            None,
            crate::proto::envelope::EventScope::Step {
                run: 0,
                turn: 0,
                step: 0,
            },
        )
    }

    /// Extract the payload kind out of a `Completion` for test assertions.
    fn completion_kind(c: &Completion) -> payload::Kind {
        match &c.payload {
            crate::proto::gait::log::v1::event::Body::Payload(p) => p
                .kind
                .clone()
                .expect("Completion payload must carry a kind"),
            _ => panic!("Completion payload must be a Payload body"),
        }
    }

    #[test]
    fn surfaced_names_collects_process_updates() {
        let events = vec![
            ev(crate::proto::events::process_update(
                "a".into(),
                0,
                "done",
                "/l".into(),
                "a@1".into(),
            )),
            ev(crate::proto::events::process_update(
                "b".into(),
                1,
                "done",
                "/l".into(),
                "b@1".into(),
            )),
        ];
        let s = surfaced_process_idempotency_keys(&events);
        assert!(s.contains("a@1") && s.contains("b@1") && s.len() == 2);
    }

    #[test]
    fn surfaced_names_ignores_non_process_events() {
        let events = vec![
            ev(crate::proto::events::assistant_text("hi".into())),
            ev(crate::proto::events::user_text("hello".into())),
        ];
        let s = surfaced_process_idempotency_keys(&events);
        assert!(s.is_empty(), "no ProcessUpdate events → empty set");
    }

    #[test]
    fn surfaced_process_names_distinguishes_repeated_runs_by_idempotency_key() {
        // Two distinct runs of a same-named process ("build") have different
        // idempotency keys (one per started_at); the surfaced set must key
        // on the idempotency_key, NOT on the process name, so the second run
        // is not silently swallowed as a duplicate of the first.
        let events = vec![ev(crate::proto::events::process_update(
            "build".into(),
            0,
            "done",
            "/l".into(),
            "build@111".into(),
        ))];
        let surfaced = surfaced_process_idempotency_keys(&events);
        assert!(surfaced.contains("build@111"));
        assert!(
            !surfaced.contains("build@222"),
            "a different run (different started_at) must not be considered surfaced"
        );
    }
    #[test]
    fn pending_excludes_already_surfaced_and_live() {
        use crate::proto::gait::log::v1 as pb;
        use crate::session::processes;
        use crate::session::supervise_dir::{supervise_dir, LOG_FILE};
        use std::process::Command;

        let dir = tempfile::TempDir::new().unwrap();
        let gait_dir = dir.path();

        // Process "done1" explicitly stopped (owned by "S", exit code 0).
        // We need a real Start on disk so the poll can match the
        // owning-session field back.
        let start1 = pb::ProcessStart {
            name: "done1".into(),
            pid: 555_001,
            pgid: 555_001,
            started_at: 1,
            cmd: "echo done1".into(),
            cwd: "/tmp".into(),
            log_path: supervise_dir(gait_dir, "S", "done1-1")
                .join(LOG_FILE)
                .to_string_lossy()
                .into_owned(),
            session: "S".into(),
            ..Default::default()
        };
        processes::append_start(gait_dir, &start1).unwrap();
        processes::append_stop_if_open(gait_dir, "done1", 1, 0).unwrap();

        // Process "live1" alive (owned by "S"). The poll must NOT surface it.
        let mut child = unsafe {
            use std::os::unix::process::CommandExt;
            Command::new("sleep")
                .arg("999")
                .pre_exec(|| {
                    libc::setsid();
                    Ok(())
                })
                .spawn()
                .expect("spawn sleep 999")
        };
        let pid = child.id() as i32;
        let pgid = unsafe { libc::getpgid(pid) };
        assert!(pgid > 0);
        let started_at = crate::process::proc_start_time(pid).expect("proc_start_time");
        let start2 = pb::ProcessStart {
            name: "live1".into(),
            pid,
            pgid,
            started_at,
            cmd: "sleep 999".into(),
            cwd: "/tmp".into(),
            log_path: supervise_dir(gait_dir, "S", "live1-2")
                .join(LOG_FILE)
                .to_string_lossy()
                .into_owned(),
            session: "S".into(),
            ..Default::default()
        };
        processes::append_start(gait_dir, &start2).unwrap();

        // Process "other" explicitly stopped (owned by a DIFFERENT session) —
        // the poll must NOT surface it.
        let start3 = pb::ProcessStart {
            name: "other".into(),
            pid: 555_003,
            pgid: 555_003,
            started_at: 1,
            cmd: "echo other".into(),
            cwd: "/tmp".into(),
            log_path: supervise_dir(gait_dir, "T", "other-1")
                .join(LOG_FILE)
                .to_string_lossy()
                .into_owned(),
            session: "T".into(),
            ..Default::default()
        };
        processes::append_start(gait_dir, &start3).unwrap();
        processes::append_stop_if_open(gait_dir, "other", 1, 0).unwrap();

        // `already` says "done0" was surfaced previously; must not affect the
        // current surface (different name).
        let mut already = HashSet::new();
        already.insert("done0".to_string());

        let pending = pending_process_completions(gait_dir, "S", &already);

        let names: HashSet<String> = pending
            .iter()
            .map(|c| match completion_kind(c) {
                payload::Kind::ProcessUpdate(du) => du.name,
                _ => unreachable!(),
            })
            .collect();
        assert!(
            names.contains("done1"),
            "stopped+session-owned process must be surfaced: {names:?}"
        );
        assert!(
            !names.contains("live1"),
            "still-alive process must not be surfaced: {names:?}"
        );
        assert!(
            !names.contains("other"),
            "other-session process must not be surfaced: {names:?}"
        );
        assert_eq!(names.len(), 1, "exactly one pending completion: {names:?}");

        // Surface the entry: exit_code must be the recorded 0, status "done".
        for c in &pending {
            if let payload::Kind::ProcessUpdate(du) = completion_kind(c) {
                assert_eq!(du.name, "done1");
                assert_eq!(du.exit_code, 0, "done1 exit_code = 0");
                assert_eq!(
                    crate::proto::gait::log::v1::ProcessStatus::try_from(du.status).unwrap(),
                    crate::proto::gait::log::v1::ProcessStatus::Done
                );
                assert_eq!(
                    du.log_path,
                    supervise_dir(gait_dir, "S", "done1-1")
                        .join(LOG_FILE)
                        .to_string_lossy(),
                    "the recorded log"
                );
            }
        }

        // Cleanup the live child.
        let _ = child.kill();
        let _ = child.wait();
    }

    fn start_of(
        gait_dir: &Path,
        name: &str,
        started_at: u64,
    ) -> crate::proto::gait::log::v1::ProcessStart {
        use crate::session::supervise_dir::{supervise_dir, LOG_FILE};
        crate::proto::gait::log::v1::ProcessStart {
            name: name.into(),
            // Above the kernel's maximum: never alive.
            pid: i32::MAX - 1,
            pgid: i32::MAX - 1,
            started_at,
            log_path: supervise_dir(gait_dir, "S", &format!("{name}-{started_at}"))
                .join(LOG_FILE)
                .to_string_lossy()
                .into_owned(),
            session: "S".into(),
            ..Default::default()
        }
    }

    fn reported(gait_dir: &Path) -> Vec<(String, i32, String)> {
        pending_process_completions(gait_dir, "S", &HashSet::new())
            .iter()
            .map(|c| match completion_kind(c) {
                payload::Kind::ProcessUpdate(du) => (du.idempotency_key, du.exit_code, du.log_path),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    /// Only the holder of a process's lock says that it ended.
    #[test]
    fn a_command_gone_with_no_stop_line_is_not_reported() {
        let dir = tempfile::TempDir::new().unwrap();
        crate::session::processes::append_start(dir.path(), &start_of(dir.path(), "gone", 1))
            .unwrap();
        assert_eq!(reported(dir.path()), vec![]);
    }

    #[test]
    fn a_command_that_never_started_is_not_reported() {
        use crate::session::processes::{self, NotifiedOutcome};
        let dir = tempfile::TempDir::new().unwrap();
        processes::append_start(dir.path(), &start_of(dir.path(), "refused", 1)).unwrap();
        processes::append_stop_if_open(dir.path(), "refused", 1, 126).unwrap();
        processes::append_notified(dir.path(), "refused@1", NotifiedOutcome::NotStarted).unwrap();
        // The same exit code from a command that did run is reported.
        processes::append_start(dir.path(), &start_of(dir.path(), "ran", 2)).unwrap();
        processes::append_stop_if_open(dir.path(), "ran", 2, 126).unwrap();
        assert_eq!(
            reported(dir.path()),
            vec![("ran@2".into(), 126, start_of(dir.path(), "ran", 2).log_path)]
        );
    }

    #[test]
    fn every_ended_run_of_a_reused_name_is_reported_with_its_own_log() {
        use crate::session::processes;
        let dir = tempfile::TempDir::new().unwrap();
        for (started_at, code) in [(1, 0), (2, 3)] {
            processes::append_start(dir.path(), &start_of(dir.path(), "build", started_at))
                .unwrap();
            processes::append_stop_if_open(dir.path(), "build", started_at, code).unwrap();
        }
        assert_eq!(
            reported(dir.path()),
            vec![
                (
                    "build@1".into(),
                    0,
                    start_of(dir.path(), "build", 1).log_path
                ),
                (
                    "build@2".into(),
                    3,
                    start_of(dir.path(), "build", 2).log_path
                ),
            ]
        );
    }

    #[test]
    fn pending_empty_for_unknown_session() {
        let dir = tempfile::TempDir::new().unwrap();
        let already = HashSet::new();
        assert!(pending_process_completions(dir.path(), "NoSuchSession", &already).is_empty());
    }

    /// A record of an older gait, with a stop line but no supervisor, is not
    /// surfaced to its session.
    #[test]
    fn an_old_stopped_record_is_not_surfaced_to_its_session() {
        use crate::session::processes;
        let dir = tempfile::TempDir::new().unwrap();
        let mut rec = start_of(dir.path(), "old", 1);
        rec.log_path = "/tmp/old.log".into();
        processes::append_start(dir.path(), &rec).unwrap();
        processes::append_stop_if_open(dir.path(), "old", 1, 0).unwrap();
        assert!(pending_process_completions(dir.path(), "S", &HashSet::new()).is_empty());
    }

    // ── Agent completion tests ────────────────────────────────────────────────

    #[test]
    fn surfaced_agent_ids_collects_agent_updates() {
        let events = vec![ev(crate::proto::events::agent_update(
            "schild01".into(),
            "done",
            "finished fine".into(),
            None,
            "schild01-evt1".into(),
        ))];
        let s = surfaced_agent_idempotency_keys(&events);
        assert!(
            s.contains("schild01-evt1"),
            "schild01-evt1 must be in surfaced set"
        );
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn surfaced_agent_ids_ignores_non_agent_events() {
        let events = vec![
            ev(crate::proto::events::assistant_text("hi".into())),
            ev(crate::proto::events::user_text("hello".into())),
        ];
        let s = surfaced_agent_idempotency_keys(&events);
        assert!(s.is_empty(), "no AgentUpdate events → empty set");
    }

    #[test]
    fn pending_agent_excludes_already_surfaced_and_running() {
        use crate::session::log::{init_session, InitSessionOpts};

        let dir = tempfile::TempDir::new().unwrap();
        let gait_dir = dir.path();

        // Child "schild02" done (no lock file), owned by "sparent".
        let log_path = crate::session::live::log_path(gait_dir, "schild02");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        init_session(InitSessionOpts {
            log_path,
            id: "schild02".to_string(),
            model: String::new(),
            codebase_hash: String::new(),
            codebase_dirty: false,
            assigned_by: Some("sparent".to_string()),
            codebase_path: None,
            notify_done: false,
        })
        .unwrap();
        let schild02_last_event_id =
            crate::session::log::read_events(&crate::session::live::log_path(gait_dir, "schild02"))
                .unwrap()
                .last()
                .map(|e| e.id.clone())
                .unwrap_or_default();

        // Child "schild03" still running — write lock file with OWN pid so is_alive check passes.
        let child03_dir = crate::session::live::worktree_dir(gait_dir, "schild03");
        std::fs::create_dir_all(&child03_dir).unwrap();
        let log_path3 = crate::session::live::log_path(gait_dir, "schild03");
        std::fs::create_dir_all(log_path3.parent().unwrap()).unwrap();
        init_session(InitSessionOpts {
            log_path: log_path3,
            id: "schild03".to_string(),
            model: String::new(),
            codebase_hash: String::new(),
            codebase_dirty: false,
            assigned_by: Some("sparent".to_string()),
            codebase_path: None,
            notify_done: false,
        })
        .unwrap();
        // Hold the child's lock so is_done = false.
        let _lock3 = crate::session::SessionLock::acquire(&child03_dir).unwrap();

        let already = HashSet::new();
        let pending = pending_agent_completions(gait_dir, "sparent", &already);
        let ids: Vec<String> = pending
            .iter()
            .map(|c| match completion_kind(c) {
                payload::Kind::AgentUpdate(au) => au.session_id,
                _ => unreachable!(),
            })
            .collect();
        assert!(
            ids.contains(&"schild02".to_string()),
            "done child must be surfaced: {ids:?}"
        );
        assert!(
            !ids.contains(&"schild03".to_string()),
            "running child must NOT be surfaced: {ids:?}"
        );

        // Dedup: schild02 already surfaced → empty.
        let mut already_seen = HashSet::new();
        // The surfaced set now keys on the child's `last_event_id` (the
        // idempotency_key stamped on its AgentUpdate). Populate `already`
        // with schild02's tail event id so it suppresses a repeat surface.
        already_seen.insert(schild02_last_event_id.clone());
        let pending2 = pending_agent_completions(gait_dir, "sparent", &already_seen);
        assert!(
            pending2.is_empty(),
            "already-surfaced agent must be deduped: {pending2:?}"
        );
    }
}

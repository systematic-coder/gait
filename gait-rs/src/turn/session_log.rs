//! `SessionLog` — the single home for one session's `log.jsonl` transcript and
//! its `SessionLock`. FS-only: it holds NO git handle and NO `Repos`. Git
//! persistence (worktree/checkpoint/commit) is `SessionGit`'s job.
//!
//! One lock policy:
//! * [`SessionLog::open`] hard-fails on contention — the per-turn path owns its
//!   session, so a live holder is a real error.
//!
//! Two append flavors, both preserved:
//! * [`SessionLog::relay_event`] preserves a brain-minted event's id (re-stamps
//!   seq/parents) — for events relayed from the brain.
//! * [`SessionLog::append_body`] mints a fresh spine-side event — SessionStart,
//!   error events, orphan-tool repair.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::port::input::{InputEnvelope, OnDurable};
use crate::proto::envelope::EventScope;
use crate::proto::gait::log::v1::{event, payload, Event};
use crate::proto::wire;
use crate::session::SessionLock;

/// True for the three events that close a run.
fn is_run_closing(evt: &Event) -> bool {
    matches!(
        crate::turn::event_kind(evt),
        Some(payload::Kind::RunComplete(_))
            | Some(payload::Kind::RunCancelled(_))
            | Some(payload::Kind::RunFailed(_))
    )
}

pub(crate) enum SessionLog {
    /// Production: a real `log.jsonl` plus the session lock (released on drop).
    Persistent {
        log_path: PathBuf,
        _lock: SessionLock,
    },
    /// Ephemeral one-off: an in-memory append-only event log. No file, no lock.
    Ephemeral { events: Mutex<Vec<Event>> },
}

impl SessionLog {
    /// Acquire the session lock (on the worktree-root mount) and bind the
    /// (nested) log path. These two are no longer siblings under one
    /// directory: the lock lives at `gait_dir/.active/<id>/lock`, the log at
    /// `gait_dir/.active/<id>/sessions/<id>/log.jsonl` — see
    /// `crate::session::live`.
    pub(crate) fn open(gait_dir: &Path, session_id: &str) -> anyhow::Result<Self> {
        let lock_dir = crate::session::live::worktree_dir(gait_dir, session_id);
        let lock = SessionLock::acquire(&lock_dir)?;
        let log_path = crate::session::live::log_path(gait_dir, session_id);
        // An unreadable log (e.g. one written by an older gait with a retired
        // event name) must stop the turn here, before anything is appended:
        // `events()` would otherwise read it as empty.
        crate::session::log::read_events(&log_path).map_err(coded_error::into_anyhow)?;
        // The nested `sessions/<id>/` directory may not exist yet on a brand
        // new session (create_session_worktree's orphan commit is empty) —
        // SessionLog owns log.jsonl, so it ensures its own parent exists.
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(Self::Persistent {
            log_path,
            _lock: lock,
        })
    }

    /// In-memory transcript seeded with `seed` (e.g. the one-off user input). No
    /// file, no lock — the ephemeral turn persists nothing.
    pub(crate) fn ephemeral(seed: Vec<Event>) -> Self {
        Self::Ephemeral {
            events: Mutex::new(seed),
        }
    }

    /// Append a brain-minted event, preserving its id (re-stamps seq/parents in the
    /// persistent case; pushes verbatim in memory).
    ///
    /// A run-closing event (RunComplete, RunCancelled, RunFailed) is refused: only
    /// the spine's close door writes those, and a brain must not end a run.
    pub(crate) fn relay_event(&self, evt: &Event) -> anyhow::Result<Event> {
        if is_run_closing(evt) {
            anyhow::bail!("a brain cannot close a run: refused a run-closing event");
        }
        if let Some(body) = &evt.body {
            Self::refuse_repeated_item_ids(body)?;
        }
        match self {
            Self::Persistent { log_path, .. } => wire::append_with_id(log_path, evt),
            Self::Ephemeral { events } => {
                events.lock().unwrap().push(evt.clone());
                Ok(evt.clone())
            }
        }
    }

    /// A request whose items repeat an id is refused before it is appended:
    /// two pending items of one id would both resolve to the first item's
    /// resource and the exact-only check compares only against the first, so
    /// the request is unanswerable and must never reach the log.
    pub(crate) fn refuse_repeated_item_ids(body: &event::Body) -> anyhow::Result<()> {
        use crate::proto::gait::log::v1::payload;
        let p = match body {
            event::Body::Payload(p) => p,
            _ => return Ok(()),
        };
        let repeated = match p.kind.as_ref() {
            Some(payload::Kind::Permissions(req)) => {
                let mut seen = std::collections::HashSet::new();
                req.items.iter().any(|it| !seen.insert(it.id.as_str()))
            }
            Some(payload::Kind::SandboxUnlock(req)) => {
                let mut seen = std::collections::HashSet::new();
                req.items.iter().any(|it| !seen.insert(it.id.as_str()))
            }
            _ => false,
        };
        if repeated {
            anyhow::bail!("refused a request whose items repeat an id");
        }
        Ok(())
    }

    /// Mint and append a fresh spine-side event.
    pub(crate) fn append_body(
        &self,
        body: event::Body,
        scope: crate::proto::envelope::EventScope,
    ) -> anyhow::Result<Event> {
        match self {
            Self::Persistent { log_path, .. } => wire::write_to_transcript(log_path, body, scope),
            Self::Ephemeral { events } => {
                let mut guard = events.lock().unwrap();
                let prev = guard.last();
                let evt = crate::proto::envelope::mint(body, prev, scope);
                guard.push(evt.clone());
                Ok(evt)
            }
        }
    }

    /// Append one input batch in order, one event per message, carrying each
    /// message's provenance. Then run `on_durable`. A failed append returns its
    /// error and drops `on_durable` unrun. A failing `on_durable` is logged and
    /// never unlogs the batch.
    pub(crate) fn append_input_batch(
        &self,
        scope: EventScope,
        batch: Vec<InputEnvelope>,
        on_durable: Option<OnDurable>,
    ) -> anyhow::Result<()> {
        for mut incoming in batch {
            if incoming.rejected_provenance_claim {
                if let event::Body::Payload(payload) = &mut incoming.body {
                    if let Some(payload::Kind::IncomingMessage(message)) = payload.kind.as_mut() {
                        message.rejected_provenance_claim = true;
                    }
                }
            }
            match incoming.provenance {
                Some(p) => self.append_body_with_provenance(incoming.body, scope, p)?,
                None => self.append_body(incoming.body, scope)?,
            };
        }
        if let Some(confirm) = on_durable {
            if let Err(e) = confirm() {
                #[allow(clippy::print_stderr)]
                // tracked debt: durable-confirmation failure is reported on stderr, bypasses the Nerve/event channel — see docs/superpowers/plans/2026-07-05-repl-stderr-race-fix.md
                {
                    crate::err_line!("[gait] input batch is logged; its durable confirmation failed: {e}");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn append_body_with_provenance(
        &self,
        body: event::Body,
        scope: crate::proto::envelope::EventScope,
        provenance: crate::proto::gait::log::v1::Provenance,
    ) -> anyhow::Result<Event> {
        match self {
            Self::Persistent { log_path, .. } => {
                wire::append_with_given_provenances(log_path, body, vec![provenance], scope)
            }
            Self::Ephemeral { events } => {
                let mut guard = events.lock().unwrap();
                let prev = guard.last();
                let mut evt = crate::proto::envelope::mint(body, prev, scope);
                evt.provenance = vec![provenance];
                guard.push(evt.clone());
                Ok(evt)
            }
        }
    }

    /// The full transcript, in order. The brain's `BrainInit.events` and the
    /// post-turn `count_run_complete` both source from here.
    pub(crate) fn events(&self) -> Vec<Event> {
        match self {
            Self::Persistent { log_path, .. } => {
                crate::session::log::read_events(log_path).unwrap_or_default()
            }
            Self::Ephemeral { events } => events.lock().unwrap().clone(),
        }
    }

    pub(crate) fn last_event(&self) -> Option<Event> {
        match self {
            Self::Persistent { log_path, .. } => {
                crate::session::log::last_event(log_path).ok().flatten()
            }
            Self::Ephemeral { events } => events.lock().unwrap().last().cloned(),
        }
    }

    /// The on-disk path, for the few persistent-only call sites (SessionStart
    /// bootstrap). `None` in ephemeral mode.
    pub(crate) fn log_path(&self) -> Option<&Path> {
        match self {
            Self::Persistent { log_path, .. } => Some(log_path),
            Self::Ephemeral { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::gait::log::v1::{payload, AssistantText};
    use tempfile::TempDir;

    fn body(text: &str) -> event::Body {
        crate::proto::wire::body(payload::Kind::AssistantText(AssistantText {
            content: text.into(),
        }))
    }

    fn envelope_mint(b: event::Body) -> Event {
        crate::proto::envelope::mint(b, None, crate::proto::envelope::EventScope::Session)
    }

    #[test]
    fn append_body_chains_and_persists_in_order() {
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "s")).unwrap();
        let log = SessionLog::open(gait_dir.path(), "s").unwrap();
        log.append_body(body("first"), crate::proto::envelope::EventScope::Session)
            .unwrap();
        log.append_body(body("second"), crate::proto::envelope::EventScope::Session)
            .unwrap();
        let raw =
            std::fs::read_to_string(crate::session::live::log_path(gait_dir.path(), "s")).unwrap();
        let a = raw.find("first").unwrap();
        let b = raw.find("second").unwrap();
        assert!(a < b, "append order must be preserved");
    }

    #[test]
    fn open_hard_fails_when_session_locked_by_live_holder() {
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "s2")).unwrap();
        let _held = SessionLog::open(gait_dir.path(), "s2").expect("first open acquires");
        // Same live PID holds the lock → second open must hard-fail.
        let second = SessionLog::open(gait_dir.path(), "s2");
        assert!(second.is_err(), "open must hard-fail while lock is held");
    }

    #[test]
    fn drop_releases_lock() {
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "s3")).unwrap();
        {
            let _l = SessionLog::open(gait_dir.path(), "s3").unwrap();
        }
        // After drop, re-open must succeed.
        assert!(
            SessionLog::open(gait_dir.path(), "s3").is_ok(),
            "drop must release the lock"
        );
    }

    #[test]
    fn ephemeral_accumulates_in_memory_and_writes_no_file() {
        let log = SessionLog::ephemeral(vec![]);
        log.append_body(body("first"), crate::proto::envelope::EventScope::Session)
            .unwrap();
        log.relay_event(&envelope_mint(body("second"))).unwrap();
        let evs = log.events();
        assert_eq!(evs.len(), 2, "ephemeral log accumulates appends");
        assert!(matches!(log, SessionLog::Ephemeral { .. }));
    }

    #[test]
    fn a_brain_cannot_relay_a_run_closing_event() {
        use crate::proto::gait::log::v1 as pb;
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "rc1")).unwrap();
        let log = SessionLog::open(gait_dir.path(), "rc1").unwrap();
        let bodies = [
            crate::proto::events::run_complete(pb::RunComplete::default()),
            crate::proto::events::run_cancelled(pb::RunCancelled::default()),
            crate::proto::events::run_failed(pb::RunFailed::default()),
        ];
        for body in bodies {
            let err = log.relay_event(&envelope_mint(body)).unwrap_err();
            assert!(format!("{err}").contains("cannot close a run"), "{err}");
        }
        assert!(log.events().is_empty(), "a refused event is never appended");
        let ephemeral = SessionLog::ephemeral(vec![]);
        let body = crate::proto::events::run_complete(pb::RunComplete::default());
        assert!(ephemeral.relay_event(&envelope_mint(body)).is_err());
        assert!(ephemeral.events().is_empty());
        log.relay_event(&envelope_mint(crate::proto::events::user_text("ok".into())))
            .unwrap();
        assert_eq!(log.events().len(), 1, "other events still relay");
    }

    #[test]
    fn on_durable_runs_after_events_are_appended() {
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "d1")).unwrap();
        let log = SessionLog::open(gait_dir.path(), "d1").unwrap();
        let log_path = crate::session::live::log_path(gait_dir.path(), "d1");
        let seen_in_log = std::sync::Arc::new(Mutex::new(None));
        let confirm = {
            let seen = std::sync::Arc::clone(&seen_in_log);
            let path = log_path.clone();
            let on_durable: OnDurable = Box::new(move || {
                let raw = std::fs::read_to_string(&path)?;
                *seen.lock().unwrap() = Some(raw.contains("hello-durable"));
                Ok(())
            });
            on_durable
        };
        let batch = vec![InputEnvelope::new(
            crate::proto::events::user_text("hello-durable".into()),
            None,
        )];

        log.append_input_batch(EventScope::Session, batch, Some(confirm))
            .unwrap();

        assert_eq!(
            *seen_in_log.lock().unwrap(),
            Some(true),
            "on_durable must run once the batch's event is already in log.jsonl"
        );
    }

    #[test]
    fn on_durable_not_run_when_append_fails() {
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "d2")).unwrap();
        let log = SessionLog::open(gait_dir.path(), "d2").unwrap();
        // A directory where log.jsonl must be makes every append fail.
        std::fs::create_dir_all(crate::session::live::log_path(gait_dir.path(), "d2")).unwrap();
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&ran);
        let on_durable: OnDurable = Box::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let batch = vec![InputEnvelope::new(
            crate::proto::events::user_text("never-durable".into()),
            None,
        )];

        let result = log.append_input_batch(EventScope::Session, batch, Some(on_durable));

        assert!(result.is_err(), "appending onto a directory must fail");
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "on_durable must not run when the batch was not appended"
        );
    }

    #[test]
    fn ephemeral_events_returns_seed() {
        let seed = vec![envelope_mint(body("seed"))];
        let log = SessionLog::ephemeral(seed);
        assert_eq!(log.events().len(), 1);
        assert!(log.last_event().is_some());
    }

    #[test]
    fn a_permission_request_with_two_items_of_one_id_is_refused() {
        use crate::proto::events;
        let log = SessionLog::ephemeral(vec![]);
        let evt = envelope_mint(events::permissions(&[
            crate::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                cmd: "edit a.rs".into(),
                ..Default::default()
            },
            crate::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                cmd: "edit b.rs".into(),
                ..Default::default()
            },
        ]));
        let err = log.relay_event(&evt).unwrap_err();
        assert!(format!("{err}").contains("repeat"), "{err}");
        assert!(log.events().is_empty(), "a refused request is never appended");
    }

    #[test]
    fn an_unlock_request_with_two_items_of_one_id_is_refused() {
        use crate::proto::events;
        let log = SessionLog::ephemeral(vec![]);
        let evt = envelope_mint(events::sandbox_unlock(&[
            crate::proto::gait::log::v1::SandboxUnlockItem {
                id: "u1".into(),
                tool_name: "write".into(),
                resource: "/a.txt".into(),
                dimension: "write".into(),
                preview: None,
                config_key: None,
                config_value: None,
                resources: vec![],
            },
            crate::proto::gait::log::v1::SandboxUnlockItem {
                id: "u1".into(),
                tool_name: "write".into(),
                resource: "/b.txt".into(),
                dimension: "write".into(),
                preview: None,
                config_key: None,
                config_value: None,
                resources: vec![],
            },
        ]));
        let err = log.relay_event(&evt).unwrap_err();
        assert!(format!("{err}").contains("repeat"), "{err}");
        assert!(log.events().is_empty(), "a refused request is never appended");
    }
}

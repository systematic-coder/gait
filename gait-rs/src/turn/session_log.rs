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

/// True for the kinds a brain may relay through the door. One arm per
/// `payload::Kind` variant, no wildcard: a new proto kind fails to compile
/// until someone decides which side of the door it lives on.
///
/// Refused are the kinds the spine mints with `append_body` (the run/turn
/// lifecycle) and the kinds an *answer door* owns (the replies a human or an
/// answering client authors). Allowed is everything a brain really mints —
/// tool traffic, assistant/thinking text, the three request kinds, errors,
/// hooks, sandbox/classify records, LLM call records, summary, context status,
/// cwd, toggle, inject, and the kinds no emit site pins to the spine
/// (Agent, AgentUpdate, Inference, Mode, Registry, MessageAccept,
/// IncomingMessage, the Process* trio, the two convergences, Raw, the sandbox
/// whitelist/denial records and PermissionDenied) — an unknown owner is
/// allowed, never guessed away.
fn brain_may_relay(kind: &payload::Kind) -> bool {
    use payload::Kind;
    match kind {
        // The spine's run/turn lifecycle door: `append_body` owns these.
        Kind::SessionStart(_)
        | Kind::RunStart(_)
        | Kind::TurnStart(_)
        | Kind::TurnResult(_)
        | Kind::RunComplete(_)
        | Kind::RunCancelled(_)
        | Kind::RunFailed(_) => false,
        // The answer doors: a reply is the replier's decision, not the brain's.
        Kind::PermissionsReply(_)
        | Kind::ClarifyReply(_)
        | Kind::InformReply(_)
        | Kind::SandboxUnlockReply(_) => false,
        // Everything a brain mints.
        Kind::Agent(_)
        | Kind::UserText(_)
        | Kind::AssistantText(_)
        | Kind::ToolCall(_)
        | Kind::ToolResult(_)
        | Kind::Clarify(_)
        | Kind::ClarifyConvergence(_)
        | Kind::Inform(_)
        | Kind::InformConvergence(_)
        | Kind::Permissions(_)
        | Kind::AgentUpdate(_)
        | Kind::Summary(_)
        | Kind::Error(_)
        | Kind::Raw(_)
        | Kind::SandboxApplied(_)
        | Kind::HookRun(_)
        | Kind::Cwd(_)
        | Kind::Toggle(_)
        | Kind::Inference(_)
        | Kind::CancellationSignal(_)
        | Kind::Inject(_)
        | Kind::ContextStatus(_)
        | Kind::ThinkingBlock(_)
        | Kind::SandboxUnlock(_)
        | Kind::ProcessStart(_)
        | Kind::ProcessStop(_)
        | Kind::ProcessUpdate(_)
        | Kind::Registry(_)
        | Kind::Mode(_)
        | Kind::SandboxWhitelistMatch(_)
        | Kind::SandboxDenied(_)
        | Kind::PermissionDenied(_)
        | Kind::LlmCallStarted(_)
        | Kind::LlmCallCompleted(_)
        | Kind::MessageAccept(_)
        | Kind::ClassifyDecision(_)
        | Kind::IncomingMessage(_) => true,
    }
}

/// The proto variant name of a payload kind, for refusal messages. Also a
/// wildcard-free match, so a new kind cannot slip in unnamed.
fn kind_name(kind: &payload::Kind) -> &'static str {
    use payload::Kind;
    match kind {
        Kind::SessionStart(_) => "SessionStart",
        Kind::Agent(_) => "Agent",
        Kind::UserText(_) => "UserText",
        Kind::AssistantText(_) => "AssistantText",
        Kind::ToolCall(_) => "ToolCall",
        Kind::ToolResult(_) => "ToolResult",
        Kind::Clarify(_) => "Clarify",
        Kind::ClarifyReply(_) => "ClarifyReply",
        Kind::ClarifyConvergence(_) => "ClarifyConvergence",
        Kind::Inform(_) => "Inform",
        Kind::InformReply(_) => "InformReply",
        Kind::InformConvergence(_) => "InformConvergence",
        Kind::Permissions(_) => "Permissions",
        Kind::PermissionsReply(_) => "PermissionsReply",
        Kind::AgentUpdate(_) => "AgentUpdate",
        Kind::Summary(_) => "Summary",
        Kind::Error(_) => "Error",
        Kind::Raw(_) => "RawEvent",
        Kind::SandboxApplied(_) => "SandboxApplied",
        Kind::HookRun(_) => "HookRun",
        Kind::Cwd(_) => "Cwd",
        Kind::Toggle(_) => "Toggle",
        Kind::Inference(_) => "Inference",
        Kind::CancellationSignal(_) => "CancellationSignal",
        Kind::Inject(_) => "Inject",
        Kind::ContextStatus(_) => "ContextStatus",
        Kind::ThinkingBlock(_) => "ThinkingBlock",
        Kind::SandboxUnlock(_) => "SandboxUnlock",
        Kind::SandboxUnlockReply(_) => "SandboxUnlockReply",
        Kind::ProcessStart(_) => "ProcessStart",
        Kind::ProcessStop(_) => "ProcessStop",
        Kind::ProcessUpdate(_) => "ProcessUpdate",
        Kind::Registry(_) => "Registry",
        Kind::Mode(_) => "Mode",
        Kind::SandboxWhitelistMatch(_) => "SandboxWhitelistMatch",
        Kind::SandboxDenied(_) => "SandboxDenied",
        Kind::PermissionDenied(_) => "PermissionDenied",
        Kind::LlmCallStarted(_) => "LlmCallStarted",
        Kind::LlmCallCompleted(_) => "LlmCallCompleted",
        Kind::MessageAccept(_) => "MessageAccept",
        Kind::RunStart(_) => "RunStart",
        Kind::TurnStart(_) => "TurnStart",
        Kind::TurnResult(_) => "TurnResult",
        Kind::RunComplete(_) => "RunComplete",
        Kind::RunCancelled(_) => "RunCancelled",
        Kind::RunFailed(_) => "RunFailed",
        Kind::ClassifyDecision(_) => "ClassifyDecision",
        Kind::IncomingMessage(_) => "IncomingMessage",
    }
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
    /// The door is an allow-list ([`brain_may_relay`]): a kind the spine or an
    /// answer door owns — the run/turn lifecycle, the `*Reply` kinds — is
    /// refused by name and never reaches the log. A brain must not end a run,
    /// open a turn, or answer a request on the human's behalf.
    ///
    /// Every way a body can carry or touch a kind goes through the same door:
    /// a payload with no kind (an unknown oneof a newer brain sent) is refused;
    /// a `Replace` is judged by its replacement's kind, and a replacement with
    /// no kind is refused; a `Replace` or `Redact` aimed at an event already in
    /// the log whose kind the brain may not relay (a lifecycle event, a reply)
    /// is refused, because rewriting or hiding it is the same as writing it.
    pub(crate) fn relay_event(&self, evt: &Event) -> anyhow::Result<Event> {
        self.refuse_unrelayable_body(evt)?;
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

    /// The relay door's judgement of one event's body. See [`Self::relay_event`].
    fn refuse_unrelayable_body(&self, evt: &Event) -> anyhow::Result<()> {
        fn judge(kind: Option<&payload::Kind>, what: &str) -> anyhow::Result<()> {
            match kind {
                None => anyhow::bail!("a brain cannot relay {what} with no payload kind"),
                Some(kind) if !brain_may_relay(kind) => anyhow::bail!(
                    "a brain cannot relay a spine- or door-owned event: refused {what} of a {} event",
                    kind_name(kind)
                ),
                Some(_) => Ok(()),
            }
        }
        let target = match &evt.body {
            Some(event::Body::Payload(p)) => return judge(p.kind.as_ref(), "a payload"),
            Some(event::Body::Replace(r)) => {
                judge(
                    r.replacement.as_ref().and_then(|p| p.kind.as_ref()),
                    "a replacement",
                )?;
                &r.target
            }
            Some(event::Body::Redact(r)) => &r.target,
            None => anyhow::bail!("a brain cannot relay an event with no body"),
        };
        // The target is already in the log: its kind decides. A target that is
        // not in the log stays allowed: spine event ids are random v4 UUIDs, so
        // a brain cannot name a lifecycle event before the spine writes it, and
        // the fold applies a mutation by target id whatever the order. A log
        // that cannot be read refuses: the check must not fail open.
        let events = self.read_events_or_fail()?;
        let aimed_at = events.iter().find(|e| &e.id == target);
        match aimed_at.and_then(crate::turn::event_kind) {
            Some(kind) => judge(Some(&kind), "a rewrite or redaction"),
            None => Ok(()),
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
                    crate::err_line!(
                        "[gait] input batch is logged; its durable confirmation failed: {e}"
                    );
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

    /// The transcript, or the read error: for a check that must not treat an
    /// unreadable log as an empty one.
    fn read_events_or_fail(&self) -> anyhow::Result<Vec<Event>> {
        match self {
            Self::Persistent { log_path, .. } => crate::session::log::read_events(log_path)
                .map_err(|error| {
                    anyhow::anyhow!("cannot read the session log to check a mutation: {error}")
                }),
            Self::Ephemeral { events } => Ok(events.lock().unwrap().clone()),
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

    /// The kinds the spine writes with `append_body` (run/turn lifecycle) and the
    /// kinds an answering door writes (`*Reply`): a brain may not relay any of
    /// them. Each pair is (variant name, a body of that kind).
    fn spine_or_door_owned_kinds() -> Vec<(&'static str, event::Body)> {
        use crate::proto::gait::log::v1 as pb;
        vec![
            (
                "SessionStart",
                crate::proto::events::session_start("s1234567".into(), None, None, false),
            ),
            (
                "RunStart",
                crate::proto::events::run_start(pb::RunStart::default()),
            ),
            (
                "TurnStart",
                crate::proto::events::turn_start(pb::TurnStart::default()),
            ),
            (
                "TurnResult",
                crate::proto::events::turn_result(pb::TurnResult::default()),
            ),
            (
                "RunComplete",
                crate::proto::events::run_complete(pb::RunComplete::default()),
            ),
            (
                "RunCancelled",
                crate::proto::events::run_cancelled(pb::RunCancelled::default()),
            ),
            (
                "RunFailed",
                crate::proto::events::run_failed(pb::RunFailed::default()),
            ),
            (
                "PermissionsReply",
                crate::proto::events::permissions_reply(&[]),
            ),
            ("ClarifyReply", crate::proto::events::clarify_reply(&[])),
            ("InformReply", crate::proto::events::inform_reply(&[])),
            (
                "SandboxUnlockReply",
                crate::proto::events::sandbox_unlock_reply(&[]),
            ),
        ]
    }

    /// Every kind a brain mints and has the spine relay: (variant name, body).
    fn brain_minted_kinds() -> Vec<(&'static str, event::Body)> {
        use crate::proto::gait::log::v1 as pb;
        let k = |kind| crate::proto::wire::body(kind);
        vec![
            ("Agent", k(payload::Kind::Agent(pb::Agent::default()))),
            ("UserText", crate::proto::events::user_text("hi".into())),
            (
                "AssistantText",
                crate::proto::events::assistant_text("hello".into()),
            ),
            (
                "ToolCall",
                crate::proto::events::tool_call("c1".into(), "read".into(), &serde_json::json!({})),
            ),
            (
                "ToolResult",
                crate::proto::events::tool_result("c1".into(), "ok".into(), None, None),
            ),
            ("Clarify", k(payload::Kind::Clarify(pb::Clarify::default()))),
            (
                "ClarifyConvergence",
                k(payload::Kind::ClarifyConvergence(
                    pb::ClarifyConvergence::default(),
                )),
            ),
            ("Inform", k(payload::Kind::Inform(pb::Inform::default()))),
            (
                "InformConvergence",
                k(payload::Kind::InformConvergence(
                    pb::InformConvergence::default(),
                )),
            ),
            (
                "Permissions",
                k(payload::Kind::Permissions(pb::Permissions::default())),
            ),
            (
                "AgentUpdate",
                k(payload::Kind::AgentUpdate(pb::AgentUpdate::default())),
            ),
            ("Summary", k(payload::Kind::Summary(pb::Summary::default()))),
            ("Error", crate::proto::events::error("boom".into(), "llm")),
            ("Raw", k(payload::Kind::Raw(pb::RawEvent::default()))),
            (
                "SandboxApplied",
                k(payload::Kind::SandboxApplied(pb::SandboxApplied::default())),
            ),
            ("HookRun", k(payload::Kind::HookRun(pb::HookRun::default()))),
            ("Cwd", crate::proto::events::cwd("/code")),
            ("Toggle", k(payload::Kind::Toggle(pb::Toggle::default()))),
            (
                "Inference",
                k(payload::Kind::Inference(pb::Inference::default())),
            ),
            (
                "CancellationSignal",
                crate::proto::events::cancellation_signal(None),
            ),
            ("Inject", crate::proto::events::inject("user", "ctx".into())),
            (
                "ContextStatus",
                k(payload::Kind::ContextStatus(pb::ContextStatus::default())),
            ),
            (
                "ThinkingBlock",
                crate::proto::events::thinking_block("hmm".into(), String::new()),
            ),
            ("SandboxUnlock", crate::proto::events::sandbox_unlock(&[])),
            (
                "ProcessStart",
                k(payload::Kind::ProcessStart(pb::ProcessStart::default())),
            ),
            (
                "ProcessStop",
                k(payload::Kind::ProcessStop(pb::ProcessStop::default())),
            ),
            (
                "ProcessUpdate",
                k(payload::Kind::ProcessUpdate(pb::ProcessUpdate::default())),
            ),
            (
                "Registry",
                k(payload::Kind::Registry(pb::Registry::default())),
            ),
            ("Mode", k(payload::Kind::Mode(pb::Mode::default()))),
            (
                "SandboxWhitelistMatch",
                k(payload::Kind::SandboxWhitelistMatch(
                    pb::SandboxWhitelistMatch::default(),
                )),
            ),
            (
                "SandboxDenied",
                k(payload::Kind::SandboxDenied(pb::SandboxDenied::default())),
            ),
            (
                "PermissionDenied",
                k(payload::Kind::PermissionDenied(
                    pb::PermissionDenied::default(),
                )),
            ),
            (
                "LlmCallStarted",
                crate::proto::events::llm_call_started("m".into()),
            ),
            (
                "LlmCallCompleted",
                k(payload::Kind::LlmCallCompleted(
                    pb::LlmCallCompleted::default(),
                )),
            ),
            (
                "MessageAccept",
                k(payload::Kind::MessageAccept(pb::MessageAccept::default())),
            ),
            (
                "ClassifyDecision",
                k(payload::Kind::ClassifyDecision(
                    pb::ClassifyDecision::default(),
                )),
            ),
            (
                "IncomingMessage",
                crate::proto::events::incoming_message("from elsewhere".into()),
            ),
        ]
    }

    /// The relay door is an allow-list: every spine- or door-owned kind is
    /// refused BY NAME and nothing reaches the log.
    #[test]
    fn a_brain_cannot_relay_a_spine_or_door_owned_kind() {
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "rc1"))
            .unwrap();
        let log = SessionLog::open(gait_dir.path(), "rc1").unwrap();
        for (name, body) in spine_or_door_owned_kinds() {
            let err = log.relay_event(&envelope_mint(body)).unwrap_err();
            let text = format!("{err}");
            assert!(text.contains(name), "the refusal must name {name}: {text}");
            assert!(
                log.events().is_empty(),
                "a refused {name} is never appended"
            );
        }
        // The ephemeral log holds the same door.
        let ephemeral = SessionLog::ephemeral(vec![]);
        for (name, body) in spine_or_door_owned_kinds() {
            assert!(
                ephemeral.relay_event(&envelope_mint(body)).is_err(),
                "an ephemeral log refuses {name} too"
            );
            assert!(
                ephemeral.events().is_empty(),
                "a refused {name} is never appended in memory"
            );
        }
        // Everything else still relays.
        log.relay_event(&envelope_mint(crate::proto::events::user_text("ok".into())))
            .unwrap();
        assert_eq!(log.events().len(), 1, "other events still relay");
    }

    /// Every kind the brain really mints passes the door and is appended.
    #[test]
    fn a_brain_can_relay_every_kind_it_mints() {
        let log = SessionLog::ephemeral(vec![]);
        let mut appended = 0;
        for (name, body) in brain_minted_kinds() {
            log.relay_event(&envelope_mint(body))
                .unwrap_or_else(|error| panic!("{name} must relay: {error}"));
            appended += 1;
            assert_eq!(
                log.events().len(),
                appended,
                "{name} must be appended to the log"
            );
        }
        // A `Replace` of a kind a brain may relay, and a `Redact` of an event
        // that is not in the log, still relay.
        use crate::proto::gait::log::v1::{Payload, Redact, Replace};
        for (name, mutation) in [
            (
                "Replace",
                event::Body::Replace(Replace {
                    target: "orig-id".to_string(),
                    replacement: Some(Payload {
                        kind: Some(payload::Kind::UserText(Default::default())),
                    }),
                    reason: None,
                }),
            ),
            ("Redact", event::Body::Redact(Redact::default())),
        ] {
            log.relay_event(&envelope_mint(mutation))
                .unwrap_or_else(|error| panic!("a {name} body must still relay: {error}"));
            appended += 1;
            assert_eq!(
                log.events().len(),
                appended,
                "a {name} body must be appended to the log"
            );
        }
        // An envelope with no body (an unknown body type from a newer brain) is
        // refused: it has no kind to judge.
        let mut envelope_only = envelope_mint(body("discard"));
        envelope_only.body = None;
        let err = log.relay_event(&envelope_only).unwrap_err();
        assert!(format!("{err}").contains("no body"), "{err}");
        assert_eq!(
            log.events().len(),
            appended,
            "a refused body is not appended"
        );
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
        assert!(
            log.events().is_empty(),
            "a refused request is never appended"
        );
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
        assert!(
            log.events().is_empty(),
            "a refused request is never appended"
        );
    }

    /// The door judges every body that can carry or touch a kind: a payload
    /// with no kind, a replacement that is a refused kind or has no kind, and a
    /// replace or redact aimed at a lifecycle event already in the log.
    #[test]
    fn a_brain_cannot_get_a_refused_kind_through_a_mutation_or_a_kindless_payload() {
        use crate::proto::gait::log::v1::{Payload, Redact, Replace};
        let log = SessionLog::ephemeral(vec![]);
        let relayed = |body| log.relay_event(&envelope_mint(body));
        let replace_with = |kind: Option<payload::Kind>, target: &str| {
            event::Body::Replace(Replace {
                target: target.to_string(),
                replacement: Some(Payload { kind }),
                reason: None,
            })
        };
        // A payload with no kind (an unknown oneof prost dropped).
        let err = relayed(event::Body::Payload(Payload { kind: None })).unwrap_err();
        assert!(format!("{err}").contains("no payload kind"), "{err}");
        // A replacement whose kind is refused, or has none.
        for (name, body) in spine_or_door_owned_kinds() {
            let event::Body::Payload(p) = body else {
                panic!("{name} is a payload")
            };
            let err = relayed(replace_with(p.kind, "anything")).unwrap_err();
            assert!(
                format!("{err}").contains(name),
                "a replacement of {name}: {err}"
            );
        }
        assert!(relayed(replace_with(None, "anything")).is_err());
        assert!(
            relayed(event::Body::Replace(Replace {
                target: "anything".into(),
                replacement: None,
                reason: None,
            }))
            .is_err(),
            "a replace with no replacement has no kind"
        );
        // A rewrite or redaction of a lifecycle event already in the log.
        let spine_event = envelope_mint(crate::proto::events::run_complete(
            crate::proto::gait::log::v1::RunComplete::default(),
        ));
        let ephemeral_with_close = SessionLog::ephemeral(vec![spine_event.clone()]);
        let hide = event::Body::Redact(Redact {
            target: spine_event.id.clone(),
            reason: None,
        });
        let err = ephemeral_with_close
            .relay_event(&envelope_mint(hide))
            .unwrap_err();
        assert!(format!("{err}").contains("RunComplete"), "{err}");
        let rewrite = replace_with(
            Some(payload::Kind::UserText(Default::default())),
            &spine_event.id,
        );
        let err = ephemeral_with_close
            .relay_event(&envelope_mint(rewrite))
            .unwrap_err();
        assert!(format!("{err}").contains("RunComplete"), "{err}");
        assert_eq!(
            ephemeral_with_close.events().len(),
            1,
            "nothing was appended"
        );
        assert!(log.events().is_empty(), "nothing was appended");
    }

    /// A mutation is refused when the log cannot be read: the target check
    /// must not take an unreadable log for an empty one.
    #[test]
    fn a_mutation_is_refused_when_the_log_cannot_be_read() {
        use crate::proto::gait::log::v1::Redact;
        let gait_dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(gait_dir.path(), "ul1"))
            .unwrap();
        let log = SessionLog::open(gait_dir.path(), "ul1").unwrap();
        log.relay_event(&envelope_mint(body("one"))).unwrap();
        std::fs::write(
            crate::session::live::log_path(gait_dir.path(), "ul1"),
            b"\xff not an event\n",
        )
        .unwrap();
        let redact = event::Body::Redact(Redact {
            target: "x".into(),
            reason: None,
        });
        let err = log.relay_event(&envelope_mint(redact)).unwrap_err();
        assert!(
            format!("{err}").contains("cannot read the session log"),
            "{err}"
        );
    }
}

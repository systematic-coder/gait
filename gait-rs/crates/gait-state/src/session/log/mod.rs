use std::path::{Path, PathBuf};

mod retired;

use super::SessionError;
use crate::proto::gait::log::v1 as pb;
use crate::proto::gait::log::v1::{payload, Event};
/// The FINISHED/persisted session's append-only Log file location:
/// `gait_dir/sessions/<id>/log.jsonl`. (The file is the Log, not the
/// Transcript — the Transcript is the ActiveMessages projection derived from
/// it.) This path is never written by a running session; live callers use
/// `crate::session::live::log_path`.
pub fn persisted_log_path(gait_dir: &std::path::Path, session_id: &str) -> std::path::PathBuf {
    gait_dir.join("sessions").join(session_id).join("log.jsonl")
}

// ── JSONL helpers ─────────────────────────────────────────────────────────────

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn read_events(path: &Path) -> Result<Vec<Event>, SessionError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = std::fs::read_to_string(path)?;
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let event = match serde_json::from_str::<Event>(line) {
            Ok(event) => event,
            Err(error) => {
                return Err(retired::parse_failure(path, index + 1, line, error));
            }
        };
        if event.version != crate::proto::envelope::LOG_VERSION {
            return Err(SessionError::UnsupportedLogVersion {
                found: event.version,
                expected: crate::proto::envelope::LOG_VERSION,
            });
        }
        events.push(event);
    }
    Ok(events)
}

pub fn last_event(path: &Path) -> Result<Option<Event>, SessionError> {
    Ok(read_events(path)?.pop())
}

pub fn count_completed_runs(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(
                crate::proto::event_kind(e),
                Some(payload::Kind::RunComplete(_))
            )
        })
        .count()
}

pub fn last_compaction_index(events: &[Event]) -> Option<usize> {
    events
        .iter()
        .rposition(|e| matches!(crate::proto::event_kind(e), Some(payload::Kind::Summary(_))))
}

pub struct InitSessionOpts {
    pub log_path: PathBuf,
    pub id: String,
    pub model: String,
    pub codebase_hash: String,
    pub codebase_dirty: bool,
    pub assigned_by: Option<String>,
    pub codebase_path: Option<String>,
    /// When true, the scheduler will send a `Notify` to `assigned_by` when the
    /// child session completes. (Task 6: peer agents notify; blocking subagents don't.)
    pub notify_done: bool,
}

// ── Session state introspection ─────────────────────────────────────────────

/// Snapshot of where a session is right now, derived from the transcript tail.
/// Used by external runners (CLI, REPL) to detect pending approval/clarify
/// requests so they can resume or reject after a restart.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionState {
    /// No pending request — runner should start a new turn.
    Idle,
    /// A tool permission request is awaiting a decision.
    AwaitingPermission {
        items: Vec<crate::proto::gait::log::v1::PermissionItem>,
    },
    /// A clarify request is awaiting user answers.
    AwaitingClarify {
        items: Vec<crate::proto::gait::log::v1::ClarifyItem>,
    },
    /// An inform request is awaiting user acknowledgement.
    AwaitingInform {
        items: Vec<crate::proto::gait::log::v1::InformItem>,
    },
    /// A tool access unlock request is awaiting a decision.
    AwaitingSandboxUnlock { items: Vec<pb::SandboxUnlockItem> },
}

/// Walk the transcript backwards to determine the current session state.
///
/// A reply event encountered before its corresponding request means the
/// request is already resolved (e.g. resumed after a previous run wrote
/// the reply). The first unresolved request encountered wins.
pub fn session_state(tx_path: &std::path::Path) -> Result<SessionState, SessionError> {
    let events = read_events(tx_path)?;
    for event in events.iter().rev() {
        match crate::proto::event_kind(event) {
            Some(payload::Kind::Permissions(p)) => {
                return Ok(SessionState::AwaitingPermission {
                    items: p.items.clone(),
                });
            }
            Some(payload::Kind::PermissionsReply(_)) => {
                return Ok(SessionState::Idle);
            }
            Some(payload::Kind::Clarify(c)) => {
                return Ok(SessionState::AwaitingClarify {
                    items: c.items.clone(),
                });
            }
            Some(payload::Kind::ClarifyReply(_)) => {
                return Ok(SessionState::Idle);
            }
            Some(payload::Kind::Inform(i)) => {
                return Ok(SessionState::AwaitingInform {
                    items: i.items.clone(),
                });
            }
            Some(payload::Kind::InformReply(_)) => {
                return Ok(SessionState::Idle);
            }
            Some(payload::Kind::SandboxUnlock(u)) => {
                return Ok(SessionState::AwaitingSandboxUnlock {
                    items: u.items.clone(),
                });
            }
            Some(payload::Kind::SandboxUnlockReply(_)) => {
                return Ok(SessionState::Idle);
            }
            Some(payload::Kind::RunComplete(_))
            | Some(payload::Kind::RunCancelled(_))
            | Some(payload::Kind::RunFailed(_)) => {
                return Ok(SessionState::Idle);
            }
            _ => continue,
        }
    }
    Ok(SessionState::Idle)
}

/// Append a `PermissionsReply` event to the transcript and stdout.
///
/// Each `PermissionsReplyItem.id` corresponds to a `PermissionItem.id` in
/// the preceding `Permissions` request, and `decision` is "approve" | "deny" | "instruct".
pub fn write_permissions_reply(
    tx_path: &std::path::Path,
    _from: &str,
    items: Vec<pb::PermissionsReplyItem>,
) -> Result<String, SessionError> {
    let body = crate::proto::events::permissions_reply(&items);
    let prev = last_event(tx_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(tx_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(ev.id)
}
/// Append a `ClarifyReply` event to the transcript. Each `ClarifyReplyItem.id`
/// corresponds to a `ClarifyItem.id` in the preceding `Clarify` request.
pub fn write_clarify_reply(
    tx_path: &std::path::Path,
    items: Vec<pb::ClarifyReplyItem>,
) -> Result<(), SessionError> {
    let body = crate::proto::events::clarify_reply(&items);
    let prev = last_event(tx_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(tx_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(())
}

/// Append an `InformReply` event to the transcript. Each `InformReplyItem.id`
/// corresponds to an `InformItem.id` in the preceding `Inform` request.
pub fn write_inform_reply(
    tx_path: &std::path::Path,
    items: Vec<pb::InformReplyItem>,
) -> Result<(), SessionError> {
    let body = crate::proto::events::inform_reply(&items);
    let prev = last_event(tx_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(tx_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(())
}

///
/// `kind` is "skill"|"mcp"|"plugin" (same convention as `crate::proto::events::toggle`).
/// `listed: true` adds `name` to this session's own whitelist; `false` removes it.
///
/// CRITICAL: unlike an in-turn append (which the live process serializes via its
/// own lock), this primitive runs entirely outside a turn — from a CLI process
/// with no lock of its own. If a turn is genuinely live on this session, both the
/// live process and this call could read the same `last_event` and both append,
/// forking the log's hash chain. So this refuses to append at all when the
/// session is running; callers must retry once the session goes quiescent.
pub fn write_registry(
    tx_path: &std::path::Path,
    session_dir: &std::path::Path,
    kind: &str,
    name: &str,
    listed: bool,
) -> Result<(), SessionError> {
    if crate::session::SessionLock::is_running(session_dir) {
        return Err(SessionError::SessionRunning);
    }
    let body = crate::proto::events::registry(kind, name, listed);
    let prev = last_event(tx_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(tx_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(())
}
/// Append a `Toggle` event to a session's log, outside a running turn.
///
/// `kind` is "skill"|"mcp"|"plugin"|"tool" (same convention as `crate::proto::events::toggle`).
/// `enabled: true` loads `name` into the session's live context; `false` unloads it.
///
/// CRITICAL: same concurrency guarantee as `write_registry` above — refuses to append
/// at all when the session is running; callers must retry once the session goes
/// quiescent. See the concurrency note on `write_registry` for the full rationale.
pub fn write_toggle(
    tx_path: &std::path::Path,
    session_dir: &std::path::Path,
    kind: &str,
    name: &str,
    enabled: bool,
) -> Result<(), SessionError> {
    if crate::session::SessionLock::is_running(session_dir) {
        return Err(SessionError::SessionRunning);
    }
    let body = crate::proto::events::toggle(kind, name, enabled);
    let prev = last_event(tx_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(tx_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(())
}

/// Append a `SandboxUnlockReply` event to the transcript.
///
/// `from` identifies the source of the decision (e.g. "user").
/// Each `SandboxUnlockReplyItem.id` corresponds to a `SandboxUnlockItem.id` in
/// the preceding `SandboxUnlock` request.
pub fn write_unlock_reply(
    tx_path: &std::path::Path,
    _from: &str,
    items: Vec<pb::SandboxUnlockReplyItem>,
) -> Result<String, SessionError> {
    let body = crate::proto::events::sandbox_unlock_reply(&items);
    let prev = last_event(tx_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(tx_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(ev.id)
}

pub fn init_session(opts: InitSessionOpts) -> Result<(), SessionError> {
    // SessionStart is identity-only; model/codebase_hash/codebase_dirty on `opts`
    // remain unused here (pre-existing). codebase_path + assigned_by ARE persisted.
    let body = crate::proto::events::session_start(
        opts.id,
        opts.assigned_by,
        opts.codebase_path,
        opts.notify_done,
    );
    let prev = last_event(&opts.log_path)?;
    let ev = crate::proto::envelope::mint(
        body,
        prev.as_ref(),
        crate::proto::envelope::EventScope::Session,
    );
    // The nested sessions/<id>/ directory (see crate::session::live) does not
    // exist yet on a brand new session — create_session_worktree's orphan
    // tree starts empty, and nothing creates sessions/<id>/ before this,
    // the session's very first write. Create it lazily here (mirrors
    // SessionLog::open's own create_dir_all).
    if let Some(parent) = opts.log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&opts.log_path)?;
    let json = serde_json::to_string(&ev)?;
    use std::io::Write;
    writeln!(file, "{}", json)?;
    Ok(())
}

#[cfg(test)]
mod tests;

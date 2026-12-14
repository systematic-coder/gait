//! ACP Adapter Phase 7 — session lifecycle: `session/list`, `session/close`,
//! `session/delete`. See docs/plans/2026-07-12-acp-adapter-phase7-design.md.
//!
//! Every handler here is a synchronous request-thread operation (daemonless
//! invariant): `close`/`delete` schedule their filesystem work after stopping
//! an in-flight turn, without blocking the dispatch loop.
//!
//! Session content — which sessions exist, their cwd, their state — comes
//! from gait's persisted layer (`gait_ops::session::ps` +
//! `gait_state::session::read_session_meta`), never from the in-memory
//! `SessionMap`, which is live per-turn coordination only.
use std::path::{Path, PathBuf};

use agent_client_protocol::schema::v1::{
    CloseSessionRequest, CloseSessionResponse, DeleteSessionRequest, DeleteSessionResponse,
    ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse,
    ResumeSessionRequest, ResumeSessionResponse, SessionInfo, SessionModeId, SessionNotification,
};
use agent_client_protocol::{Client, ConnectionTo, Responder};
use gait_ops::session::BulkVerb;

use crate::error::{self, PromptError};
use crate::session_map::{SessionMap, discover_gait_dir_for_cwd};
use crate::turn_io::replay_updates;

/// Classify a single session for `verb` via
/// `gait_ops::session::classify_one`: `Ok(plan)` when `sid` is eligible,
/// `Err(reason)` (the skip reason) when it is not. Shared by `close_session`
/// (Persist) and `delete_session` (Discard) so the eligibility logic lives in
/// one place.
fn plan_for_one(
    gait_dir: &Path,
    sid: &str,
    verb: BulkVerb,
) -> anyhow::Result<Result<gait_ops::session::BulkPlan, String>> {
    match gait_ops::session::classify_one(gait_dir, sid)? {
        gait_ops::session::Verdict::Eligible => Ok(Ok(gait_ops::session::BulkPlan {
            verb,
            eligible: vec![sid.to_string()],
            skipped: Vec::new(),
        })),
        gait_ops::session::Verdict::Skipped(why) => Ok(Err(why)),
    }
}

/// Resolve a persisted session against the request's claimed workspace.
///
/// Unlike lifecycle operations carrying only an id, load/resume must prove the
/// session belongs to the supplied cwd before it is attached to this
/// connection's live coordination map.
fn persisted_session_for_cwd(id: &str, cwd: &Path) -> anyhow::Result<PathBuf> {
    let invalid = |why: String| coded_error::into_anyhow(PromptError::InvalidRequest(why));
    if !cwd.is_absolute() {
        return Err(invalid("session cwd must be absolute".to_string()));
    }
    let gait_dir = discover_gait_dir_for_cwd(cwd)?;
    let ps = gait_ops::session::ps(&gait_dir)?;
    if !ps.rows.iter().any(|row| row.session_id == id) {
        return Err(invalid(format!("unknown active session: {id}")));
    }
    let meta = gait_state::session::read_session_meta(&gait_dir, id)?;
    let Some(recorded_cwd) = meta.codebase_path else {
        return Err(invalid(format!("session has no recorded cwd: {id}")));
    };
    if Path::new(&recorded_cwd) != cwd {
        return Err(invalid(format!("session cwd does not match request: {id}")));
    }
    Ok(gait_dir)
}

fn validate_load_options(
    mcp_servers_empty: bool,
    additional_directories_empty: bool,
) -> anyhow::Result<()> {
    let invalid =
        |why: &str| coded_error::into_anyhow(PromptError::InvalidRequest(why.to_string()));
    if !mcp_servers_empty {
        return Err(invalid(
            "ACP MCP servers are not supported for session load/resume",
        ));
    }
    if !additional_directories_empty {
        return Err(invalid(
            "ACP additional directories are not supported for session load/resume",
        ));
    }
    Ok(())
}

fn restored_modes(
    gait_dir: &Path,
    events: &[gait_core::proto::gait::log::v1::Event],
) -> agent_client_protocol::schema::v1::SessionModeState {
    let mut modes = crate::handlers::advertise_modes(gait_dir);
    let mut mutations = gait_state::session::retrace::active_mutations(events);
    gait_state::session::retrace::apply_cascade(&mut mutations, events);
    if let Some(mode) = gait_state::session::retrace::active_mode(events, &mutations) {
        modes.current_mode_id = SessionModeId::new(mode.name);
    }
    modes
}

/// `session/load`: attach a persisted session and replay its renderable
/// mutation-applied history before responding.
pub fn load_session(
    map: &SessionMap,
    req: LoadSessionRequest,
    responder: Responder<LoadSessionResponse>,
    cx: ConnectionTo<Client>,
) -> Result<(), agent_client_protocol::Error> {
    let sid = req.session_id.0.to_string();
    let span = tracing::info_span!("acp.load", acp_session_id = %sid);
    concord_telemetry::carrier::extract_required(
        "gait.acp.load",
        &span,
        &crate::trace_meta::carrier_from_meta(req.meta.as_ref()),
    );
    let _entered = span.enter();
    if let Err(e) = validate_load_options(
        req.mcp_servers.is_empty(),
        req.additional_directories.is_empty(),
    ) {
        return responder.respond_with_error(error::acp_error(&e, error::LOAD_SESSION));
    }
    // Check before lookup so removal cannot finish between lookup and this guard.
    if map.is_closing(&sid) {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::SessionBusy(sid.clone())),
            error::LOAD_SESSION,
        ));
    }
    let gait_dir = match persisted_session_for_cwd(&sid, &req.cwd) {
        Ok(dir) => dir,
        Err(e) => return responder.respond_with_error(error::acp_error(&e, error::LOAD_SESSION)),
    };
    let events = match gait_state::session::log::read_events(&gait_state::session::live::log_path(
        &gait_dir, &sid,
    )) {
        Ok(events) => events,
        Err(e) => {
            return responder.respond_with_error(error::acp_error(
                &coded_error::into_anyhow(e),
                error::LOAD_SESSION,
            ));
        }
    };
    let updates = replay_updates(&events);
    let inserted = match map.attach_existing(gait_dir.clone(), sid.clone(), req.cwd.clone()) {
        Ok(inserted) => inserted,
        Err(e) => {
            return responder.respond_with_error(error::acp_error(
                &coded_error::into_anyhow(PromptError::InvalidRequest(e)),
                error::LOAD_SESSION,
            ));
        }
    };
    for update in updates {
        if let Err(e) =
            cx.send_notification(SessionNotification::new(req.session_id.clone(), update))
        {
            if inserted {
                map.remove(&sid);
            }
            return responder.respond_with_error(error::acp_error(
                &coded_error::into_anyhow(PromptError::ReplayFailed(e.to_string())),
                error::LOAD_SESSION,
            ));
        }
    }
    responder.respond(LoadSessionResponse::new().modes(Some(restored_modes(&gait_dir, &events))))
}

/// `session/resume`: attach a persisted session without replaying history.
pub fn resume_session(
    map: &SessionMap,
    req: ResumeSessionRequest,
    responder: Responder<ResumeSessionResponse>,
) -> Result<(), agent_client_protocol::Error> {
    let sid = req.session_id.0.to_string();
    if let Err(e) = validate_load_options(
        req.mcp_servers.is_empty(),
        req.additional_directories.is_empty(),
    ) {
        return responder.respond_with_error(error::acp_error(&e, error::RESUME_SESSION));
    }
    if map.is_closing(&sid) {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::SessionBusy(sid.clone())),
            error::RESUME_SESSION,
        ));
    }
    let gait_dir = match persisted_session_for_cwd(&sid, &req.cwd) {
        Ok(dir) => dir,
        Err(e) => return responder.respond_with_error(error::acp_error(&e, error::RESUME_SESSION)),
    };
    let events = match gait_state::session::log::read_events(&gait_state::session::live::log_path(
        &gait_dir, &sid,
    )) {
        Ok(events) => events,
        Err(e) => {
            return responder.respond_with_error(error::acp_error(
                &coded_error::into_anyhow(e),
                error::RESUME_SESSION,
            ));
        }
    };
    if let Err(e) = map.attach_existing(gait_dir.clone(), sid, req.cwd) {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::InvalidRequest(e)),
            error::RESUME_SESSION,
        ));
    }
    responder.respond(ResumeSessionResponse::new().modes(Some(restored_modes(&gait_dir, &events))))
}

/// Locate the gait-dir a bare session id belongs to (design §4):
/// 1. `map.resolve(id)` — minted this connection.
/// 2. Otherwise scan `map.known_gait_dirs()` for the first dir whose `ps`
///    lists the id (a persisted session this connection didn't mint).
/// 3. `None` — unknown session.
pub fn gait_dir_for_session(map: &SessionMap, id: &str) -> Option<PathBuf> {
    if let Some((gait_dir, _codebase)) = map.resolve(id) {
        return Some(gait_dir);
    }
    for gd in map.known_gait_dirs() {
        if let Ok(ps) = gait_ops::session::ps(&gd)
            && ps.rows.iter().any(|r| r.session_id == id)
        {
            return Some(gd);
        }
    }
    None
}

/// `session/list` — enumerate persisted `.active/<id>` sessions across the
/// gait-dirs implied by the request (design §5).
pub fn list_sessions(
    map: &SessionMap,
    req: ListSessionsRequest,
    responder: Responder<ListSessionsResponse>,
) -> Result<(), agent_client_protocol::Error> {
    let gait_dirs: Vec<PathBuf> = match &req.cwd {
        Some(cwd) => match discover_gait_dir_for_cwd(cwd) {
            Ok(dir) => vec![dir],
            // A cwd with no linked gait-dir is not an error: it has no sessions.
            Err(_) => return responder.respond(ListSessionsResponse::new(vec![])),
        },
        None => map.known_gait_dirs(),
    };

    let mut infos = Vec::new();
    for gd in gait_dirs {
        let Ok(ps) = gait_ops::session::ps(&gd) else {
            continue;
        };
        for row in ps.rows {
            if map.is_closing(&row.session_id) {
                continue;
            }
            let meta = gait_state::session::read_session_meta(&gd, &row.session_id);
            let Some(cwd) = meta.ok().and_then(|m| m.codebase_path) else {
                continue;
            };
            if let Some(want) = &req.cwd
                && Path::new(&cwd) != want.as_path()
            {
                continue;
            }
            infos.push(SessionInfo::new(row.session_id, PathBuf::from(cwd)));
        }
    }
    responder.respond(ListSessionsResponse::new(infos))
}

/// `session/close` — persist (merge `session/<id>` into main), no interactive
/// consent: the editor's close request *is* the consent (design §6).
pub fn close_session(
    map: &SessionMap,
    req: CloseSessionRequest,
    responder: Responder<CloseSessionResponse>,
) -> Result<(), agent_client_protocol::Error> {
    let sid = req.session_id.0.to_string();
    if map.is_closing(&sid) {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::SessionBusy(sid.clone())),
            error::CLOSE_SESSION,
        ));
    }
    let Some(gait_dir) = gait_dir_for_session(map, &sid) else {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::SessionUnknown(sid.clone())),
            error::CLOSE_SESSION,
        ));
    };
    let span = tracing::Span::current();
    let callback_sid = sid.clone();
    map.remove_then(
        &sid,
        move || span.in_scope(|| finish_close(&gait_dir, &callback_sid)),
        move |result| {
            let result = match result {
                Ok(()) => responder.respond(CloseSessionResponse::new()),
                Err(error) => {
                    responder.respond_with_error(error::acp_error(&error, error::CLOSE_SESSION))
                }
            };
            if let Err(error) = result {
                tracing::debug!(?error, "failed to send close response");
            }
        },
    );
    Ok(())
}

fn finish_close(gait_dir: &Path, sid: &str) -> anyhow::Result<()> {
    let plan = plan_for_one(gait_dir, sid, BulkVerb::Persist)?;
    let plan = match plan {
        Ok(plan) => plan,
        Err(why) => {
            return Err(coded_error::into_anyhow(PromptError::CannotClose {
                sid: sid.to_owned(),
                why,
            }));
        }
    };
    let outcome = gait_ops::session::bulk_act(
        gait_dir, &plan, /* confirmed */ true, /* force */ true,
    )?;
    match nothing_done_reason(&outcome) {
        None => Ok(()),
        Some(why) => Err(coded_error::into_anyhow(PromptError::CannotClose {
            sid: sid.to_owned(),
            why,
        })),
    }
}

/// Why a single-session bulk act did nothing, or `None` if it acted. The plan
/// is a snapshot: under the lock the session may have entered an awaiting
/// state (it lands in `skipped`) or started running (it lands in `failed`),
/// and `bulk_act` still returns `Ok`. A caller that reports success without
/// reading the outcome reports a close or delete that never happened.
fn nothing_done_reason(outcome: &gait_ops::session::BulkOutcome) -> Option<String> {
    if !outcome.acted.is_empty() {
        return None;
    }
    let why = outcome
        .failed
        .first()
        .or_else(|| outcome.skipped.first())
        .map(|(_, why)| why.clone())
        .unwrap_or_else(|| "nothing was done".to_string());
    Some(why)
}

/// `session/delete` — discard (drop `session/<id>` branch, no merge),
/// unrecoverable, no prompt (design §7). Symmetric with `close_session`.
pub fn delete_session(
    map: &SessionMap,
    req: DeleteSessionRequest,
    responder: Responder<DeleteSessionResponse>,
) -> Result<(), agent_client_protocol::Error> {
    let sid = req.session_id.0.to_string();
    if map.is_closing(&sid) {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::SessionBusy(sid.clone())),
            error::DELETE_SESSION,
        ));
    }
    let Some(gait_dir) = gait_dir_for_session(map, &sid) else {
        return responder.respond_with_error(error::acp_error(
            &coded_error::into_anyhow(PromptError::SessionUnknown(sid.clone())),
            error::DELETE_SESSION,
        ));
    };
    let span = tracing::Span::current();
    let callback_sid = sid.clone();
    map.remove_then(
        &sid,
        move || span.in_scope(|| finish_delete(&gait_dir, &callback_sid)),
        move |result| {
            let result = match result {
                Ok(()) => responder.respond(DeleteSessionResponse::new()),
                Err(error) => {
                    responder.respond_with_error(error::acp_error(&error, error::DELETE_SESSION))
                }
            };
            if let Err(error) = result {
                tracing::debug!(?error, "failed to send delete response");
            }
        },
    );
    Ok(())
}

fn finish_delete(gait_dir: &Path, sid: &str) -> anyhow::Result<()> {
    let plan = plan_for_one(gait_dir, sid, BulkVerb::Discard)?;
    let plan = match plan {
        Ok(plan) => plan,
        Err(why) => {
            return Err(coded_error::into_anyhow(PromptError::CannotDelete {
                sid: sid.to_owned(),
                why,
            }));
        }
    };
    // Single-session discard (this is `session/delete` for one session,
    // never a bulk operation) — not gated on force, same as bulk_act's
    // eligible.len() <= 1 exemption.
    let outcome = gait_ops::session::bulk_act(
        gait_dir, &plan, /* confirmed */ true, /* force */ true,
    )?;
    match nothing_done_reason(&outcome) {
        None => Ok(()),
        Some(why) => Err(coded_error::into_anyhow(PromptError::CannotDelete {
            sid: sid.to_owned(),
            why,
        })),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn load_validation_errors_stay_readable_on_the_wire() {
        let err = validate_load_options(false, true).unwrap_err();
        let wire = error::acp_error(&err, error::LOAD_SESSION);
        assert_eq!(
            wire.message,
            "ACP MCP servers are not supported for session load/resume"
        );
        assert_eq!(wire.data.as_ref().unwrap()["class"], "logical");
        assert_eq!(
            wire.data.as_ref().unwrap()["code"],
            "gait.acp.prompt.invalid_request"
        );

        let err = persisted_session_for_cwd("s", Path::new("relative/dir")).unwrap_err();
        let wire = error::acp_error(&err, error::RESUME_SESSION);
        assert_eq!(wire.message, "session cwd must be absolute");
    }

    use super::*;

    #[test]
    fn gait_dir_for_session_resolves_via_map_first() {
        let map = SessionMap::new();
        map.insert(
            PathBuf::from("/g/.gait"),
            "sess-1".into(),
            PathBuf::from("/code"),
        );
        assert_eq!(
            gait_dir_for_session(&map, "sess-1"),
            Some(PathBuf::from("/g/.gait"))
        );
    }

    #[test]
    fn gait_dir_for_session_scans_known_gait_dirs_when_unminted() {
        // The session was minted by a different connection: not in `map`, but
        // its gait-dir was touched by *this* connection (another session on
        // the same workspace), and `ps` lists it there.
        let t = tempfile::TempDir::new().unwrap();
        let repo = git2::Repository::init(t.path()).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "t").unwrap();
        cfg.set_str("user.email", "t@t.com").unwrap();
        let sig = git2::Signature::now("t", "t@t.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        drop(tree);
        gait_state::git::Repos::production()
            .traces
            .create_session_worktree(t.path(), "sess-2")
            .unwrap();
        let log_path = gait_state::session::live::log_path(t.path(), "sess-2");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        std::fs::write(&log_path, "").unwrap();

        let map = SessionMap::new();
        // A different session, same gait-dir, minted by this connection.
        map.insert(
            t.path().to_path_buf(),
            "sess-1".into(),
            t.path().to_path_buf(),
        );
        assert_eq!(
            gait_dir_for_session(&map, "sess-2"),
            Some(t.path().to_path_buf())
        );
    }

    #[test]
    fn gait_dir_for_session_none_when_nowhere_found() {
        let map = SessionMap::new();
        assert_eq!(gait_dir_for_session(&map, "nope"), None);
    }

    /// `finish_close` (Persist) and `finish_delete` (Discard) both refuse a
    /// session whose lock another holder owns, and neither touches the session
    /// folder, its log, or its `session/<id>` branch.
    #[test]
    fn finish_close_and_finish_delete_refuse_a_lock_held_elsewhere() {
        let t = tempfile::TempDir::new().unwrap();
        let repo = git2::Repository::init(t.path()).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "t").unwrap();
        cfg.set_str("user.email", "t@t.com").unwrap();
        let sig = git2::Signature::now("t", "t@t.com").unwrap();
        let tree_id = repo.index().unwrap().write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        drop(tree);
        gait_state::git::Repos::production()
            .traces
            .create_session_worktree(t.path(), "sess-lock")
            .unwrap();
        let log_path = gait_state::session::live::log_path(t.path(), "sess-lock");
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        std::fs::write(&log_path, "").unwrap();

        let worktree = gait_state::session::live::worktree_dir(t.path(), "sess-lock");
        let _held = gait_state::session::SessionLock::acquire(&worktree).unwrap();

        let close = finish_close(t.path(), "sess-lock").unwrap_err();
        assert!(
            close.to_string().contains("running"),
            "close must refuse a held lock; got: {close}"
        );
        let delete = finish_delete(t.path(), "sess-lock").unwrap_err();
        assert!(
            delete.to_string().contains("running"),
            "delete must refuse a held lock; got: {delete}"
        );
        assert!(worktree.exists(), "the session folder must survive a refusal");
        assert!(log_path.exists(), "the session log must survive a refusal");
        assert!(
            repo.find_branch("session/sess-lock", git2::BranchType::Local)
                .is_ok(),
            "the session/<id> branch must survive a refusal"
        );
    }

    fn outcome(
        acted: &[&str],
        skipped: &[(&str, &str)],
        failed: &[(&str, &str)],
    ) -> gait_ops::session::BulkOutcome {
        let own = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect::<Vec<_>>()
        };
        gait_ops::session::BulkOutcome {
            verb: gait_ops::session::BulkVerb::Persist,
            eligible: vec!["s1".to_string()],
            skipped: own(skipped),
            acted: acted.iter().map(|a| a.to_string()).collect(),
            failed: own(failed),
            warnings: vec![],
        }
    }

    #[test]
    fn a_close_that_acted_on_nothing_is_refused_with_the_reason() {
        assert_eq!(nothing_done_reason(&outcome(&["s1"], &[], &[])), None);
        assert_eq!(
            nothing_done_reason(&outcome(&[], &[("s1", "awaiting-permission")], &[])),
            Some("awaiting-permission".to_string())
        );
        assert_eq!(
            nothing_done_reason(&outcome(&[], &[], &[("s1", "started running")])),
            Some("started running".to_string())
        );
        assert_eq!(
            nothing_done_reason(&outcome(&[], &[], &[])),
            Some("nothing was done".to_string())
        );
    }
}

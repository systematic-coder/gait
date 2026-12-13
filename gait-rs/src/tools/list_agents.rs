use crate::proto::gait::log::v1::{event, payload, Event};
use crate::tools::ToolCtx;
use crate::types::{ExecutionMode, Tool};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize, JsonSchema)]
struct ListAgentsParams {}

#[allow(dead_code)]
#[derive(schemars::JsonSchema)]
struct AgentEntry {
    id: String,
    status: String,
    task: String,
}

#[allow(dead_code)]
#[derive(schemars::JsonSchema)]
struct ListAgentsOutput {
    agents: Vec<AgentEntry>,
}

pub struct ListAgentsTool {
    ctx: ToolCtx,
    parameters: Value,
    output_schema: Value,
}

impl ListAgentsTool {
    pub fn new(ctx: ToolCtx) -> Self {
        let parameters = crate::tools::inject_filter(
            crate::tools::make_schema::<ListAgentsParams>(),
            crate::types::OutputFilter::Both,
        );
        Self {
            ctx,
            parameters,
            output_schema: crate::tools::make_schema::<ListAgentsOutput>(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for ListAgentsTool {
    fn name(&self) -> &str {
        "list_agents"
    }
    fn description(&self) -> &str {
        "List active agent sessions not yet done, sorted by last activity descending."
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn output_schema(&self) -> Option<&Value> {
        Some(&self.output_schema)
    }

    async fn execute(
        &self,
        _args: Value,
        _rec: &dyn crate::types::Rec,
    ) -> Result<Value, crate::tools::ToolError> {
        // C1 fix: read transcript from the branch's committed git tree, NOT from the filesystem
        // working copy. Worktree dirs may be cleaned up after finish_session; the branch remains.
        let repo = match git2::Repository::open(&self.ctx.gait_dir) {
            Ok(r) => r,
            Err(_) => return Ok(serde_json::json!([])),
        };

        let mut results: Vec<serde_json::Value> = vec![];

        let branches = match repo.branches(Some(git2::BranchType::Local)) {
            Ok(b) => b,
            Err(_) => return Ok(serde_json::json!([])),
        };

        for branch_result in branches {
            let (branch, _) = match branch_result {
                Ok(b) => b,
                Err(_) => continue,
            };
            let name = match branch.name() {
                Ok(Some(n)) => n.to_string(),
                _ => continue,
            };
            let session_id = match name.strip_prefix("session/") {
                Some(id) => id.to_string(),
                None => continue,
            };

            // Read log.jsonl blob from the branch's committed tree
            let reference = branch.into_reference();
            let commit = match reference.peel_to_commit() {
                Ok(c) => c,
                Err(_) => continue,
            };
            let tree = match commit.tree() {
                Ok(t) => t,
                Err(_) => continue,
            };
            // Read sessions/<id>/log.jsonl from the tree (the persisted/
            // nested shape every session branch has had since its first,
            // orphan commit — see GitTraceRepo::create_session_worktree),
            // NOT a flat log.jsonl at the tree root.
            let log_entry_path = std::path::Path::new("sessions")
                .join(&session_id)
                .join("log.jsonl");
            let blob_content = match tree
                .get_path(&log_entry_path)
                .ok()
                .and_then(|entry| repo.find_blob(entry.id()).ok())
            {
                Some(blob) => match std::str::from_utf8(blob.content()) {
                    Ok(s) => s.to_string(),
                    Err(_) => continue,
                },
                None => continue,
            };
            let events: Vec<Event> = blob_content
                .lines()
                .filter(|l| !l.is_empty())
                .filter_map(|l| {
                    serde_json::from_str::<Event>(l)
                        .map_err(|e| {
                            let _ = std::io::Write::write_fmt(
                                &mut std::io::stderr(),
                                format_args!(
                                    "[gait] warning: skipping malformed event in agent log: {e}\n"
                                ),
                            );
                        })
                        .ok()
                })
                .collect();
            if events.is_empty() {
                continue;
            }

            // Guarded by `if events.is_empty() { continue; }` two lines above.
            let last_evt = events.last().expect("guarded by is_empty check above");
            // Env-stamp timestamp lives on the envelope now (not per-variant).
            let ts = last_evt.ts;

            let last_kind = |e: &Event| -> Option<payload::Kind> {
                match &e.body {
                    Some(event::Body::Payload(p)) => p.kind.clone(),
                    _ => None,
                }
            };
            // The pause view, not the last event, decides the status while a
            // session is awaiting: in a real log the request event is always
            // followed by a TurnResult, so the last event alone would show a
            // paused session as "running". Done sessions are still dropped and
            // "cancelled"/"error"/"running" still come from the last event.
            let awaiting = match gait_state::session::pause_machine::pause_state_of_events(&events)
                .state
            {
                gait_state::session::log::SessionState::Idle => None,
                gait_state::session::log::SessionState::AwaitingPermission { .. } => {
                    Some("permissions")
                }
                gait_state::session::log::SessionState::AwaitingClarify { .. } => Some("clarify"),
                gait_state::session::log::SessionState::AwaitingInform { .. } => Some("inform"),
                gait_state::session::log::SessionState::AwaitingSandboxUnlock { .. } => {
                    Some("unlock")
                }
            };
            let status = match awaiting {
                Some(s) => s,
                None => match last_kind(last_evt) {
                    Some(payload::Kind::RunComplete(_)) => "done",
                    Some(payload::Kind::RunCancelled(_)) => "cancelled",
                    Some(payload::Kind::RunFailed(_)) => "error",
                    Some(payload::Kind::Error(_)) => "error",
                    _ => "running",
                },
            };

            if status == "done" {
                continue;
            }

            let summary = events
                .iter()
                .rev()
                .find_map(|e| match &e.body {
                    Some(event::Body::Payload(p)) => match p.kind.as_ref() {
                        Some(payload::Kind::AssistantText(a)) => {
                            Some(a.content.chars().take(100).collect::<String>())
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap_or_default();

            results.push(serde_json::json!({
                "session_id": session_id,
                "last_active_ts": ts,
                "status": status,
                "summary": summary,
            }));
        }

        // Sort by last_active_ts descending
        results.sort_by(|a, b| {
            let ta = a["last_active_ts"].as_u64().unwrap_or(0);
            let tb = b["last_active_ts"].as_u64().unwrap_or(0);
            tb.cmp(&ta)
        });

        Ok(serde_json::Value::Array(results))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::trace::{GitTraceRepo, TraceRepo};
    use crate::proto::{events, wire};
    use gait_state::proto::gait::log::v1::SandboxUnlockItem;
    use crate::test_utils::init_git_repo;
    use tempfile::TempDir;

    /// A committed session branch whose log is `bodies`; returns the temp dir.
    fn session_with(id: &str, bodies: Vec<gait_state::proto::gait::log::v1::event::Body>) -> TempDir {
        let ws = TempDir::new().unwrap();
        init_git_repo(ws.path());
        GitTraceRepo
            .create_session_worktree(ws.path(), id)
            .unwrap();
        let tx = crate::session::live::log_path(ws.path(), id);
        std::fs::create_dir_all(tx.parent().unwrap()).unwrap();
        for body in bodies {
            wire::append(&tx, body).unwrap();
        }
        GitTraceRepo
            .commit_session(ws.path(), id, &format!("session({id}): fixture"))
            .unwrap();
        ws
    }

    async fn status_of(ws: &TempDir) -> Option<String> {
        let tool = ListAgentsTool::new(ToolCtx::new(
            ws.path().to_path_buf(),
            ws.path().to_path_buf(),
            "test".into(),
        ));
        let result = tool
            .execute(serde_json::json!({}), &crate::Recorder::detached())
            .await
            .unwrap();
        let sessions: Vec<serde_json::Value> = serde_json::from_value(result).unwrap();
        sessions
            .into_iter()
            .find(|s| s["status"].is_string())
            .map(|s| s["status"].as_str().unwrap().to_string())
    }

    fn unlock_item() -> SandboxUnlockItem {
        SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "write".into(),
            resource: "/tmp/example.txt".into(),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec![],
        }
    }

    fn turn_result() -> gait_state::proto::gait::log::v1::event::Body {
        events::turn_result(gait_state::proto::gait::log::v1::TurnResult::default())
    }

    /// A pause is always followed by a TurnResult in a real log; the view, not
    /// the last event, decides the status while the session is Awaiting.
    #[tokio::test]
    async fn a_session_awaiting_unlock_lists_as_unlock() {
        let ws = session_with(
            "sunlockpause1",
            vec![
                events::sandbox_unlock(&[unlock_item()]),
                turn_result(),
            ],
        );
        assert_eq!(status_of(&ws).await.as_deref(), Some("unlock"));
    }

    #[tokio::test]
    async fn a_session_awaiting_permissions_lists_as_permissions() {
        let ws = session_with(
            "spermpause1",
            vec![
                events::permissions(&[gait_state::proto::gait::log::v1::PermissionItem {
                    id: "p1".into(),
                    cmd: "ls".into(),
                    ..Default::default()
                }]),
                turn_result(),
            ],
        );
        assert_eq!(status_of(&ws).await.as_deref(), Some("permissions"));
    }

    #[tokio::test]
    async fn a_session_awaiting_clarify_lists_as_clarify() {
        let ws = session_with(
            "sclarpause1",
            vec![
                events::clarify(&[gait_state::proto::gait::log::v1::ClarifyItem {
                    id: "c1".into(),
                    content: "which db?".into(),
                    why: "ambiguous".into(),
                    kind: gait_state::proto::gait::log::v1::ClarifyKind::Is as i32,
                    options: vec![],
                }]),
                turn_result(),
            ],
        );
        assert_eq!(status_of(&ws).await.as_deref(), Some("clarify"));
    }

    #[tokio::test]
    async fn a_session_awaiting_inform_lists_as_inform() {
        let ws = session_with(
            "sinforpause1",
            vec![
                events::inform(&[gait_state::proto::gait::log::v1::InformItem {
                    id: "i1".into(),
                    content: "note".into(),
                    context: None,
                }]),
                turn_result(),
            ],
        );
        assert_eq!(status_of(&ws).await.as_deref(), Some("inform"));
    }

    #[tokio::test]
    async fn list_agents_returns_active_sessions_only() {
        let ws = TempDir::new().unwrap();
        init_git_repo(ws.path());

        GitTraceRepo
            .create_session_worktree(ws.path(), "srunning1")
            .unwrap();
        let tx1 = crate::session::live::log_path(ws.path(), "srunning1");
        std::fs::create_dir_all(tx1.parent().unwrap()).unwrap();
        wire::append(&tx1, events::user_text("task".into())).unwrap();
        GitTraceRepo
            .commit_session(ws.path(), "srunning1", "session(srunning1): init")
            .unwrap();

        GitTraceRepo
            .create_session_worktree(ws.path(), "sdone1")
            .unwrap();
        let tx2 = crate::session::live::log_path(ws.path(), "sdone1");
        std::fs::create_dir_all(tx2.parent().unwrap()).unwrap();
        wire::append(&tx2, events::run_complete(Default::default())).unwrap();
        GitTraceRepo
            .commit_session(ws.path(), "sdone1", "session(sdone1): done")
            .unwrap();

        let tool = ListAgentsTool::new(ToolCtx::new(
            ws.path().to_path_buf(),
            ws.path().to_path_buf(),
            "test".into(),
        ));
        let result = tool
            .execute(serde_json::json!({}), &crate::Recorder::detached())
            .await
            .unwrap();

        let sessions: Vec<serde_json::Value> = serde_json::from_value(result).unwrap();
        let ids: Vec<&str> = sessions
            .iter()
            .map(|s| s["session_id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"srunning1"),
            "running session missing from results: {:?}",
            ids
        );
        assert!(
            !ids.contains(&"sdone1"),
            "done session should be filtered out: {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn list_agents_reads_the_nested_persisted_log_path() {
        let ws = TempDir::new().unwrap();
        init_git_repo(ws.path());

        GitTraceRepo
            .create_session_worktree(ws.path(), "snested1")
            .unwrap();
        let tx = crate::session::live::log_path(ws.path(), "snested1");
        std::fs::create_dir_all(tx.parent().unwrap()).unwrap();
        wire::append(&tx, events::user_text("task".into())).unwrap();
        GitTraceRepo
            .commit_session(ws.path(), "snested1", "session(snested1): init")
            .unwrap();

        let tool = ListAgentsTool::new(ToolCtx::new(
            ws.path().to_path_buf(),
            ws.path().to_path_buf(),
            "test".into(),
        ));
        let result = tool
            .execute(serde_json::json!({}), &crate::Recorder::detached())
            .await
            .unwrap();
        let sessions: Vec<serde_json::Value> = serde_json::from_value(result).unwrap();
        let ids: Vec<&str> = sessions
            .iter()
            .map(|s| s["session_id"].as_str().unwrap())
            .collect();
        assert!(
            ids.contains(&"snested1"),
            "list_agents must find sessions via the nested sessions/<id>/log.jsonl tree path: {:?}",
            ids
        );
    }

    #[tokio::test]
    async fn list_agents_empty_workspace_returns_empty_array() {
        let ws = TempDir::new().unwrap();
        init_git_repo(ws.path());
        let tool = ListAgentsTool::new(ToolCtx::new(
            ws.path().to_path_buf(),
            ws.path().to_path_buf(),
            "test".into(),
        ));
        let result = tool
            .execute(serde_json::json!({}), &crate::Recorder::detached())
            .await
            .unwrap();
        let sessions: Vec<serde_json::Value> = serde_json::from_value(result).unwrap();
        assert!(sessions.is_empty());
    }
}

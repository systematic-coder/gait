//! Brain-side `StepOutcome` finalization.
//!
//! This module resolves one activation into the transient result sent in the
//! Nerve `Terminated` signal. It may record supporting request/cancellation
//! events and run hooks, but it never writes durable `TurnResult` or run
//! lifecycle events. The spine owns orphan repair, checkpoints, summaries,
//! durable terminal events, commits, and aggregate `RunResult` publication.
//!
//! **`step_count` provenance (plan review m4):** `Done` uses `step_index + 1`
//! in `run_turn` today; `Permissions`/`Clarify`/`Inform` use
//! `final_step_index + 1`. These are equal only because `final_step_index =
//! step_index` is assigned at the top of the loop body — `finalize` folds
//! both to `state.final_step_index + 1`. This coupling must be preserved
//! until Task 19 (see that task's note on why `final_step_index` stays in
//! the driver loop).

use crate::git::{build_trace_message, TraceTrailers};
use crate::proto::events;
use crate::proto::gait::log::v1 as pb;
use crate::types::HookContext;
use gait_state::permissions::unlock_resources;

use super::persist::Persistence;
use super::state::{TurnEnv, TurnState};
use super::TurnResult;

/// The four ways a step can pause the turn for external input.
#[allow(dead_code)] // Threaded through starting Task 7; no producer yet.
pub(crate) enum PauseKind {
    Permissions,
    Clarify(Vec<pb::ClarifyItem>),
    Inform(Vec<pb::InformItem>),
    SandboxUnlock(Vec<pb::SandboxUnlockItem>),
}

/// What a step produced, in a form `finalize` can dispatch on.
///
/// `Continue` is never passed to `finalize` — the driver loop consumes it
/// directly (see Task 13, which makes the loop itself outcome-driven).
#[allow(dead_code)] // Threaded through starting Task 7; no producer yet.
pub(crate) enum StepOutcome {
    Continue,
    /// Implicit (plain-text) or structured (`structured_done`) completion.
    /// `changes`/`turn_n` are deliberately NOT carried here — `finalize`
    /// recomputes them via `persist.checkpoint` so the checkpoint-then-emit
    /// ordering (M1) lives in exactly one place.
    Done {
        message: String,
        result: Option<serde_json::Value>,
        /// `true` = implicit completion (model emitted no tool calls);
        /// `false` = explicit `structured_done`/`output()`.
        implicit: bool,
    },
    Pause(PauseKind),
    Cancelled,
    /// Stream error, schema exhaustion, subagent-no-done. No epilogue at all
    /// today — preserved verbatim, not "fixed" (that's Stage 6, out of scope).
    Fail(anyhow::Error),
    /// Natural loop exhaustion. Runs the final-drain (record pending
    /// completions → swallowed commit → wake) then fails the turn.
    /// Carries the resolved `max_iter` for the exact bail message.
    MaxSteps {
        max_iter: usize,
    },
}

/// THE epilogue. Every `run_turn` return site funnels through here once
/// Tasks 7–13 land (this task only proves the table works in isolation).
#[allow(dead_code)] // Called from run_turn starting Task 7.
pub(crate) async fn finalize(
    env: &TurnEnv<'_>,
    state: &mut TurnState,
    persist: &Persistence<'_>,
    outcome: StepOutcome,
) -> anyhow::Result<TurnResult> {
    match outcome {
        StepOutcome::Continue => {
            unreachable!("finalize is never called with StepOutcome::Continue")
        }

        StepOutcome::Done {
            message,
            result,
            implicit,
        } => {
            // The brain produces only a transient outcome. The spine owns the
            // durable TurnResult, final checkpoint/diff, terminal run event,
            // and trace commit after it has drained and repaired the turn.
            post_turn(
                env,
                "done",
                state.final_step_index + 1,
                Some(message.clone()),
            );
            Ok(TurnResult::Done {
                message,
                result,
                changes: None,
                implicit,
            })
        }

        StepOutcome::Pause(PauseKind::Permissions) => {
            // Caller must have already recorded `pending_permissions` on `state`
            // via `events::permissions(..)` before calling finalize — the event
            // itself carries the actual item list, which StepOutcome does not.
            persist.commit(&build_trace_message(
                &format!("session({}): permissions", env.session_id),
                &TraceTrailers {
                    phase: "permissions".to_string(),
                    codebase: env.codebase_path.display().to_string(),
                    codebase_hash: env.codebase_hash.to_string(),
                    ..Default::default()
                },
            ))?;
            post_turn(env, "permissions", state.final_step_index + 1, None);
            Ok(TurnResult::Permissions)
        }

        StepOutcome::Pause(PauseKind::Clarify(items)) => {
            // No terminal event here — the `clarify` event was already recorded
            // by the signal-handling code that produced this outcome (today:
            // the `ExecutionSignal::Clarify` arm). Preserved verbatim.
            persist.commit(&build_trace_message(
                &format!("session({}): clarify", env.session_id),
                &TraceTrailers {
                    phase: "clarify".to_string(),
                    codebase: env.codebase_path.display().to_string(),
                    codebase_hash: env.codebase_hash.to_string(),
                    ..Default::default()
                },
            ))?;
            post_turn(env, "clarify", state.final_step_index + 1, None);
            Ok(TurnResult::Clarify { items })
        }

        StepOutcome::Pause(PauseKind::Inform(items)) => {
            persist.commit(&build_trace_message(
                &format!("session({}): inform", env.session_id),
                &TraceTrailers {
                    phase: "inform".to_string(),
                    codebase: env.codebase_path.display().to_string(),
                    codebase_hash: env.codebase_hash.to_string(),
                    ..Default::default()
                },
            ))?;
            post_turn(env, "inform", state.final_step_index + 1, None);
            Ok(TurnResult::Inform { items })
        }

        StepOutcome::Pause(PauseKind::SandboxUnlock(mut items)) => {
            #[cfg(feature = "telemetry")]
            {
                let (_, turn_id) = crate::trace::brain_ids();
                concord_telemetry::event!(gait_events::gait::events::v1::SandboxUnlockRequested {
                    source_record_id: format!("{}:{turn_id}", env.session_id),
                    gait_session_id: env.session_id.to_owned(),
                    turn_id,
                    item_count: items.len() as u32,
                });
            }
            for item in &mut items {
                item.resources = unlock_resources(&item.resource, &item.dimension, env.home);
            }
            let body = events::sandbox_unlock(&items);
            if let Err(error) =
                crate::turn::session_log::SessionLog::refuse_repeated_item_ids(&body)
            {
                // A request whose items repeat an id is unanswerable: the turn
                // fails with that reason and nothing is appended.
                return Ok(TurnResult::Failed {
                    ended: "error".into(),
                    message: error.to_string(),
                    code: None,
                    class: None,
                });
            }
            env.emitter.record(body)?;
            persist.commit(&build_trace_message(
                &format!("session({}): unlock", env.session_id),
                &TraceTrailers {
                    phase: "unlock".to_string(),
                    codebase: env.codebase_path.display().to_string(),
                    codebase_hash: env.codebase_hash.to_string(),
                    ..Default::default()
                },
            ))?;
            post_turn(env, "unlock", state.final_step_index + 1, None);
            Ok(TurnResult::SandboxUnlock { items })
        }

        StepOutcome::Cancelled => {
            env.emitter.record(events::cancellation_signal(None))?;
            persist.commit(&build_trace_message(
                &format!("session({}): cancelled", env.session_id),
                &TraceTrailers {
                    phase: "cancelled".to_string(),
                    codebase: env.codebase_path.display().to_string(),
                    codebase_hash: env.codebase_hash.to_string(),
                    ..Default::default()
                },
            ))?;
            // Inconsistency preserved verbatim (per plan Global Constraints):
            // cancellation commits but skips post_turn. Normalizing this is
            // Stage 6, explicitly out of scope here.
            Ok(TurnResult::Cancelled)
        }

        StepOutcome::Fail(err) => {
            // No event, no commit, no post_turn — preserved.
            // Now a typed outcome instead of a bare Err: the turn still counts
            // as failed (exit 1), but `ended` carries the reason on stdout.
            let facts = coded_error::facts_anyhow(&err);
            let (code, class) = if facts.code == coded_error::UNKNOWN_CODE {
                (None, None)
            } else {
                (
                    Some(facts.code.to_string()),
                    Some(facts.class.as_str().to_string()),
                )
            };
            Ok(TurnResult::Failed {
                ended: "error".into(),
                message: err.to_string(),
                code,
                class,
            })
        }

        StepOutcome::MaxSteps { max_iter } => {
            if persist.is_unsealed() {
                let events_snap = env.ingestor.events().unwrap_or_default();
                let already_d =
                    crate::turn::completion_poll::surfaced_process_idempotency_keys(&events_snap);
                let pending_d = crate::turn::completion_poll::pending_process_completions(
                    env.gait_dir,
                    env.session_id,
                    &already_d,
                );
                let already_a =
                    crate::turn::completion_poll::surfaced_agent_idempotency_keys(&events_snap);
                let pending_a = crate::turn::completion_poll::pending_agent_completions(
                    env.gait_dir,
                    env.session_id,
                    &already_a,
                );
                let has_pending = !pending_d.is_empty() || !pending_a.is_empty();
                if has_pending {
                    for c in pending_d.iter().chain(pending_a.iter()) {
                        let _ = env.emitter.record(c.body());
                    }
                    persist.commit_swallow(&format!(
                        "session({}): final-drain completions",
                        env.session_id
                    ));
                    crate::launch::spawn_wake(&crate::session::completion::WakeRequest {
                        gait_dir: std::path::PathBuf::from(env.gait_dir),
                        parent_session: env.session_id.to_string(),
                    });
                }
            }
            Ok(TurnResult::Failed {
                ended: "max_steps".into(),
                message: format!("reached max steps ({max_iter}) without completion"),
                code: None,
                class: None,
            })
        }
    }
}

/// Fire every hook's `post_turn`, building the shared `HookContext` fields
/// once. `final_response` is only set on the `Done` path (matches today's
/// `..Default::default()` epilogues, which leave it empty otherwise).
fn post_turn(
    env: &TurnEnv<'_>,
    turn_outcome: &str,
    step_count: usize,
    final_response: Option<String>,
) {
    let ctx = HookContext {
        event: "post_turn".to_string(),
        session_id: env.session_id.to_string(),
        gait_dir: env.gait_dir.to_path_buf(),
        codebase: env.codebase_path.to_path_buf(),
        system_prompt: env.system_prompt.to_string(),
        step_count,
        turn_outcome: turn_outcome.to_string(),
        final_response: final_response.unwrap_or_default(),
        ..Default::default()
    };
    for h in env.hooks {
        h.post_turn(&ctx, env.emitter);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::checkpoint::MockCheckpointRepo;
    use crate::git::trace::TraceRepo;
    use crate::git::Repos;
    use crate::session::Ingestor;
    use crate::session::Session;
    use crate::types::Hook;
    use gait_provider::provider::{ChunkStream, Provider, ProviderError, StreamChunk};
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    struct NoopProvider;
    #[async_trait::async_trait]
    impl Provider for NoopProvider {
        fn model_id(&self) -> &str {
            "noop"
        }
        fn base_url(&self) -> &str {
            ""
        }
        async fn stream(
            &self,
            _system: &str,
            _messages: &[crate::types::Message],
            _tools: &[Arc<dyn crate::types::Tool>],
            _params: &crate::config::LlmParamsConfig,
            _tail_context: Option<&str>,
        ) -> Result<ChunkStream, ProviderError> {
            let _ = StreamChunk::Done;
            Err(ProviderError::Other("unused in finalize tests".into()))
        }
    }

    /// Spy `TraceRepo` recording every `commit_session` message.
    struct SpyTrace {
        commits: Mutex<Vec<String>>,
    }
    impl SpyTrace {
        fn new() -> Self {
            Self {
                commits: Mutex::new(Vec::new()),
            }
        }
        fn commits(&self) -> Vec<String> {
            self.commits.lock().unwrap().clone()
        }
    }
    impl TraceRepo for SpyTrace {
        fn init_workspace(&self, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn create_session_worktree(&self, _: &Path, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn commit_session(&self, _: &Path, _: &str, message: &str) -> anyhow::Result<()> {
            self.commits.lock().unwrap().push(message.to_string());
            Ok(())
        }
        fn list_active_sessions(&self, _: &Path) -> anyhow::Result<Vec<String>> {
            Ok(vec![])
        }
        fn finish_session(&self, _: &Path, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn create_branch_worktree(
            &self,
            _: &Path,
            _: &str,
            _: &str,
            _: &Path,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn remove_branch_worktree(&self, _: &Path, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn merge_branch_ff(&self, _: &Path, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn discard_session(&self, _gait_dir: &Path, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Spy `Hook` recording every `post_turn` outcome string.
    struct SpyHook {
        outcomes: Mutex<Vec<String>>,
    }
    impl SpyHook {
        fn new() -> Self {
            Self {
                outcomes: Mutex::new(Vec::new()),
            }
        }
        fn outcomes(&self) -> Vec<String> {
            self.outcomes.lock().unwrap().clone()
        }
    }
    #[async_trait::async_trait]
    impl Hook for SpyHook {
        fn post_turn(&self, ctx: &HookContext, _rec: &dyn crate::types::Rec) {
            self.outcomes.lock().unwrap().push(ctx.turn_outcome.clone());
        }
    }

    /// Everything a `finalize()` test needs, alive for the whole test body.
    struct Fixture {
        _ws: tempfile::TempDir,
        home: Option<std::path::PathBuf>,
        session: Session,
        emitter: crate::Recorder,
        ingestor: Ingestor,
        provider: Arc<dyn Provider>,
        hooks: Vec<Box<dyn Hook>>,
        sandbox_cfg: crate::config::SandboxConfig,
        deny: Vec<String>,
        processes: Vec<(String, i32, bool, String)>,
        system_prompt: String,
        codebase_hash: String,
        llm_params: crate::config::LlmParamsConfig,
        effective_allow: Vec<String>,
        model: String,
        mcp_registry: Vec<crate::config::McpToolDef>,
        mcp_clients: crate::profile::McpClients,
        plugin_registry: Vec<crate::config::WasmPluginDef>,
        result_schema: Option<serde_json::Value>,
        spy_hook: Arc<SpyHook>,
        trace: Arc<SpyTrace>,
    }

    fn fixture() -> Fixture {
        let ws = tempfile::TempDir::new().unwrap();
        let session_id = "sfin01".to_string();
        let trace = Arc::new(SpyTrace::new());
        let repos = Repos {
            codebase: Arc::new(crate::git::codebase::GitCodebaseRepo),
            traces: trace.clone(),
            checkpoints: Arc::new(MockCheckpointRepo::new()),
        };
        let session = Session {
            id: session_id.clone(),
            gait_dir: ws.path().to_path_buf(),
            codebase_path: ws.path().to_path_buf(),
            assigned_by: None,
            repos,
        };
        let spy_hook = Arc::new(SpyHook::new());
        let hooks: Vec<Box<dyn Hook>> = vec![Box::new(SpyHookHandle(spy_hook.clone()))];
        let home = ws.path().join("fixture-home");
        Fixture {
            _ws: ws,
            home: Some(home),
            session,
            emitter: crate::Recorder::buffering(),
            ingestor: Ingestor::from_shared(Arc::new(Mutex::new(Vec::new()))),
            provider: Arc::new(NoopProvider),
            hooks,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            deny: vec![],
            processes: vec![],
            system_prompt: "sys".to_string(),
            codebase_hash: "deadbeef".to_string(),
            llm_params: crate::config::LlmParamsConfig::default(),
            effective_allow: vec![],
            model: "test/model".to_string(),
            mcp_registry: vec![],
            mcp_clients: Default::default(),
            plugin_registry: vec![],
            result_schema: None,
            spy_hook,
            trace,
        }
    }

    /// `Hook` isn't `Clone`, so the fixture holds an `Arc<SpyHook>` for
    /// assertions and hands `finalize` a thin forwarding handle.
    struct SpyHookHandle(Arc<SpyHook>);
    #[async_trait::async_trait]
    impl Hook for SpyHookHandle {
        fn post_turn(&self, ctx: &HookContext, rec: &dyn crate::types::Rec) {
            self.0.post_turn(ctx, rec);
        }
    }

    fn env_from<'a>(fx: &'a Fixture) -> TurnEnv<'a> {
        TurnEnv {
            session: &fx.session,
            emitter: &fx.emitter,
            repos: &fx.session.repos,
            gait_dir: &fx.session.gait_dir,
            codebase_path: &fx.session.codebase_path,
            session_id: &fx.session.id,
            provider: &fx.provider,
            hooks: &fx.hooks,
            sandbox_cfg: &fx.sandbox_cfg,
            sandbox_on: false,
            cancel: None,
            deny: &fx.deny,
            preview_policy: crate::config::PreviewPolicy::default(),
            auto: true,
            processes: &fx.processes,
            ingestor: &fx.ingestor,
            system_prompt: &fx.system_prompt,
            codebase_hash: &fx.codebase_hash,
            codebase_dirty: false,
            llm_params: &fx.llm_params,
            context_policy: crate::profile::ContextPolicy::TEST,
            effective_allow: &fx.effective_allow,
            classify_policy: None,
            classifier: &crate::turn::execute::DisabledClassifier,
            relay: None,
            model: &fx.model,
            inference: "",
            mcp_registry: &fx.mcp_registry,
            mcp_clients: &fx.mcp_clients,
            plugin_registry: &fx.plugin_registry,
            result_schema: &fx.result_schema,
            home: fx.home.as_deref(),
        }
    }

    fn unsealed<'a>(fx: &'a Fixture) -> Persistence<'a> {
        Persistence::Unsealed {
            repos: &fx.session.repos,
            gait_dir: &fx.session.gait_dir,
            session_id: &fx.session.id,
            codebase_path: &fx.session.codebase_path,
        }
    }

    #[tokio::test]
    async fn finalize_done_leaves_durable_epilogue_to_spine_and_posts_done() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Done {
                message: "all done".into(),
                result: None,
                implicit: true,
            },
        )
        .await
        .expect("Done must finalize successfully");

        assert!(matches!(result, TurnResult::Done { message, .. } if message == "all done"));
        assert_eq!(fx.spy_hook.outcomes(), vec!["done".to_string()]);
        assert!(
            fx.trace.commits().is_empty(),
            "brain must not commit the durable epilogue"
        );
        assert!(
            fx.emitter.take_buffer().is_empty(),
            "brain must not emit durable lifecycle events"
        );
    }

    #[tokio::test]
    async fn finalize_permissions_commits_no_terminal_event_and_posts_permissions() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Pause(PauseKind::Permissions),
        )
        .await
        .unwrap();
        assert!(matches!(result, TurnResult::Permissions));
        assert_eq!(fx.spy_hook.outcomes(), vec!["permissions".to_string()]);
        assert_eq!(
            fx.trace.commits(),
            vec![format!(
                "session(sfin01): permissions\n\nPhase: permissions\nCodebase: {}\nCodebase-Hash: deadbeef",
                fx.session.codebase_path.display()
            )]
        );
        assert!(
            fx.emitter.take_buffer().is_empty(),
            "finalize itself emits no event for Permissions — the caller already did"
        );
    }

    #[tokio::test]
    async fn finalize_clarify_commits_and_posts_clarify_no_terminal_event() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        let items = vec![pb::ClarifyItem {
            id: "i1".into(),
            content: "q?".into(),
            why: "why".into(),
            kind: pb::ClarifyKind::Is as i32,
            options: vec![],
        }];

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Pause(PauseKind::Clarify(items.clone())),
        )
        .await
        .unwrap();
        assert!(matches!(result, TurnResult::Clarify { .. }));
        assert_eq!(fx.spy_hook.outcomes(), vec!["clarify".to_string()]);
        assert_eq!(
            fx.trace.commits(),
            vec![format!(
                "session(sfin01): clarify\n\nPhase: clarify\nCodebase: {}\nCodebase-Hash: deadbeef",
                fx.session.codebase_path.display()
            )]
        );
        assert!(fx.emitter.take_buffer().is_empty());
    }

    #[tokio::test]
    async fn finalize_inform_commits_and_posts_inform_no_terminal_event() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        let items = vec![pb::InformItem {
            id: "i1".into(),
            content: "fyi".into(),
            context: None,
        }];

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Pause(PauseKind::Inform(items.clone())),
        )
        .await
        .unwrap();
        assert!(matches!(result, TurnResult::Inform { .. }));
        assert_eq!(fx.spy_hook.outcomes(), vec!["inform".to_string()]);
        assert_eq!(
            fx.trace.commits(),
            vec![format!(
                "session(sfin01): inform\n\nPhase: inform\nCodebase: {}\nCodebase-Hash: deadbeef",
                fx.session.codebase_path.display()
            )]
        );
        assert!(fx.emitter.take_buffer().is_empty());
    }

    #[tokio::test]
    async fn finalize_refuses_an_unlock_request_with_a_repeated_item_id() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        let item = || pb::SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "shell".into(),
            resource: "/x".into(),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec![],
        };
        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Pause(PauseKind::SandboxUnlock(vec![item(), item()])),
        )
        .await
        .unwrap();
        match result {
            TurnResult::Failed { ended, message, .. } => {
                assert_eq!(ended, "error");
                assert!(message.contains("repeat an id"), "{message}");
            }
            other => panic!("expected a failed turn, got {other:?}"),
        }
        assert_eq!(
            fx.emitter.take_buffer().len(),
            0,
            "no unlock request is recorded"
        );
    }

    #[tokio::test]
    async fn finalize_unlock_emits_event_commits_and_posts_unlock() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        let items = vec![pb::SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "shell".into(),
            resource: "/x".into(),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec![],
        }];

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Pause(PauseKind::SandboxUnlock(items.clone())),
        )
        .await
        .unwrap();
        assert!(matches!(result, TurnResult::SandboxUnlock { .. }));
        assert_eq!(fx.spy_hook.outcomes(), vec!["unlock".to_string()]);
        assert_eq!(
            fx.trace.commits(),
            vec![format!(
                "session(sfin01): unlock\n\nPhase: unlock\nCodebase: {}\nCodebase-Hash: deadbeef",
                fx.session.codebase_path.display()
            )]
        );
        assert_eq!(fx.emitter.take_buffer().len(), 1, "unlock event recorded");
    }

    #[tokio::test]
    async fn a_recorded_unlock_item_carries_its_resources() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        // The emitter leaves `resources` empty; finalize fills it once, and
        // the same vector goes to both the recorded event and the result.
        let items = vec![pb::SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "write".into(),
            resource: format!("{}/proj/src/main.rs", fx.session.codebase_path.display()),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec![],
        }];
        let resource = items[0].resource.clone();

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Pause(PauseKind::SandboxUnlock(items)),
        )
        .await
        .unwrap();
        let TurnResult::SandboxUnlock { items } = result else {
            panic!("expected SandboxUnlock");
        };
        let home = fx.home.as_deref().unwrap();
        let expected = vec![
            format!("{}/proj", home.parent().unwrap().display()),
            format!("{}/proj/src", home.parent().unwrap().display()),
            resource,
        ];
        assert_eq!(items[0].resources, expected);
        let recorded = fx.emitter.take_buffer();
        assert_eq!(recorded.len(), 1);
        let payload = match recorded[0].body.as_ref() {
            Some(pb::event::Body::Payload(p)) => p,
            other => panic!("expected payload, got {other:?}"),
        };
        match payload.kind.as_ref() {
            // Same resources on the recorded event as on the result.
            Some(pb::payload::Kind::SandboxUnlock(u)) => {
                assert_eq!(u.items[0].resources, expected)
            }
            other => panic!("expected sandbox_unlock event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn finalize_cancelled_emits_event_commits_but_skips_post_turn() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));

        let result = finalize(&env, &mut state, &persist, StepOutcome::Cancelled)
            .await
            .unwrap();
        assert!(matches!(result, TurnResult::Cancelled));
        assert!(
            fx.spy_hook.outcomes().is_empty(),
            "Cancelled skips post_turn today — preserved inconsistency"
        );
        assert_eq!(
            fx.emitter.take_buffer().len(),
            1,
            "cancellation_signal event recorded"
        );
        assert_eq!(
            fx.trace.commits(),
            vec![format!(
                "session(sfin01): cancelled\n\nPhase: cancelled\nCodebase: {}\nCodebase-Hash: deadbeef",
                fx.session.codebase_path.display()
            )]
        );
    }

    #[tokio::test]
    async fn finalize_fail_returns_typed_failed() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Fail(anyhow::anyhow!("stream error: boom")),
        )
        .await
        .expect("Fail now returns Ok(Failed), not Err");
        assert!(
            matches!(&result, TurnResult::Failed { ended, message, .. }
                if ended == "error" && message.contains("boom")),
            "expected Ok(Failed{{error, message contains boom}}), got: {result:?}"
        );
        assert!(fx.spy_hook.outcomes().is_empty());
        assert!(fx.emitter.take_buffer().is_empty());
    }

    #[tokio::test]
    async fn finalize_max_steps_returns_typed_failed() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));

        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::MaxSteps { max_iter: 100 },
        )
        .await
        .expect("MaxSteps now returns Ok(Failed), not Err");
        assert!(
            matches!(&result, TurnResult::Failed { ended, message, .. }
                if ended == "max_steps" && message.contains("max steps (100)")),
            "expected Ok(Failed{{max_steps, max steps (100)}}), got: {result:?}"
        );
        assert!(fx.spy_hook.outcomes().is_empty());
        // No pending process/agent completions in this fixture (empty ingestor,
        // no processes.jsonl) — the drain body is a no-op, so no commit either.
    }

    #[tokio::test]
    async fn provider_failure_keeps_code_and_class_in_failed_result() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        let typed = ProviderError::Overloaded;
        let error = coded_error::attach(anyhow::anyhow!("provider overloaded"), &typed);
        let result = finalize(&env, &mut state, &persist, StepOutcome::Fail(error))
            .await
            .unwrap();
        match result {
            TurnResult::Failed { code, class, .. } => {
                assert_eq!(code.as_deref(), Some("gait.provider.overloaded"));
                assert_eq!(class.as_deref(), Some("infrastructure"));
            }
            other => panic!("expected failed result, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn uncoded_failure_has_no_code() {
        let fx = fixture();
        let env = env_from(&fx);
        let persist = unsealed(&fx);
        let mut state = TurnState::new(&crate::profile::ResolvedProfile::for_test(
            fx.provider.clone(),
            vec![],
            vec![],
            vec![],
        ));
        let result = finalize(
            &env,
            &mut state,
            &persist,
            StepOutcome::Fail(anyhow::anyhow!("plain failure")),
        )
        .await
        .unwrap();
        match result {
            TurnResult::Failed { code, class, .. } => {
                assert_eq!(code, None);
                assert_eq!(class, None);
            }
            other => panic!("expected failed result, got {other:?}"),
        }
    }
}

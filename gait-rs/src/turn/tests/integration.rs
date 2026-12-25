use super::super::*;
use crate::git::trace::{GitTraceRepo, TraceRepo};
use crate::proto::wire;
use crate::session::log::read_events;
use crate::test_utils::init_git_repo;
use crate::tools::StructuredDoneTool;
use crate::types::ToolDef;
use async_stream::stream;
use gait_provider::provider::Provider;
use gait_provider::provider::ProviderError;
use gait_provider::provider::StreamChunk;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

/// Bridges old per-field test call sites to the new run_turn(&Session, ResolvedProfile, TurnInput).
#[allow(clippy::too_many_arguments)]
async fn run_turn_test_call(
    gait_dir: std::path::PathBuf,
    codebase_path: std::path::PathBuf,
    session_id: String,
    provider: std::sync::Arc<dyn Provider>,
    tools: Vec<Arc<dyn Tool>>,
    allow: Vec<String>,
    deny: Vec<String>,
    input: TurnInput,
    repos: crate::git::Repos,
) -> anyhow::Result<TurnResult> {
    let session = crate::session::Session {
        id: session_id,
        gait_dir,
        codebase_path,
        assigned_by: None,
        repos,
    };
    let caps = crate::profile::ResolvedProfile::for_test(provider, tools, allow, deny);
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    run_turn(&session, &emitter, caps, input).await
}

/// Like [`run_turn_test_call`], but first appends a `user_turn` (Phase 4
/// Option A: the caller owns input, `run_turn` folds). For tests that assert
/// the `user_turn` lands in the transcript.
#[allow(clippy::too_many_arguments)]
async fn run_turn_test_call_seeded(
    gait_dir: std::path::PathBuf,
    codebase_path: std::path::PathBuf,
    session_id: String,
    provider: std::sync::Arc<dyn Provider>,
    tools: Vec<Arc<dyn Tool>>,
    allow: Vec<String>,
    deny: Vec<String>,
    task: &str,
    input: TurnInput,
    repos: crate::git::Repos,
) -> anyhow::Result<TurnResult> {
    let session = crate::session::Session {
        id: session_id,
        gait_dir,
        codebase_path,
        assigned_by: None,
        repos,
    };
    let caps = crate::profile::ResolvedProfile::for_test(provider, tools, allow, deny);
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    session
        .repos
        .traces
        .create_session_worktree(&session.gait_dir, &session.id)?;
    // create_session_worktree's orphan tree starts empty -- the nested
    // sessions/<id>/ dir (see crate::session::live) doesn't exist until the
    // session's first write. run_turn's own setup (init_session) would
    // normally create it, but this helper writes user_turn events directly
    // via emitter.record() BEFORE run_turn runs, so it must create the
    // directory itself first.
    std::fs::create_dir_all(
        crate::session::live::log_path(&session.gait_dir, &session.id)
            .parent()
            .unwrap(),
    )?;
    for body in crate::embed::user_turn_events(&session.repos, &session.codebase_path, task.into())
    {
        emitter.record(body)?;
    }
    run_turn(&session, &emitter, caps, input).await
}

#[tokio::test]
async fn dispatcher_native_map_shares_real_instance_identity_with_state_tools() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session = crate::session::Session {
        id: "sidentity1".into(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos: crate::git::Repos::production(),
    };
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
        steps: Arc::new(vec![]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });
    let read = crate::tools::ReadTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session.id.clone(),
    ));
    let caps = crate::profile::ResolvedProfile::for_test(
        provider,
        // Include a reserved-name tool (AnnotateTool, name "annotate") so the
        // construction-time filter is non-vacuously exercised below -- with
        // only `read` present, the "reserved names absent" assertion would
        // trivially pass regardless of whether the filter actually works.
        vec![read.arced(), crate::tools::AnnotateTool::new().arced()],
        vec!["read".into()],
        vec![],
    );
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    let state = crate::turn::setup::build_test_turn_state(
        &session,
        &emitter,
        caps,
        TurnInput {
            auto: true,
            max_iter: Some(1),
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        None,
    )
    .await
    .unwrap();
    let read_in_state = state.tools.iter().find(|t| t.name() == "read").unwrap();
    let resolved = state.capability_dispatcher.native_tool_arc("read").unwrap();
    assert!(Arc::ptr_eq(read_in_state, &resolved));
    assert!(
        state.tools.iter().any(|t| t.name() == "annotate"),
        "annotate must be present in state.tools for this test to actually \
         exercise the construction-time reserved-name filter below"
    );
    for reserved in [
        "code",
        "output",
        "structured_done",
        "clarify",
        "inform",
        "enable",
        "annotate",
        "prune",
    ] {
        assert!(state
            .capability_dispatcher
            .native_tool_arc(reserved)
            .is_none());
    }
}

/// Task 6b: `turn::setup` (and everything it transitively calls, notably
/// `turn::prompt::build_dynamic_system_prompt`) must build and run cleanly
/// under `--no-default-features --features min` — no unconditional reference
/// to an `mcp`/`code-mode`-gated type anywhere on this path. This test itself
/// is feature-agnostic; what makes it meaningful is running it under `min`
/// (see Step 3/5 of the task brief): if any call site on this path still
/// references a gated type unconditionally, the whole crate fails to
/// *compile* under `min`, so this test (and every other test) never even
/// gets to run.
#[tokio::test]
async fn min_turn_setup_never_touches_extension_types() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session = crate::session::Session {
        id: "sminsetup1".into(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos: crate::git::Repos::production(),
    };
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
        steps: Arc::new(vec![]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });
    let caps = crate::profile::ResolvedProfile::for_test(provider, vec![], vec![], vec![]);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    let outcome = crate::turn::setup::build_test_turn_state(
        &session,
        &emitter,
        caps,
        TurnInput {
            auto: true,
            max_iter: Some(1),
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        None,
    )
    .await;
    assert!(outcome.is_ok());
}

/// Task 7: `finish_after_resume`'s catalog-entry construction (`turn::setup`,
/// not `build_dynamic_system_prompt`/`build_loadable_catalog` themselves,
/// which stay unmodified) must list a real skill in every build but only
/// list an MCP server entry when the `mcp` feature is on. `mcp_registry` is
/// set directly on the `ResolvedProfile` fixture (bypassing the real
/// `Profile::resolve` MCP-discovery step that Task 6a already gates) so this
/// exercises `turn::setup`'s own gating from Step 4, not just the upstream
/// emptiness `ResolvedProfile::resolve` would otherwise supply under `min`.
#[tokio::test]
async fn min_dynamic_catalog_lists_skills_but_not_mcp() {
    use crate::types::LoadableKind;

    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session = crate::session::Session {
        id: "smincat001".into(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos: crate::git::Repos::production(),
    };
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider {
        steps: Arc::new(vec![]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });
    let skill = crate::config::SkillDef {
        name: "tdd".into(),
        description: "test-driven workflow".into(),
        content: "TDD skill content".into(),
        enabled: false,
        model_invocable: true,
    };
    let caps = crate::profile::ResolvedProfile::for_test(provider, vec![], vec![], vec![]);
    let caps = crate::profile::ResolvedProfile {
        skill_registry: vec![skill],
        mcp_registry: vec![crate::config::McpToolDef {
            server_name: "slack".into(),
            name: "send".into(),
            description: "post to Slack".into(),
            schema: serde_json::json!({}),
            output_schema: None,
        }],
        agent_whitelist: crate::registry::AgentWhitelist::wildcard(),
        ..caps
    };
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    let state = crate::turn::setup::build_test_turn_state(
        &session,
        &emitter,
        caps,
        TurnInput {
            auto: true,
            max_iter: Some(1),
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        None,
    )
    .await
    .unwrap();

    assert!(
        state
            .entries
            .iter()
            .any(|e| e.kind == LoadableKind::Skill && e.name == "tdd"),
        "skill entry must be present in every build: {:?}",
        state.entries
    );
    #[cfg(not(feature = "mcp"))]
    assert!(
        !state.entries.iter().any(|e| e.kind == LoadableKind::Mcp),
        "min build must not surface an MCP loadable entry: {:?}",
        state.entries
    );
    #[cfg(feature = "mcp")]
    assert!(
        state.entries.iter().any(|e| e.kind == LoadableKind::Mcp),
        "full build should still surface the MCP loadable entry: {:?}",
        state.entries
    );
}

struct MockProvider {
    responses: Arc<Vec<Vec<StreamChunk>>>,
    call_idx: Arc<AtomicUsize>,
    captured_messages: Arc<std::sync::Mutex<Vec<Vec<Message>>>>,
}

impl Default for MockProvider {
    fn default() -> Self {
        Self {
            responses: Arc::new(vec![]),
            call_idx: Arc::new(AtomicUsize::new(0)),
            captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }
}

#[async_trait::async_trait]
impl Provider for MockProvider {
    fn model_id(&self) -> &str {
        "mock"
    }
    fn base_url(&self) -> &str {
        ""
    }

    async fn stream(
        &self,
        _system: &str,
        messages: &[Message],
        _tools: &[Arc<dyn Tool>],
        _params: &crate::config::LlmParamsConfig,
        _tail_context: Option<&str>,
    ) -> Result<
        std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<StreamChunk, ProviderError>> + Send>,
        >,
        ProviderError,
    > {
        let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
        // Capture the messages for inspection by the test
        self.captured_messages
            .lock()
            .unwrap()
            .push(messages.to_vec());
        let chunks = self.responses.get(idx).map(|v| v.as_slice()).unwrap_or(&[]);
        let chunks_vec: Vec<StreamChunk> = chunks.to_vec();
        Ok(Box::pin(stream! {
            for c in chunks_vec { yield Ok(c); }
        }))
    }
}

/// One step in a scripted provider response. A `text` step produces a
/// text-only response (turn complete after this). The test must provide
/// enough steps to satisfy the model's stream loop.
#[derive(Debug, Clone)]
enum FakeStep {
    Text(String),
}

impl FakeStep {
    fn text(s: &str) -> Self {
        FakeStep::Text(s.into())
    }
}

/// Scripted provider that returns a deterministic sequence of steps.
/// Each `text` step is one model call (text → Done).
/// The test must provide enough steps to satisfy the model's stream loop.
struct FakeProvider {
    steps: Arc<Vec<FakeStep>>,
    call_idx: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Provider for FakeProvider {
    fn model_id(&self) -> &str {
        "fake"
    }
    fn base_url(&self) -> &str {
        ""
    }

    async fn stream(
        &self,
        _system: &str,
        _messages: &[Message],
        _tools: &[Arc<dyn Tool>],
        _params: &crate::config::LlmParamsConfig,
        _tail_context: Option<&str>,
    ) -> Result<
        std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<StreamChunk, ProviderError>> + Send>,
        >,
        ProviderError,
    > {
        let idx = self.call_idx.fetch_add(1, Ordering::SeqCst);
        let step = self
            .steps
            .get(idx)
            .cloned()
            .unwrap_or(FakeStep::Text("".into()));
        let chunks: Vec<StreamChunk> = match step {
            FakeStep::Text(s) => vec![StreamChunk::Text(s), StreamChunk::Done],
        };
        Ok(Box::pin(stream! {
            for c in chunks { yield Ok(c); }
        }))
    }
}

/// Helper to create a MockProvider with message capture
type MockProviderParts = (Arc<MockProvider>, Arc<std::sync::Mutex<Vec<Vec<Message>>>>);

fn make_mock_provider(responses: Vec<Vec<StreamChunk>>) -> MockProviderParts {
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = Arc::new(MockProvider {
        responses: Arc::new(responses),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: captured.clone(),
    });
    (provider, captured)
}

/// Helper to create a ResolvedProfile with verified_goal and result_schema
fn make_resolved_profile_with_verifier(
    provider: std::sync::Arc<dyn Provider>,
    tools: Vec<Arc<dyn Tool>>,
    allow: Vec<String>,
    deny: Vec<String>,
    verified_goal: Option<String>,
    result_schema: Option<serde_json::Value>,
) -> crate::profile::ResolvedProfile {
    let mut caps = crate::profile::ResolvedProfile::for_test_with_schema(
        provider,
        tools,
        allow,
        deny,
        result_schema,
    );
    caps.verified_goal = verified_goal;
    caps
}

/// Helper to run a turn with a pre-built ResolvedProfile
#[allow(clippy::too_many_arguments)]
async fn run_turn_test_call_with_profile(
    gait_dir: std::path::PathBuf,
    codebase_path: std::path::PathBuf,
    session_id: String,
    caps: crate::profile::ResolvedProfile,
    input: TurnInput,
    repos: crate::git::Repos,
) -> anyhow::Result<TurnResult> {
    let session = crate::session::Session {
        id: session_id,
        gait_dir,
        codebase_path,
        assigned_by: None,
        repos,
    };
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    run_turn(&session, &emitter, caps, input).await
}

#[tokio::test]
async fn run_turn_writes_brain_events_without_coordinator_lifecycle() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    // Codebase dir (can be same as gait_dir for test)
    let codebase = ws.path().to_path_buf();

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            // Step 1: call the read tool
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc1".into(),
                    tool_name: "read".into(),
                    args: serde_json::json!({ "file_path": "README.md" }),
                },
                StreamChunk::Done,
            ],
            // Step 2: final text response
            vec![
                StreamChunk::Text("Task complete.".into()),
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let read_tool = ToolDef {
        name: "read".into(),
        description: "read a file".into(),
        parameters: serde_json::json!({ "type": "object" }),
        execute: Box::new(|_args| {
            Box::pin(async move { Ok(serde_json::Value::String("file contents".into())) })
        }),
        permission: None,
    };

    run_turn_test_call_seeded(
        ws.path().to_path_buf(),
        codebase,
        "stest001".into(),
        provider,
        vec![Arc::new(read_tool)],
        vec!["read".into()],
        vec![],
        "do the thing",
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Verify transcript has expected events
    let tx_path = crate::session::live::log_path(ws.path(), "stest001");
    let events = read_events(&tx_path).unwrap();
    let types: Vec<&str> = events
        .iter()
        .map(|e| match event_kind(e) {
            Some(payload::Kind::SessionStart(_)) => "session_start",
            Some(payload::Kind::UserText(_)) => "user_turn",
            Some(payload::Kind::ToolCall(_)) => "tool_call",
            Some(payload::Kind::ToolResult(_)) => "tool_result",
            Some(payload::Kind::AssistantText(_)) => "assistant_text",
            Some(payload::Kind::RunComplete(_)) => "run_complete",
            _ => "other",
        })
        .collect();
    assert!(types.contains(&"session_start"), "got: {:?}", types);
    assert!(types.contains(&"user_turn"), "got: {:?}", types);
    assert!(types.contains(&"tool_call"), "got: {:?}", types);
    assert!(types.contains(&"tool_result"), "got: {:?}", types);
    assert!(
        !types.contains(&"run_complete"),
        "the brain primitive must leave durable lifecycle finalization to the coordinator: {types:?}"
    );
}

#[tokio::test]
async fn run_turn_brackets_each_step_with_llm_call_events() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let codebase = ws.path().to_path_buf();

    let provider = Arc::new(FakeProvider {
        steps: Arc::new(vec![FakeStep::text("done")]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });

    run_turn_test_call_seeded(
        ws.path().to_path_buf(),
        codebase,
        "stest-llm-events".into(),
        provider,
        vec![],
        vec![],
        vec![],
        "say hi",
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "stest-llm-events");
    let events = read_events(&tx_path).unwrap();
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match event_kind(e) {
            Some(payload::Kind::LlmCallStarted(_)) => "llm_call_started",
            Some(payload::Kind::LlmCallCompleted(_)) => "llm_call_completed",
            _ => "other",
        })
        .collect();
    let started_idx = kinds.iter().position(|k| *k == "llm_call_started");
    let completed_idx = kinds.iter().position(|k| *k == "llm_call_completed");
    assert!(
        started_idx.is_some() && completed_idx.is_some(),
        "expected one LlmCallStarted and one LlmCallCompleted, got: {:?}",
        kinds
    );
    assert!(
        started_idx.unwrap() < completed_idx.unwrap(),
        "LlmCallStarted must precede LlmCallCompleted, got: {:?}",
        kinds
    );

    let completed = events
        .iter()
        .find_map(|e| match event_kind(e) {
            Some(payload::Kind::LlmCallCompleted(c)) => Some(c),
            _ => None,
        })
        .unwrap();
    assert!(completed.had_text, "the fake provider yielded text");
    assert_eq!(completed.tool_call_count, 0);
}

#[tokio::test]
async fn output_tool_result_used_in_turn_result() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // output tool now exits immediately on ExecutionSignal::FinishTurn —
    // no second LLM call, no empty-text follow-up response.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "fixed the bug", "result": { "files": 2 }}),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let output_tool = StructuredDoneTool::new();

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest_out".into(),
        provider,
        vec![output_tool.arced()],
        vec![],
        vec![],
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    match result {
        crate::turn::TurnResult::Done {
            message, result, ..
        } => {
            assert_eq!(message, "fixed the bug");
            assert!(result.is_some());
        }
        other => panic!("expected structured done, got {other:?}"),
    }
}

#[tokio::test]
async fn output_tool_exempt_from_permission_gating() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // output tool now exits immediately on ExecutionSignal::FinishTurn.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "done" }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let output_tool = StructuredDoneTool::new();

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest_out2".into(),
        provider,
        vec![output_tool.arced()],
        vec![],
        vec![],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    assert!(
        matches!(result, crate::turn::TurnResult::Done { .. }),
        "output tool should complete the brain turn"
    );

    let tx_path = crate::session::live::log_path(ws.path(), "stest_out2");
    let events = read_events(&tx_path).unwrap();
    let has_permissions = events
        .iter()
        .any(|e| matches!(event_kind(e), Some(payload::Kind::Permissions(_))));
    assert!(
        !has_permissions,
        "output tool should not trigger permission gating"
    );
}

#[tokio::test]
async fn permission_gating_pauses_turn_in_non_auto_mode() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "shell".into(), // not in allow list
                args: serde_json::json!({ "cmd": "rm -rf /", "reason": "cleanup" }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest002".into(),
        provider,
        vec![],
        vec!["read".into()],
        vec![],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "stest002");
    let events = read_events(&tx_path).unwrap();
    let has_permissions = events
        .iter()
        .any(|e| matches!(event_kind(e), Some(payload::Kind::Permissions(_))));
    let has_turn_result = events
        .iter()
        .any(|e| matches!(event_kind(e), Some(payload::Kind::RunComplete(_))));
    assert!(has_permissions, "should have permissions event");
    assert!(
        !has_turn_result,
        "should NOT have turn_result — turn was paused"
    );
}

#[tokio::test]
async fn run_turn_returns_done_result_on_completion() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::Text("I finished the task.".into()),
            StreamChunk::Done,
        ]]),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sdone001".into(),
        provider,
        vec![],
        vec![],
        vec![],
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    assert!(
        matches!(result, TurnResult::Done { .. }),
        "expected Done, got: {:?}",
        result
    );
    if let TurnResult::Done { message, .. } = result {
        assert!(!message.is_empty(), "message should not be empty");
    }
}

#[tokio::test]
async fn run_turn_returns_permissions_when_paused() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({ "cmd": "ls", "reason": "listing" }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sperm001".into(),
        provider,
        vec![],
        vec![],
        vec![],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    assert!(
        matches!(result, TurnResult::Permissions),
        "expected Permissions, got: {:?}",
        result
    );
}

#[tokio::test]
async fn streaming_text_does_not_produce_extra_transcript_events() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::Text("hello ".into()),
            StreamChunk::Text("world".into()),
            StreamChunk::Done,
        ]]),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });

    run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sdelta01".into(),
        provider,
        vec![],
        vec![],
        vec![],
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "sdelta01");
    let events = read_events(&tx_path).unwrap();
    let text_events: Vec<_> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::AssistantText(a)) => Some(a),
            _ => None,
        })
        .collect();
    assert_eq!(text_events.len(), 1);
    assert_eq!(text_events[0].content, "hello world");
}

#[tokio::test]
async fn denied_tool_gets_blocked_result_without_prompting() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // MockProvider: step 1 = shell rm call, step 2 = output with summary
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc1".into(),
                    tool_name: "shell".into(),
                    args: serde_json::json!({ "cmd": "rm -rf /", "reason": "cleanup" }),
                },
                StreamChunk::Done,
            ],
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc2".into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({ "message": "blocked" }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));
    let output_tool = StructuredDoneTool::new();

    run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sdeny001".into(),
        provider,
        vec![shell_tool.arced(), output_tool.arced()],
        vec![],
        vec!["shell:rm *".to_string()],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "sdeny001");
    let events = read_events(&tx_path).unwrap();

    // Must have a PermissionDenied event for tc1's tool, and its ToolResult
    // must NOT contain the retired "[Blocked by config:" string convention.
    let permission_denied = events.iter().any(|e| {
        matches!(event_kind(e), Some(payload::Kind::PermissionDenied(pd))
        if pd.tool_name == "shell")
    });
    assert!(
        permission_denied,
        "expected PermissionDenied event; events: {:?}",
        events
    );
    let no_string_stamp = events.iter().all(|e| {
        !matches!(event_kind(e), Some(payload::Kind::ToolResult(tr))
        if tr.output.contains("Blocked by config"))
    });
    assert!(
        no_string_stamp,
        "the \"[Blocked by config:\" string convention should be retired; events: {:?}",
        events
    );

    // NO Permissions event should be emitted (deny is a hard floor, not a prompt)
    let has_permissions = events
        .iter()
        .any(|e| matches!(event_kind(e), Some(payload::Kind::Permissions(_))));
    assert!(
        !has_permissions,
        "deny should not trigger a Permissions event"
    );
}

#[tokio::test]
async fn deny_wins_when_tool_in_both_allow_and_deny() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc1".into(),
                    tool_name: "shell".into(),
                    args: serde_json::json!({ "cmd": "rm -rf /", "reason": "cleanup" }),
                },
                StreamChunk::Done,
            ],
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc2".into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({ "message": "blocked" }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));
    let output_tool = StructuredDoneTool::new();

    run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sdeny002".into(),
        provider,
        vec![shell_tool.arced(), output_tool.arced()],
        vec!["shell:rm *".to_string()],
        vec!["shell:rm *".to_string()],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "sdeny002");
    let events = read_events(&tx_path).unwrap();

    // Same assertions as the first deny test
    let permission_denied = events.iter().any(|e| {
        matches!(event_kind(e), Some(payload::Kind::PermissionDenied(pd))
        if pd.tool_name == "shell")
    });
    assert!(
        permission_denied,
        "expected PermissionDenied event even with allow match; events: {:?}",
        events
    );
    let no_string_stamp = events.iter().all(|e| {
        !matches!(event_kind(e), Some(payload::Kind::ToolResult(tr))
        if tr.output.contains("Blocked by config"))
    });
    assert!(
        no_string_stamp,
        "the \"[Blocked by config:\" string convention should be retired; events: {:?}",
        events
    );

    let has_permissions = events
        .iter()
        .any(|e| matches!(event_kind(e), Some(payload::Kind::Permissions(_))));
    assert!(
        !has_permissions,
        "deny-wins: should not trigger Permissions event"
    );
}

#[tokio::test]
async fn resume_recovers_from_crash_mid_tool_call() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let codebase = TempDir::new().unwrap();
    let session_id = "resume-crash-test";
    GitTraceRepo
        .create_session_worktree(ws.path(), session_id)
        .unwrap();
    let tx_path = crate::session::live::log_path(ws.path(), session_id);
    std::fs::create_dir_all(tx_path.parent().unwrap()).unwrap();

    // Pre-populate transcript: SessionStart + UserText + a ToolCall with NO
    // matching ToolResult — simulates gait crashing mid tool execution.
    wire::append(
        &tx_path,
        events::session_start(session_id.into(), None, None, false),
    )
    .unwrap();
    wire::append(&tx_path, events::user_text("run echo".into())).unwrap();
    wire::append(
        &tx_path,
        events::tool_call(
            "tc-crash-1".into(),
            "shell".into(),
            &serde_json::json!({"cmd": "echo hello"}),
        ),
    )
    .unwrap();

    let provider = Arc::new(FakeProvider {
        steps: Arc::new(vec![FakeStep::text("got it, retrying")]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        codebase.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![],
        vec![],
        vec![],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    assert!(
        matches!(result, TurnResult::Done { .. }),
        "expected Done, got: {:?}",
        result
    );

    let events = read_events(&tx_path).unwrap();
    let tool_results: Vec<_> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::ToolResult(tr)) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_results.len(),
        1,
        "expected exactly one synthesized ToolResult for the dangling call, got: {:?}",
        tool_results
    );
    assert_eq!(tool_results[0].call_id, "tc-crash-1");
    assert!(
        tool_results[0].output.contains("interrupted"),
        "expected an interrupted/failure marker, got: {}",
        tool_results[0].output
    );

    let tool_calls = events
        .iter()
        .filter(|e| matches!(event_kind(e), Some(payload::Kind::ToolCall(_))))
        .count();
    assert_eq!(
        tool_calls, 1,
        "must not blindly re-execute — only the original ToolCall should exist"
    );
}

/// Regression test: a crash mid parallel-tool-call batch must not leave a
/// dangling `tool_use` behind. Two ToolCalls are recorded (as `execute.rs`
/// does for concurrent tool calls) but only the FIRST gets a ToolResult
/// before gait "exits" — the LAST transcript event is a ToolResult, not a
/// ToolCall, so the naive "is the last event a dangling ToolCall" check
/// would miss this entirely and hand the provider an unmatched tool_use
/// (the "tool call result does not follow tool call" HTTP 400).
#[tokio::test]
async fn resume_recovers_from_crash_mid_parallel_batch() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let codebase = TempDir::new().unwrap();
    let session_id = "resume-crash-parallel-test";
    GitTraceRepo
        .create_session_worktree(ws.path(), session_id)
        .unwrap();
    let tx_path = crate::session::live::log_path(ws.path(), session_id);
    std::fs::create_dir_all(tx_path.parent().unwrap()).unwrap();

    // Pre-populate transcript: SessionStart + UserText + two ToolCalls
    // (a parallel batch) + a ToolResult for only the FIRST call. The second
    // call ("tc-crash-2") never got a result — gait exited mid-batch.
    wire::append(
        &tx_path,
        events::session_start(session_id.into(), None, None, false),
    )
    .unwrap();
    wire::append(&tx_path, events::user_text("run two things".into())).unwrap();
    wire::append(
        &tx_path,
        events::tool_call(
            "tc-crash-1".into(),
            "read".into(),
            &serde_json::json!({"file_path": "a.txt"}),
        ),
    )
    .unwrap();
    wire::append(
        &tx_path,
        events::tool_call(
            "tc-crash-2".into(),
            "read".into(),
            &serde_json::json!({"file_path": "b.txt"}),
        ),
    )
    .unwrap();
    wire::append(
        &tx_path,
        events::tool_result("tc-crash-1".into(), "content of a".into(), None, None),
    )
    .unwrap();

    let provider = Arc::new(FakeProvider {
        steps: Arc::new(vec![FakeStep::text("got it, retrying")]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        codebase.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![],
        vec![],
        vec![],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    assert!(
        matches!(result, TurnResult::Done { .. }),
        "expected Done, got: {:?}",
        result
    );

    let events = read_events(&tx_path).unwrap();
    let tool_results: Vec<_> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::ToolResult(tr)) => Some(tr),
            _ => None,
        })
        .collect();
    assert_eq!(
        tool_results.len(),
        2,
        "expected the original result plus one synthesized ToolResult for the dangling call, got: {:?}",
        tool_results
    );
    let synthesized = tool_results
        .iter()
        .find(|tr| tr.call_id == "tc-crash-2")
        .expect("must synthesize a ToolResult for the dangling second call");
    assert!(
        synthesized.output.contains("interrupted"),
        "expected an interrupted/failure marker, got: {}",
        synthesized.output
    );

    let tool_calls = events
        .iter()
        .filter(|e| matches!(event_kind(e), Some(payload::Kind::ToolCall(_))))
        .count();
    assert_eq!(
        tool_calls, 2,
        "must not blindly re-execute — only the original two ToolCalls should exist"
    );

    // The core regression: every tool_use in the reconstructed message list
    // must have a matching tool_result, or the provider would reject the
    // message list outright.
    let messages = crate::session::retrace::messages(&events).unwrap();
    let call_ids: Vec<String> = messages
        .iter()
        .flat_map(|m| match m {
            crate::types::Message::Assistant {
                content: crate::types::AssistantContent::Parts(parts),
                ..
            } => parts
                .iter()
                .filter_map(|p| match p {
                    crate::types::AssistantPart::ToolCall(tc) => Some(tc.tool_call_id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => vec![],
        })
        .collect();
    let result_ids: std::collections::HashSet<String> = messages
        .iter()
        .filter_map(|m| match m {
            crate::types::Message::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .map(|c| c.tool_call_id.clone())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    for id in &call_ids {
        assert!(
            result_ids.contains(id),
            "tool_use {id} has no matching tool_result in reconstructed messages: {:?}",
            messages
        );
    }
}

#[tokio::test]
async fn run_turn_persists_codebase_path_in_session_start() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // Build a SEPARATE codebase dir that is its own git repo with one commit
    let codebase_dir = TempDir::new().unwrap();
    {
        let repo = git2::Repository::init(codebase_dir.path()).unwrap();
        let mut cfg = repo.config().unwrap();
        cfg.set_str("user.name", "test").unwrap();
        cfg.set_str("user.email", "test@test.com").unwrap();
        std::fs::write(codebase_dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        let mut idx = repo.index().unwrap();
        idx.add_path(std::path::Path::new("main.rs")).unwrap();
        idx.write().unwrap();
        let tree_id = idx.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("test", "test@test.com").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
    }

    let session_id = "scbpath001";

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::Text("all done".into()),
            StreamChunk::Done,
        ]]),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });

    run_turn_test_call(
        ws.path().to_path_buf(),
        codebase_dir.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![],
        vec![],
        vec![],
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // After the turn, the log's SessionStart should carry codebase_path.
    use crate::session::read_session_meta;
    let meta = read_session_meta(ws.path(), session_id).unwrap();
    assert!(
        meta.codebase_path.is_some(),
        "codebase_path should be persisted in the log SessionStart"
    );
    assert_eq!(
        meta.codebase_path.as_deref(),
        Some(codebase_dir.path().to_string_lossy().as_ref()),
        "codebase_path value should match the input"
    );
}

#[tokio::test]
async fn load_skill_emits_toggle_event() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc1".into(),
                    tool_name: "enable".into(),
                    args: serde_json::json!({ "name": "tdd", "enabled": true }),
                },
                StreamChunk::Done,
            ],
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc2".into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({ "message": "done" }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let skill = crate::config::SkillDef {
        name: "tdd".into(),
        description: String::new(),
        content: "TDD skill content".into(),
        enabled: false,
        model_invocable: true,
    };
    let load_tool = crate::tools::LoadTool::new(vec![], vec![skill.clone()], vec![]);
    let output_tool = StructuredDoneTool::new();

    // Built via `for_test` for the tool/provider/permission wiring, then
    // `skill_registry`/`agent_whitelist` overridden directly: Phase 3's
    // catalog gate (finish_after_resume) only makes a skill visible/
    // toggle-able if it's actually present in `skill_registry`, same as the
    // live `Profile::resolve` path — the test's skill must flow through that
    // field, not just be embedded in the `LoadTool` instance, for the
    // enable() call to pass the visible-set enforcement in execute.rs.
    let caps = crate::profile::ResolvedProfile::for_test(
        provider,
        vec![Arc::new(load_tool), Arc::new(output_tool)],
        vec!["enable".into()],
        vec![],
    );
    let caps = crate::profile::ResolvedProfile {
        skill_registry: vec![skill],
        agent_whitelist: crate::registry::AgentWhitelist::wildcard(),
        ..caps
    };

    let session = crate::session::Session {
        id: "slogtgl01".into(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos: crate::git::Repos::production(),
    };
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    run_turn(
        &session,
        &emitter,
        caps,
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "slogtgl01");
    let events = crate::proto::wire::read_events(&tx_path).unwrap();
    let toggles: Vec<_> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::Toggle(t)) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(toggles.len(), 1, "exactly one Toggle event emitted");
    assert_eq!(toggles[0].name, "tdd");
    assert!(toggles[0].enabled, "Toggle enabled=true");
    use crate::proto::gait::log::v1::ToggleKind;
    assert_eq!(
        toggles[0].kind,
        ToggleKind::Skill as i32,
        "skill kind — not in mcp_registry"
    );
}

/// Phase 3 (scoped registry) default-deny, exercised end-to-end through a
/// full `run_turn`: a registered-but-not-whitelisted skill must not appear in
/// the visible set, so `enable()` on it must be a silent no-op (no `Toggle`
/// persisted) — mirrors `load_skill_emits_toggle_event` above but with the
/// default (empty) `AgentWhitelist` instead of the wildcard override.
#[tokio::test]
async fn enable_rejects_skill_outside_agent_whitelist() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc1".into(),
                    tool_name: "enable".into(),
                    args: serde_json::json!({ "name": "tdd", "enabled": true }),
                },
                StreamChunk::Done,
            ],
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc2".into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({ "message": "done" }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let skill = crate::config::SkillDef {
        name: "tdd".into(),
        description: String::new(),
        content: "TDD skill content".into(),
        enabled: false,
        model_invocable: true,
    };
    let load_tool = crate::tools::LoadTool::new(vec![], vec![skill.clone()], vec![]);
    let output_tool = StructuredDoneTool::new();

    let caps = crate::profile::ResolvedProfile::for_test(
        provider,
        vec![Arc::new(load_tool), Arc::new(output_tool)],
        vec!["enable".into()],
        vec![],
    );
    // `agent_whitelist` deliberately left at `for_test`'s wildcard default
    // overridden down to empty (default-deny) — the one field this test
    // exercises differently from `load_skill_emits_toggle_event`.
    let caps = crate::profile::ResolvedProfile {
        skill_registry: vec![skill],
        agent_whitelist: crate::registry::AgentWhitelist::default(),
        ..caps
    };

    let session = crate::session::Session {
        id: "sdenyskil1".into(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos: crate::git::Repos::production(),
    };
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    run_turn(
        &session,
        &emitter,
        caps,
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "sdenyskil1");
    let events = crate::proto::wire::read_events(&tx_path).unwrap();
    let toggles: Vec<_> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::Toggle(t)) => Some(t),
            _ => None,
        })
        .collect();
    assert!(
        toggles.is_empty(),
        "no Toggle should be persisted for a skill outside the agent's default-deny whitelist"
    );
}

/// Regression for a seed-gate leak found in review: `setup.rs`'s legacy
/// `config_enabled` union (reproducing the old flat `ActiveLoadables` seed
/// shape) re-inserted every disk-`enabled` skill into the genesis seed
/// unconditionally, bypassing the whitelist filter applied a few lines
/// above it. A disk-`enabled: true`, non-whitelisted skill must not appear
/// in the persisted `Agent` checkpoint's `skills` list, even though
/// `config_enabled` (which mirrors `Profile::resolve`'s real derivation)
/// contains it.
#[tokio::test]
async fn config_enabled_union_does_not_bypass_skill_whitelist_at_seed() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "done" }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    // Disk-enabled skill (mirrors a real `Profile::resolve` where an
    // `enabled: true` skill on disk feeds both `skill_registry` and
    // `config_enabled`), but not present in the agent's whitelist.
    let skill = crate::config::SkillDef {
        name: "tdd".into(),
        description: String::new(),
        content: "TDD skill content".into(),
        enabled: true,
        model_invocable: true,
    };
    let output_tool = StructuredDoneTool::new();
    let caps = crate::profile::ResolvedProfile::for_test(
        provider,
        vec![Arc::new(output_tool)],
        vec![],
        vec![],
    );
    let caps = crate::profile::ResolvedProfile {
        skill_registry: vec![skill],
        config_enabled: std::collections::HashSet::from(["tdd".to_string()]),
        agent_whitelist: crate::registry::AgentWhitelist::default(),
        ..caps
    };

    let session = crate::session::Session {
        id: "sseedleak1".into(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos: crate::git::Repos::production(),
    };
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    run_turn(
        &session,
        &emitter,
        caps,
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
    )
    .await
    .unwrap();

    let tx_path = crate::session::live::log_path(ws.path(), "sseedleak1");
    let events = crate::proto::wire::read_events(&tx_path).unwrap();
    let agent_checkpoint = events
        .iter()
        .rev()
        .find_map(|e| match event_kind(e) {
            Some(payload::Kind::Agent(a)) => Some(a.clone()),
            _ => None,
        })
        .expect("an Agent checkpoint must be recorded");
    assert!(
        !agent_checkpoint.skills.iter().any(|s| s == "tdd"),
        "disk-enabled but non-whitelisted skill must not leak into the genesis \
         seed via the config_enabled union: {:?}",
        agent_checkpoint.skills
    );
}

// ── Task 5: supervised mode scope pre-check ────────────────────────────────────

/// Supervised mode: write tool targeting a path outside the sandbox ceiling
/// (e.g. /etc/x, which is outside the codebase root) must return
/// TurnResult::SandboxUnlock with one item naming that path, and the file must NOT
/// be written.
#[tokio::test]
async fn supervised_write_outside_ceiling_pauses_with_unlock() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // The model issues a write to /etc/x — outside the codebase ceiling.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc-scope-write".into(),
                tool_name: "write".into(),
                args: serde_json::json!({
                    "file_path": "/etc/x",
                    "content": "should not be written"
                }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let write_tool = crate::tools::WriteTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sscope-write-01".into(),
        provider,
        vec![write_tool.arced()],
        // write is in the allow list so permission gating won't trigger first
        vec!["write".into()],
        vec![],
        TurnInput {
            auto: false, // supervised mode — pre-check must pause
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Must return TurnResult::SandboxUnlock, not Done/Permissions.
    match &result {
        TurnResult::SandboxUnlock { items } => {
            assert_eq!(items.len(), 1, "expected one unlock item, got {items:?}");
            let item = &items[0];
            assert!(
                item.resource.contains("/etc/x"),
                "unlock item resource should name /etc/x, got: {}",
                item.resource
            );
            assert_eq!(item.tool_name, "write", "tool_name should be write");
            assert_eq!(item.dimension, "write", "dimension should be write");
        }
        other => panic!("expected TurnResult::SandboxUnlock, got: {other:?}"),
    }

    // The file must NOT have been written.
    assert!(
        !std::path::Path::new("/etc/x").exists(),
        "/etc/x must not be created by the pre-check"
    );
}

/// A session-scope unlock granted for a `read` access to a resource must NOT
/// admit a subsequent `write` to that same resource. The seeded log contains a
/// Shared body for the session-unlock write admission tests. Seeds a
/// session-scope unlock grant of the given dimension in the LIVE session log,
/// then runs a supervised turn whose model attempts a write to the outside
/// target. Returns (turn result, target path, codebase temp dir, outside
/// temp dir) — the TempDirs must be kept alive by the caller.
async fn run_unlocked_write(
    session_id: &str,
    tool_call_id: &str,
    unlock_dimension: &str,
    request_rel: &str,
) -> (TurnResult, std::path::PathBuf, TempDir, TempDir) {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let outside = TempDir::new().unwrap();
    let target = outside.path().join(request_rel);
    // The seeded session grant stays on the lexically cleaned path
    // `<outside>/f.txt`, even when the model requests a raw unclean path.
    let grant_resource = outside.path().join("f.txt");
    // Create the parent dir first so the path is realistic (the write tool
    // may fail on a missing dir otherwise).
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();

    // Seed the LIVE session log with a session-scope grant of the given
    // dimension for the target resource.
    crate::git::Repos::production()
        .traces
        .create_session_worktree(ws.path(), session_id)
        .unwrap();
    let log = crate::session::live::log_path(ws.path(), session_id);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    use crate::proto::gait::log::v1 as pb;
    crate::proto::wire::append(
        &log,
        crate::proto::events::sandbox_unlock(&[pb::SandboxUnlockItem {
            id: "u1".into(),
            tool_name: unlock_dimension.into(),
            resource: grant_resource.to_string_lossy().to_string(),
            dimension: unlock_dimension.into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec![],
        }]),
    )
    .unwrap();
    crate::session::log::write_unlock_reply(
        &log,
        "user",
        vec![pb::SandboxUnlockReplyItem {
            id: "u1".into(),
            decision: pb::Decision::Allow as i32,
            scope: pb::Scope::Session as i32,
            resource: None,
        }],
    )
    .unwrap();

    // The model issues a write to the outside path.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: tool_call_id.into(),
                tool_name: "write".into(),
                args: serde_json::json!({
                    "file_path": target.to_string_lossy().to_string(),
                    "content": "should not be written"
                }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let write_tool = crate::tools::WriteTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![write_tool.arced()],
        vec!["write".into()],
        vec![],
        TurnInput {
            auto: false,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    (result, target, ws, outside)
}

/// A read-only session unlock (SandboxUnlock + SandboxUnlockReply(Allow,
/// Session) for dimension "read") must NOT admit a write: the turn pauses
/// with a TurnResult::SandboxUnlock naming the "write" dimension.
#[tokio::test]
async fn read_only_session_unlock_does_not_admit_a_write() {
    let (result, target, _ws, _outside) =
        run_unlocked_write("ug-write-01", "tc-ug-write", "read", "f.txt").await;

    // The read-dimension session grant must NOT admit the write: the turn
    // must pause with an unlock asking for the write dimension.
    match &result {
        TurnResult::SandboxUnlock { items } => {
            assert_eq!(items.len(), 1, "expected one unlock item, got {items:?}");
            let item = &items[0];
            assert_eq!(
                item.dimension, "write",
                "unlock item must be for the write dimension, got: {item:?}"
            );
            assert_eq!(item.tool_name, "write", "tool_name should be write");
        }
        other => panic!("expected TurnResult::SandboxUnlock, got: {other:?}"),
    }

    // The file must NOT have been written.
    assert!(
        !target.exists(),
        "target must not be created by the read-only unlock grant"
    );
}

/// The write-dimension session grant DOES admit the write: the turn must not
/// pause with an unlock, and the target file must exist afterwards.
#[tokio::test]
async fn write_session_unlock_admits_a_write() {
    let (result, target, _ws, _outside) =
        run_unlocked_write("ug-write-02", "tc-ug-write2", "write", "f.txt").await;

    if let TurnResult::SandboxUnlock { .. } = &result {
        panic!("write-dimension session grant must admit the write, got unlock: {result:?}");
    }

    assert!(
        target.exists(),
        "target must exist after the admitted write, result: {result:?}"
    );
}

/// The turn pre-check must look up unlock grants using the lexically cleaned
/// path (crate::sandbox::clean_target), not the RAW model-supplied path. A
/// session grant on `<outside>/f.txt` must therefore admit a model write to
/// `<outside>/sub/../f.txt` exactly like the cleaned path, and must NOT admit
/// a write to `<outside>/sub/../g.txt` (no grant for g.txt).
///
/// Expected to FAIL today: the pre-check keys on the raw request path.
#[tokio::test]
async fn unclean_request_path_is_admitted_like_the_cleaned_one() {
    // (a) grant on f.txt, raw request path "sub/../f.txt": must be admitted.
    {
        let (result, target, _ws, _outside) =
            run_unlocked_write("ug-key-01", "tc-ug-key-01", "write", "sub/../f.txt").await;

        if let TurnResult::SandboxUnlock { items } = &result {
            panic!(
                "grant on f.txt must admit a write via sub/../f.txt (like the cleaned path), got unlock: {items:?}"
            );
        }

        assert!(
            target.exists(),
            "f.txt must exist after the admitted write, result: {result:?}"
        );
    }

    // (b) same grant shape, raw request path "sub/../g.txt": no grant for
    // g.txt, so the turn must pause with a single not-granted unlock item.
    {
        let (result, target, _ws, _outside) =
            run_unlocked_write("ug-key-02", "tc-ug-key-02", "write", "sub/../g.txt").await;

        match &result {
            TurnResult::SandboxUnlock { items } => {
                assert_eq!(items.len(), 1, "expected one unlock item, got {items:?}");
            }
            other => panic!("expected TurnResult::SandboxUnlock, got: {other:?}"),
        }

        assert!(
            !target.exists(),
            "g.txt must not exist (no grant for it), result: {result:?}"
        );
    }
}

/// Regression test for I1 (canonicalization mismatch): a supervised write to a
/// relative in-codebase path (e.g. `"foo.txt"`) must NOT trigger an Unlock pause.
///
/// On macOS `tempfile::TempDir` lives under `/tmp`, which is a symlink to
/// `/private/tmp`. `compute_scope` canonicalizes the codebase path to
/// `/private/tmp/...`, but without the fix in `check_own_tool_scope` the
/// resolved path `codebase.join("foo.txt")` is `/tmp/.../foo.txt` and fails
/// `starts_with(/private/tmp/...)`, spuriously returning `TurnResult::SandboxUnlock`.
#[tokio::test]
async fn supervised_write_inside_codebase_returns_done() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // The model writes "foo.txt" — a relative path inside the codebase.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc-scope-write-rel".into(),
                    tool_name: "write".into(),
                    args: serde_json::json!({
                        "file_path": "foo.txt",
                        "content": "hello from in-codebase write"
                    }),
                },
                StreamChunk::Done,
            ],
            // After write completes, model finishes with a text response.
            vec![StreamChunk::Text("wrote foo.txt".into()), StreamChunk::Done],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let write_tool = crate::tools::WriteTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sscope-write-inbounds-01".into(),
        provider,
        vec![write_tool.arced()],
        // write is in the allow list so permission gating won't trigger first
        vec!["write".into()],
        vec![],
        TurnInput {
            auto: false, // supervised mode — in-codebase write must NOT pause
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Must NOT return TurnResult::SandboxUnlock — the write is inside the codebase.
    assert!(
        matches!(result, TurnResult::Done { .. }),
        "in-codebase write must return Done, not Unlock (canonicalization bug); got: {result:?}"
    );

    // The file must actually have been written.
    let written_path = ws.path().join("foo.txt");
    assert!(
        written_path.exists(),
        "foo.txt must be written to the codebase dir"
    );
    let contents = std::fs::read_to_string(&written_path).unwrap();
    assert_eq!(
        contents, "hello from in-codebase write",
        "foo.txt contents must match what the model wrote"
    );
}

// ── Task 6: shell EACCES → unlock (supervised) / failure (auto) ──────────────

/// Auto mode: a shell command whose output contains "Permission denied" must
/// NOT trigger an unlock pause — the tool failure propagates normally and the
/// turn completes. This test runs in-process (no gait binary required) and
/// verifies the auto-mode guard in the turn loop.
///
/// Note: in the test environment the binary-name guard detects a non-`gait`
/// test harness and falls back to `InProcessSynapse`, which always returns
/// `denied = None`. The auto-mode assertion here is therefore testing that
/// the loop handles `denied = None` in auto mode correctly (no-op) — the
/// supervised-mode path is covered by the `#[ignore]` test below.
#[tokio::test]
async fn auto_mode_shell_denial_propagates_as_tool_failure() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // The model: (1) issues a shell command, (2) finishes after seeing the result.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc-shell-deny".into(),
                    tool_name: "shell".into(),
                    args: serde_json::json!({
                        "command": "echo 'Permission denied' && exit 1"
                    }),
                },
                StreamChunk::Done,
            ],
            vec![StreamChunk::Text("done".into()), StreamChunk::Done],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sshell-auto-deny-01".into(),
        provider,
        vec![shell_tool.arced()],
        vec!["shell".into()],
        vec![],
        TurnInput {
            auto: true, // auto mode — denial must NOT pause
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // In auto mode with InProcessSynapse (test environment) the turn always
    // continues — even if the output contains "Permission denied". The denial
    // scanning only triggers via the real hand subprocess (`gait __run-tool`).
    assert!(
        matches!(result, TurnResult::Done { .. }),
        "auto mode must continue after tool failure, not pause; got: {result:?}"
    );
}

/// Supervised mode: a sealed `shell` command that attempts an out-of-scope write
/// (e.g. `echo hi > /etc/gait-probe`) causes the hand to detect EACCES/EPERM
/// in the output and set `Feedback.denied`. The turn loop must then return
/// `TurnResult::SandboxUnlock` instead of continuing.
///
/// **Requires the `gait` binary to be built first** (the hand is `gait __run-tool`):
///
///     cargo build -p gait-bin
///     cargo test -p gait-core -- --ignored shell_eacces_supervised_pause
///
/// On macOS the Seatbelt seal enforces the out-of-scope write denial (EPERM).
/// On Linux the test is also useful for Landlock, but `shell` writing to `/etc`
/// may fail due to OS-level permissions rather than Seatbelt, which still
/// produces "Permission denied" in stderr and satisfies the detection logic.
#[tokio::test]
#[ignore = "requires `gait` binary + Seatbelt seal on macOS; build with `cargo build -p gait-bin`"]
#[cfg(target_os = "macos")]
async fn shell_eacces_supervised_pause() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // The model issues a shell write to /etc — EPERM under Seatbelt seal.
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc-eacces".into(),
                tool_name: "shell".into(),
                args: serde_json::json!({
                    "command": "echo hi > /etc/gait-probe"
                }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sshell-eacces-sup-01".into(),
        provider,
        vec![shell_tool.arced()],
        vec!["shell".into()],
        vec![],
        TurnInput {
            auto: false, // supervised — denial must pause
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    match &result {
        TurnResult::SandboxUnlock { items } => {
            assert!(!items.is_empty(), "expected at least one unlock item");
            let item = &items[0];
            assert_eq!(item.tool_name, "shell", "tool_name should be shell");
            assert_eq!(item.dimension, "write", "dimension should be write");
        }
        other => {
            panic!("expected TurnResult::SandboxUnlock (shell EACCES → denied), got: {other:?}")
        }
    }
}

// ── Task 4 (Phase 2d): supervised read of out-of-scope path → Unlock ─────────

/// Supervised mode: when the model issues a `read` of an absolute path that lies
/// outside the sandbox ceiling (i.e. not under the codebase root), the pre-check
/// must return `TurnResult::SandboxUnlock` with `dimension = "read"`.
///
/// This validates that Phase 2d's `read_all = false` default wires through
/// `check_own_tool_scope` → `ReadTool::scope_targets` → `Dimension::Read` check
/// correctly: an out-of-scope read is caught by the pre-check rather than
/// executing and returning file contents.
///
/// We use a scratch file under `/tmp/gait-test-oos-read-<pid>` that lives outside
/// the TempDir codebase root (which is also under `/tmp` but at a different path),
/// so the file is real but the path is provably out of scope for the session.
#[tokio::test]
async fn supervised_read_outside_ceiling_pauses_with_unlock() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // Create a real file outside the codebase tree: a sibling of the TempDir
    // under the system temp dir (honours TMPDIR, unlike a hardcoded /tmp).
    let oos_path = std::env::temp_dir().join(format!(
        "gait-test-oos-read-{}-{}",
        std::process::id(),
        line!()
    ));
    std::fs::write(&oos_path, "secret content\n").expect("failed to write oos sentinel file");
    struct Cleanup<'a>(&'a std::path::Path);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0);
        }
    }
    let _cleanup = Cleanup(&oos_path);

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc-read-oos".into(),
                tool_name: "read".into(),
                args: serde_json::json!({ "file_path": oos_path.to_str().unwrap() }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let read_tool = crate::tools::ReadTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "test".into(),
    ));

    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "sread-oos-01".into(),
        provider,
        vec![read_tool.arced()],
        // read is in the allow list so permission gating won't intercept first
        vec!["read".into()],
        vec![],
        TurnInput {
            auto: false, // supervised mode — pre-check must pause
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Cleanup sentinel file regardless of outcome.
    let _ = std::fs::remove_file(&oos_path);

    // Must return TurnResult::SandboxUnlock with dimension="read".
    match &result {
        TurnResult::SandboxUnlock { items } => {
            assert_eq!(items.len(), 1, "expected one unlock item, got {items:?}");
            let item = &items[0];
            assert_eq!(item.tool_name, "read", "tool_name should be 'read'");
            assert_eq!(item.dimension, "read", "dimension should be 'read'");
            assert!(
                item.resource.contains("gait-test-oos-read"),
                "resource should name the out-of-scope path, got: {}",
                item.resource
            );
        }
        other => panic!("expected TurnResult::SandboxUnlock (read out-of-scope), got: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Helpers and tests for "must call structured_done" nudge
// ---------------------------------------------------------------------------

/// Like `run_turn_test_call` but accepts a `result_schema` so we can test the
/// nudge-on-plain-text path without touching the main helper signature.
#[allow(clippy::too_many_arguments)]
async fn run_turn_with_schema(
    gait_dir: std::path::PathBuf,
    codebase_path: std::path::PathBuf,
    session_id: String,
    provider: std::sync::Arc<dyn Provider>,
    tools: Vec<Arc<dyn Tool>>,
    result_schema: Option<serde_json::Value>,
    input: TurnInput,
    repos: crate::git::Repos,
) -> anyhow::Result<TurnResult> {
    let session = crate::session::Session {
        id: session_id,
        gait_dir,
        codebase_path,
        assigned_by: None,
        repos,
    };
    let caps = crate::profile::ResolvedProfile::for_test_with_schema(
        provider,
        tools,
        vec![],
        vec![],
        result_schema,
    );
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = Recorder::for_session(&session.gait_dir, &session.id, tx);
    run_turn(&session, &emitter, caps, input).await
}

/// Test (a): provider returns plain text once, then calls `structured_done`.
/// The nudge re-enters generation; the turn ultimately completes with the result.
#[tokio::test]
async fn schema_bound_plain_text_then_structured_done_succeeds() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            // Step 1: plain text (no tool calls) — triggers nudge
            vec![
                StreamChunk::Text("I will now call the tool.".into()),
                StreamChunk::Done,
            ],
            // Step 2: properly calls structured_done
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc1".into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({
                        "message": "done",
                        "result": { "answer": 42 }
                    }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });

    let schema = serde_json::json!({
        "type": "object",
        "properties": { "answer": { "type": "integer" } },
        "required": ["answer"]
    });
    let output_tool = StructuredDoneTool::new();

    let result = run_turn_with_schema(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "nudge_ok_001".into(),
        provider,
        vec![output_tool.arced()],
        Some(schema),
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: false,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await;

    assert!(
        result.is_ok(),
        "expected Ok after nudge + structured_done, got: {:?}",
        result
    );
    match result.unwrap() {
        TurnResult::Done { result, .. } => {
            assert!(result.is_some(), "expected structured result in TurnResult");
        }
        other => panic!("expected TurnResult::Done, got: {:?}", other),
    }
}

/// Test (b): provider always returns plain text, never calls `structured_done`.
/// After nudges exhausted (output_schema_retries=3) the turn should return an error.
#[tokio::test]
async fn schema_bound_plain_text_always_errors_after_nudges() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // 4 plain-text responses (initial + 3 nudge retries) — all without tool calls
    let responses: Vec<Vec<StreamChunk>> = (0..4)
        .map(|_| {
            vec![
                StreamChunk::Text("I refuse to call the tool.".into()),
                StreamChunk::Done,
            ]
        })
        .collect();

    let provider = Arc::new(MockProvider {
        responses: Arc::new(responses),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });

    let schema = serde_json::json!({
        "type": "object",
        "properties": { "answer": { "type": "integer" } },
        "required": ["answer"]
    });
    let output_tool = StructuredDoneTool::new();

    let result = run_turn_with_schema(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "nudge_fail_001".into(),
        provider,
        vec![output_tool.arced()],
        Some(schema),
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: false,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await;

    assert!(
        matches!(&result, Ok(crate::turn::TurnResult::Failed { ended, message, .. })
            if ended == "error" && message.contains("structured_done")),
        "expected Ok(Failed{{error}}) after nudges exhausted, got: {result:?}"
    );
}

// ── Task 2 — run_turn primitive test ─────────────────────────────────────────
//
// The brain rewire means turn behavior is tested at the `run_turn` primitive
// (in-process, mockable). This test exercises the exact call path the rewired
// brain takes: build session + mock provider + Recorder; call run_turn directly
// (NOT run_loop); assert it returns TurnResult::Done.
#[tokio::test(flavor = "multi_thread")]
async fn run_turn_primitive_drives_one_turn_with_mock_provider() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    let provider = Arc::new(FakeProvider {
        steps: Arc::new(vec![FakeStep::text("Task complete.")]),
        call_idx: Arc::new(AtomicUsize::new(0)),
    });

    let repos = crate::git::Repos::production();
    let session_id = "sprim001".to_string();
    repos
        .traces
        .create_session_worktree(ws.path(), &session_id)
        .unwrap();

    let session = crate::session::Session {
        id: session_id.clone(),
        gait_dir: ws.path().to_path_buf(),
        codebase_path: ws.path().to_path_buf(),
        assigned_by: None,
        repos,
    };

    let caps = crate::profile::ResolvedProfile::for_test(provider, vec![], vec![], vec![]);
    let (tx, _rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::proto::gait::log::v1::StreamItem>();
    let emitter = crate::proto::Recorder::for_session(&session.gait_dir, &session.id, tx);

    let input = TurnInput {
        auto: true,
        max_iter: None,
        preview_policy: crate::config::PreviewPolicy::default(),
        cancel: None,
        sandbox_on: false,
        sandbox_cfg: crate::config::SandboxConfig::default(),
        relay: None,
        initial_git: None,
        processes: vec![],
    };

    let result = run_turn(&session, &emitter, caps, input).await.unwrap();

    assert!(
        matches!(result, TurnResult::Done { .. }),
        "expected TurnResult::Done from run_turn primitive, got: {:?}",
        result
    );
}

/// Resolve the built `gait` binary for tests that spawn a real hand.
/// Prefers the cargo-injected `CARGO_BIN_EXE_gait` (only set when the test's
/// own crate owns the bin — which gait-core does NOT), else derives it from
/// this test executable's location (`target/<profile>/deps/<test>` → the
/// sibling `gait` two levels up). Returns None when no binary is present so
/// callers can skip instead of panicking.
fn gait_bin_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_gait") {
        let pb = std::path::PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?.parent()?.join("gait");
    bin.exists().then_some(bin)
}

/// The shell's advertised full-output path must survive the spine's per-hand
/// jail cleanup and be reachable by a later read hand through the automatic
/// current-session output grant.
#[allow(clippy::print_stderr)]
#[tokio::test]
async fn session_shell_output_is_readable_after_the_hand_exits() {
    let gait_dir = TempDir::new().unwrap();
    let codebase = TempDir::new().unwrap();
    let session_id = "sess-output-01";
    std::fs::create_dir_all(crate::session::live::worktree_dir(
        gait_dir.path(),
        session_id,
    ))
    .unwrap();

    let Some(exe) = gait_bin_path() else {
        eprintln!(
            "skipping session_shell_output_is_readable_after_the_hand_exits: `gait` binary not built"
        );
        return;
    };

    let group = crate::process::establish(None);
    let mut leader_cmd = std::process::Command::new("sleep");
    leader_cmd.arg("30");
    let mut dummy_leader = group
        .spawn_enrolled(leader_cmd)
        .expect("spawn dummy leader");

    let shell_args: pbjson_types::Struct = serde_json::from_value(serde_json::json!({
        "cmd": "printf 'later-turn-marker\\ntmp=%s\\n' \"$TMPDIR\"",
        "reason": "session output lifecycle regression"
    }))
    .unwrap();
    let shell_feedback = crate::turn::spine::run_tool_as_spine(
        gait_proto::gait::sandbox::v1::Impulse {
            tool: "shell".into(),
            args: Some(shell_args),
            requested: None,
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Spool as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        },
        &crate::config::SandboxConfig::default(),
        &[],
        gait_dir.path(),
        codebase.path(),
        session_id,
        true,
        &exe,
        group.clone(),
        None,
    )
    .await;
    let shell_result = shell_feedback.result.expect("shell feedback result");
    let shell_object = match shell_result.kind {
        Some(pbjson_types::value::Kind::StructValue(value)) => value,
        other => panic!("expected structured shell result, got {other:?}"),
    };
    let shell_output = match shell_object
        .fields
        .get("output")
        .and_then(|value| value.kind.as_ref())
    {
        Some(pbjson_types::value::Kind::StringValue(value)) => value,
        other => panic!("expected shell output string, got {other:?}"),
    };
    let path_suffix = shell_output
        .split_once("[full output: ")
        .unwrap_or_else(|| panic!("missing output path: {shell_output}"))
        .1;
    let output_path = std::path::PathBuf::from(
        path_suffix
            .split_once(" (")
            .unwrap_or_else(|| panic!("malformed output path: {shell_output}"))
            .0,
    );
    let expected_process_root = crate::session::live::shell_tmp_dir(session_id)
        .canonicalize()
        .unwrap();
    assert!(
        !expected_process_root.starts_with(gait_dir.path().canonicalize().unwrap()),
        "the shell TMPDIR must not sit inside the gait dir's git repo"
    );
    assert!(
        shell_output.contains(&format!("tmp={}/", expected_process_root.display())),
        "spine must give shell a session-lived process TMPDIR: {shell_output}"
    );
    assert!(
        output_path.starts_with(
            crate::session::live::outputs_dir(gait_dir.path(), session_id).join("tools")
        ),
        "shell output must be session-scoped: {}",
        output_path.display()
    );
    assert!(
        output_path.exists(),
        "spine must not delete the advertised output with the hand jail"
    );

    let read_args: pbjson_types::Struct = serde_json::from_value(serde_json::json!({
        "file_path": output_path
    }))
    .unwrap();
    let read_feedback = crate::turn::spine::run_tool_as_spine(
        gait_proto::gait::sandbox::v1::Impulse {
            tool: "read".into(),
            args: Some(read_args),
            requested: None,
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        },
        &crate::config::SandboxConfig::default(),
        &[],
        gait_dir.path(),
        codebase.path(),
        session_id,
        true,
        &exe,
        group.clone(),
        None,
    )
    .await;

    let _ = dummy_leader.kill();
    let _ = dummy_leader.wait();

    let read_result = read_feedback.result.expect("read feedback result");
    match read_result.kind {
        Some(pbjson_types::value::Kind::StringValue(value)) => assert!(
            value.contains("later-turn-marker"),
            "later read hand must reach the advertised output: {value}"
        ),
        other => panic!("expected read string result, got {other:?}"),
    }
}

/// Delegated read must serve the editor buffer, NOT disk. Seed disk with
/// different bytes to prove the buffer wins. Runs whenever the `gait` binary
/// has been built (any prior `cargo build`/`cargo test` of the workspace);
/// self-skips otherwise so a lone `cargo test -p gait-core` never fails.
// Skip diagnostic goes to stderr so the reason surfaces under `--nocapture`;
// the crate otherwise denies print_stderr per the I/O-boundary invariant.
#[allow(clippy::print_stderr)]
#[tokio::test]
async fn delegated_read_serves_buffer_not_disk() {
    use std::path::Path;
    use std::sync::Arc;
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    std::fs::create_dir_all(crate::session::live::worktree_dir(
        ws.path(),
        "sess-deleg-01",
    ))
    .unwrap();
    std::fs::write(ws.path().join("a.rs"), b"DISK CONTENT").unwrap();

    struct Fake;
    #[async_trait::async_trait]
    impl crate::embed::FsDelegate for Fake {
        async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
            Ok(Some("BUFFER CONTENT".into()))
        }
        async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let Some(exe) = gait_bin_path() else {
        eprintln!(
            "skipping delegated_read_serves_buffer_not_disk: `gait` binary not built \
             (run `cargo build -p gait-bin`)"
        );
        return;
    };
    let mut s = pbjson_types::Struct::default();
    s.fields.insert(
        "file_path".into(),
        pbjson_types::Value {
            kind: Some(pbjson_types::value::Kind::StringValue("a.rs".into())),
        },
    );
    let impulse = gait_proto::gait::sandbox::v1::Impulse {
        tool: "read".into(),
        args: Some(s),
        requested: None,
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
        output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified as i32,
    };
    let group = crate::process::establish(None);
    // This test calls run_tool_as_spine directly (no real brain process), but hand
    // enrollment requires a real leader process to already be registered (the
    // hand joins the leader's OS process group via setpgid). Stand in with a
    // short-lived dummy "brain" so the group has a genuine, joinable leader.
    let mut leader_cmd = std::process::Command::new("sleep");
    leader_cmd.arg("30");
    let mut dummy_leader = group
        .spawn_enrolled(leader_cmd)
        .expect("spawn dummy leader");
    let feedback = crate::turn::spine::run_tool_as_spine(
        impulse,
        &crate::config::SandboxConfig::default(),
        &[],
        ws.path(),
        ws.path(),
        "sess-deleg-01",
        false, // sandbox off keeps the test portable
        &exe,
        group,
        Some(Arc::new(Fake) as Arc<dyn crate::embed::FsDelegate>),
    )
    .await;

    let _ = dummy_leader.kill();
    let _ = dummy_leader.wait();

    let rendered = serde_json::to_string(&feedback.result).unwrap();
    assert!(
        rendered.contains("BUFFER CONTENT"),
        "delegated read must serve buffer: {rendered}"
    );
    assert!(
        !rendered.contains("DISK CONTENT"),
        "delegated read must NOT serve disk: {rendered}"
    );
}

// ─── Task 8: sandbox.shell_whitelist end-to-end integration tests ────────────────
//
// A shell command matching `sandbox.shell_whitelist` gets its `Feedback` back carrying
// `whitelist_match_items` — proves the wiring through a REAL `run_tool_as_spine`
// call and a real spawned `gait __run-tool` hand subprocess, not just the pure
// `shell_access_and_whitelist_hit` unit tests in Task 6 (which never touch the
// subprocess boundary or the real `Feedback` round-trip).
#[allow(clippy::print_stderr)]
#[tokio::test]
async fn shell_command_matching_whitelist_carries_match_items_in_feedback() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    std::fs::create_dir_all(crate::session::live::worktree_dir(
        ws.path(),
        "sess-whitelist-01",
    ))
    .unwrap();

    let Some(exe) = gait_bin_path() else {
        eprintln!(
            "skipping shell_command_matching_whitelist_carries_match_items_in_feedback: \
             `gait` binary not built (run `cargo build -p gait-bin`)"
        );
        return;
    };

    let mut s = pbjson_types::Struct::default();
    s.fields.insert(
        "cmd".into(),
        pbjson_types::Value {
            kind: Some(pbjson_types::value::Kind::StringValue(
                "flutter test --coverage".into(),
            )),
        },
    );
    let impulse = gait_proto::gait::sandbox::v1::Impulse {
        tool: "shell".into(),
        args: Some(s),
        requested: None,
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Spool as i32,
        output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified as i32,
    };

    let sandbox_cfg = crate::config::SandboxConfig {
        shell_whitelist: vec![crate::config::SandboxWhitelistEntry {
            pattern: "flutter test *".to_string(),
            grants: vec!["network".to_string()],
        }],
        ..Default::default()
    };

    let group = crate::process::establish(None);
    let mut leader_cmd = std::process::Command::new("sleep");
    leader_cmd.arg("30");
    let mut dummy_leader = group
        .spawn_enrolled(leader_cmd)
        .expect("spawn dummy leader");

    let feedback = crate::turn::spine::run_tool_as_spine(
        impulse,
        &sandbox_cfg,
        &[],
        ws.path(),
        ws.path(),
        "sess-whitelist-01",
        true, // sandbox ON
        &exe,
        group,
        None,
    )
    .await;

    let _ = dummy_leader.kill();
    let _ = dummy_leader.wait();

    assert_eq!(
        feedback.whitelist_match_items.len(),
        1,
        "matched command must carry exactly one whitelist_match_items entry (one granted dimension)"
    );
    assert_eq!(feedback.whitelist_match_items[0].dimension, "network");
    assert_eq!(feedback.whitelist_match_items[0].pattern, "flutter test *");
    assert_eq!(
        feedback.whitelist_match_items[0].resource,
        "flutter test --coverage"
    );
}

/// A non-matching shell command gets no whitelist_match_items — the negative case.
#[allow(clippy::print_stderr)]
#[tokio::test]
async fn shell_command_not_matching_whitelist_carries_no_match_items() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    std::fs::create_dir_all(crate::session::live::worktree_dir(
        ws.path(),
        "sess-whitelist-02",
    ))
    .unwrap();

    let Some(exe) = gait_bin_path() else {
        eprintln!(
            "skipping shell_command_not_matching_whitelist_carries_no_match_items: \
             `gait` binary not built (run `cargo build -p gait-bin`)"
        );
        return;
    };

    let mut s = pbjson_types::Struct::default();
    s.fields.insert(
        "cmd".into(),
        pbjson_types::Value {
            kind: Some(pbjson_types::value::Kind::StringValue("echo hi".into())),
        },
    );
    let impulse = gait_proto::gait::sandbox::v1::Impulse {
        tool: "shell".into(),
        args: Some(s),
        requested: None,
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Spool as i32,
        output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified as i32,
    };

    let sandbox_cfg = crate::config::SandboxConfig {
        shell_whitelist: vec![crate::config::SandboxWhitelistEntry {
            pattern: "flutter test *".to_string(),
            grants: vec!["network".to_string()],
        }],
        ..Default::default()
    };

    let group = crate::process::establish(None);
    let mut leader_cmd = std::process::Command::new("sleep");
    leader_cmd.arg("30");
    let mut dummy_leader = group
        .spawn_enrolled(leader_cmd)
        .expect("spawn dummy leader");

    let feedback = crate::turn::spine::run_tool_as_spine(
        impulse,
        &sandbox_cfg,
        &[],
        ws.path(),
        ws.path(),
        "sess-whitelist-02",
        true,
        &exe,
        group,
        None,
    )
    .await;

    let _ = dummy_leader.kill();
    let _ = dummy_leader.wait();

    assert!(
        feedback.whitelist_match_items.is_empty(),
        "non-matching command must not carry any whitelist_match_items, got: {:?}",
        feedback.whitelist_match_items
    );
}

/// Test 1: verified_goal fails on first attempt, then succeeds on second in the same turn
#[tokio::test]
async fn verified_goal_failure_nudges_then_success_finishes_same_turn() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // Create a stateful verifier script that fails on first call, succeeds on second
    let verifier_script = ws.path().join("verifier.sh");
    std::fs::write(
        &verifier_script,
        "#!/bin/bash\nCOUNTER_FILE=\".verifier_counter\"\nif [ -f \"$COUNTER_FILE\" ]; then\n  exit 0\nelse\n  touch \"$COUNTER_FILE\"\n  exit 1\nfi\n",
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&verifier_script)
        .output()
        .unwrap();

    let verifier_cmd = format!("bash {}", verifier_script.display());

    // ModelProvider that attempts completion (implicit text) twice
    let (provider, _captured) = make_mock_provider(vec![
        // First attempt: model returns text (implicit completion)
        vec![StreamChunk::Text("Task done".into()), StreamChunk::Done],
        // Second attempt: model returns text again (implicit completion)
        vec![
            StreamChunk::Text("Task done for real".into()),
            StreamChunk::Done,
        ],
    ]);

    let caps = make_resolved_profile_with_verifier(
        provider.clone(),
        vec![],
        vec!["shell".into()],
        vec![],
        Some(verifier_cmd),
        None,
    );

    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest_verified_goal_1".into(),
        caps,
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Assert turn completed successfully
    assert!(
        matches!(result, TurnResult::Done { .. }),
        "expected Done, got: {:?}",
        result
    );

    // Check the event log for verified_goal events
    let tx_path = crate::session::live::log_path(ws.path(), "stest_verified_goal_1");
    let events = read_events(&tx_path).unwrap();

    let verified_goal_events: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let Some(payload::Kind::Raw(raw)) = event_kind(e) {
                if raw.r#type == "verified_goal" {
                    return Some(raw);
                }
            }
            None
        })
        .collect();

    assert_eq!(
        verified_goal_events.len(),
        2,
        "expected exactly 2 verified_goal events"
    );

    // First should be failed
    let first = &verified_goal_events[0];
    if let Some(status_val) = first.payload.as_ref().and_then(|p| p.fields.get("status")) {
        if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
            assert_eq!(s, "failed");
        }
    }

    // Second should be passed
    let second = &verified_goal_events[1];
    if let Some(status_val) = second.payload.as_ref().and_then(|p| p.fields.get("status")) {
        if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
            assert_eq!(s, "passed");
        }
    }
}

/// Test 2: verified_goal exhausts retries and fails the turn
#[tokio::test]
async fn verified_goal_exhaustion_fails_turn() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // Create a verifier script that always fails
    let verifier_script = ws.path().join("always_fail.sh");
    std::fs::write(&verifier_script, "#!/bin/bash\nexit 7\n").unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&verifier_script)
        .output()
        .unwrap();

    let verifier_cmd = format!("bash {}", verifier_script.display());

    // ModelProvider that attempts completion twice
    let (provider, _captured) = make_mock_provider(vec![
        // First attempt: model returns text
        vec![StreamChunk::Text("First try".into()), StreamChunk::Done],
        // Second attempt: model returns text again
        vec![StreamChunk::Text("Second try".into()), StreamChunk::Done],
    ]);

    let caps = make_resolved_profile_with_verifier(
        provider.clone(),
        vec![],
        vec!["shell".into()],
        vec![],
        Some(verifier_cmd),
        None,
    );

    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest_verified_goal_2".into(),
        caps,
        TurnInput {
            auto: true,
            max_iter: Some(2),
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Assert turn hit max iterations or failed
    match result {
        TurnResult::Done { .. } => panic!("expected turn to fail, but got Done"),
        TurnResult::Permissions => panic!("expected turn to fail, but got Permissions"),
        TurnResult::Failed { ended, .. } => {
            // This is expected (max_steps or error)
            assert!(!ended.is_empty());
        }
        other => {
            panic!("unexpected result: {:?}", other)
        }
    }

    // Check the event log for exactly 2 failed verified_goal events
    let tx_path = crate::session::live::log_path(ws.path(), "stest_verified_goal_2");
    let events = read_events(&tx_path).unwrap();

    let verified_goal_events: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let Some(payload::Kind::Raw(raw)) = event_kind(e) {
                if raw.r#type == "verified_goal" {
                    return Some(raw);
                }
            }
            None
        })
        .collect();

    assert_eq!(
        verified_goal_events.len(),
        2,
        "expected 2 verified_goal events, got: {}",
        verified_goal_events.len()
    );

    // Both should be failed
    for (i, event) in verified_goal_events.iter().enumerate() {
        if let Some(status_val) = event.payload.as_ref().and_then(|p| p.fields.get("status")) {
            if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
                assert_eq!(s, "failed", "verified_goal event {} should be failed", i);
            }
        }
        if let Some(exit_val) = event
            .payload
            .as_ref()
            .and_then(|p| p.fields.get("exit_code"))
        {
            if let Some(pbjson_types::value::Kind::NumberValue(n)) = &exit_val.kind {
                assert_eq!(
                    *n as i32, 7,
                    "verified_goal event {} should have exit code 7",
                    i
                );
            }
        }
    }
}

/// Test 3: schema validation failure combined with verifier failure in one attempt
#[tokio::test]
async fn verified_goal_schema_and_verifier_failure_combined() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // Create a stateful verifier script that fails on first call, succeeds on second
    let verifier_script = ws.path().join("fail.sh");
    std::fs::write(
        &verifier_script,
        "#!/bin/bash\nCOUNTER_FILE=\".verifier_counter_3\"\nif [ -f \"$COUNTER_FILE\" ]; then\n  exit 0\nelse\n  touch \"$COUNTER_FILE\"\n  exit 1\nfi\n",
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&verifier_script)
        .output()
        .unwrap();

    let verifier_cmd = format!("bash {}", verifier_script.display());

    // Define a result schema that requires a 'count' field
    let result_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "count": { "type": "integer" }
        },
        "required": ["count"]
    });

    // ModelProvider that attempts:
    // 1. Invalid structured_done (missing required 'count' field) -> fails schema AND verifier
    // 2. Valid structured_done -> passes everything
    let (provider, _captured) = make_mock_provider(vec![
        // First attempt: invalid structured_done (empty result object)
        vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "done", "result": {} }),
            },
            StreamChunk::Done,
        ],
        // Second attempt: valid structured_done with required field
        vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc2".into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "done properly", "result": { "count": 5 } }),
            },
            StreamChunk::Done,
        ],
    ]);

    let output_tool = StructuredDoneTool::new();

    let caps = make_resolved_profile_with_verifier(
        provider.clone(),
        vec![output_tool.arced()],
        vec!["shell".into()],
        vec![],
        Some(verifier_cmd),
        Some(result_schema),
    );

    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest_verified_goal_3".into(),
        caps,
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Assert turn completed successfully on second attempt
    match result {
        TurnResult::Done {
            result: Some(r), ..
        } => {
            assert_eq!(r.get("count").and_then(|v| v.as_i64()), Some(5));
        }
        other => panic!("expected structured Done with result, got: {:?}", other),
    }

    // Check the event log
    let tx_path = crate::session::live::log_path(ws.path(), "stest_verified_goal_3");
    let events = read_events(&tx_path).unwrap();

    let verified_goal_events: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let Some(payload::Kind::Raw(raw)) = event_kind(e) {
                if raw.r#type == "verified_goal" {
                    return Some(raw);
                }
            }
            None
        })
        .collect();

    assert_eq!(
        verified_goal_events.len(),
        2,
        "expected 2 verified_goal events, got: {}",
        verified_goal_events.len()
    );

    // First should be failed
    let first = &verified_goal_events[0];
    if let Some(status_val) = first.payload.as_ref().and_then(|p| p.fields.get("status")) {
        if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
            assert_eq!(s, "failed");
        }
    }

    // Second should be passed
    let second = &verified_goal_events[1];
    if let Some(status_val) = second.payload.as_ref().and_then(|p| p.fields.get("status")) {
        if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
            assert_eq!(s, "passed");
        }
    }
}

/// Test 4: Plain-text completion with schema requirement plus verifier failure
#[tokio::test]
async fn verified_goal_implicit_with_schema_and_verifier() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());

    // Create a stateful verifier script that fails on first call, succeeds on second
    let verifier_script = ws.path().join("fail2.sh");
    std::fs::write(
        &verifier_script,
        "#!/bin/bash\nCOUNTER_FILE=\".verifier_counter_4\"\nif [ -f \"$COUNTER_FILE\" ]; then\n  exit 0\nelse\n  touch \"$COUNTER_FILE\"\n  exit 1\nfi\n",
    )
    .unwrap();
    std::process::Command::new("chmod")
        .arg("+x")
        .arg(&verifier_script)
        .output()
        .unwrap();

    let verifier_cmd = format!("bash {}", verifier_script.display());

    // Define a result schema that requires structured completion
    let result_schema = serde_json::json!({
        "type": "object",
        "properties": {
            "status": { "type": "string" }
        },
        "required": ["status"]
    });

    // ModelProvider that:
    // 1. Returns plain-text completion (should fail schema requirement)
    // 2. Returns valid structured_done
    let (provider, _captured) = make_mock_provider(vec![
        // First attempt: implicit text when schema is required
        vec![
            StreamChunk::Text("done with text".into()),
            StreamChunk::Done,
        ],
        // Second attempt: valid structured_done
        vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: "tc1".into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "done properly", "result": { "status": "success" } }),
            },
            StreamChunk::Done,
        ],
    ]);

    let output_tool = StructuredDoneTool::new();

    let caps = make_resolved_profile_with_verifier(
        provider.clone(),
        vec![output_tool.arced()],
        vec!["shell".into()],
        vec![],
        Some(verifier_cmd),
        Some(result_schema),
    );

    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        "stest_verified_goal_4".into(),
        caps,
        TurnInput {
            auto: true,
            max_iter: None,
            preview_policy: crate::config::PreviewPolicy::default(),
            cancel: None,
            sandbox_on: true,
            sandbox_cfg: crate::config::SandboxConfig::default(),
            relay: None,
            initial_git: None,
            processes: vec![],
        },
        crate::git::Repos::production(),
    )
    .await
    .unwrap();

    // Assert turn completed successfully on second attempt
    match result {
        TurnResult::Done {
            result: Some(r), ..
        } => {
            assert_eq!(r.get("status").and_then(|v| v.as_str()), Some("success"));
        }
        other => panic!("expected structured Done, got: {:?}", other),
    }

    // Check the event log
    let tx_path = crate::session::live::log_path(ws.path(), "stest_verified_goal_4");
    let events = read_events(&tx_path).unwrap();

    let verified_goal_events: Vec<_> = events
        .iter()
        .filter_map(|e| {
            if let Some(payload::Kind::Raw(raw)) = event_kind(e) {
                if raw.r#type == "verified_goal" {
                    return Some(raw);
                }
            }
            None
        })
        .collect();

    assert_eq!(verified_goal_events.len(), 2);

    // First should be failed
    let first = &verified_goal_events[0];
    if let Some(status_val) = first.payload.as_ref().and_then(|p| p.fields.get("status")) {
        if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
            assert_eq!(s, "failed");
        }
    }
    if let Some(compl_val) = first
        .payload
        .as_ref()
        .and_then(|p| p.fields.get("completion"))
    {
        if let Some(pbjson_types::value::Kind::StructValue(s)) = &compl_val.kind {
            if let Some(implicit_val) = s.fields.get("implicit") {
                if let Some(pbjson_types::value::Kind::BoolValue(b)) = &implicit_val.kind {
                    assert!(*b);
                }
            }
        }
    }

    // Second should be passed
    let second = &verified_goal_events[1];
    if let Some(status_val) = second.payload.as_ref().and_then(|p| p.fields.get("status")) {
        if let Some(pbjson_types::value::Kind::StringValue(s)) = &status_val.kind {
            assert_eq!(s, "passed");
        }
    }
}

// ── Task b3: the turn runs the approved calls itself, through the normal gate ──

/// A scripted provider that emits a single tool call in its first step, then a
/// structured done in its second — the standard shape for "one pause, then a
/// re-run of the turn after the answer".
fn single_call_then_done(
    call_id: &str,
    tool: &str,
    args: serde_json::Value,
    done_id: &str,
) -> std::sync::Arc<dyn Provider> {
    Arc::new(MockProvider {
        responses: std::sync::Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: call_id.into(),
                    tool_name: tool.into(),
                    args,
                },
                StreamChunk::Done,
            ],
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: done_id.into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({ "message": "done" }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: std::sync::Arc::new(AtomicUsize::new(0)),
        captured_messages: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    })
}

/// A scripted provider that answers its first (and only) step with a
/// structured done — the shape for "the resumed turn, after the answered
/// pause's calls have already been dispatched by the turn itself".
fn done_only(done_id: &str) -> std::sync::Arc<dyn Provider> {
    Arc::new(MockProvider {
        responses: std::sync::Arc::new(vec![vec![
            StreamChunk::ToolCallComplete {
                tool_call_id: done_id.into(),
                tool_name: "structured_done".into(),
                args: serde_json::json!({ "message": "done" }),
            },
            StreamChunk::Done,
        ]]),
        call_idx: std::sync::Arc::new(AtomicUsize::new(0)),
        captured_messages: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    })
}

/// Seeds a log that a re-run of the turn sees as an answered pause. The real
/// `Permissions` ask is already in the log from the paused turn; append by
/// hand only the user's reply and a fresh `turn_start` (as the spine writes
/// before the resumed turn).
fn seed_answered_pause(ws: &TempDir, session_id: &str, reply: &[pb::PermissionsReplyItem]) {
    ensure_session_worktree(ws, session_id);
    let log = crate::session::live::log_path(ws.path(), session_id);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    crate::proto::wire::append(&log, crate::proto::events::permissions_reply(reply)).unwrap();
    crate::proto::wire::append(&log, crate::proto::events::turn_start(Default::default())).unwrap();
}

/// Appends the verifier pause's ask event (the `verified_goal` item) by hand,
/// for tests whose log starts at the answered pause.
fn seed_verifier_ask(ws: &TempDir, session_id: &str, items: &[pb::PermissionItem]) {
    ensure_session_worktree(ws, session_id);
    let log = crate::session::live::log_path(ws.path(), session_id);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    crate::proto::wire::append(&log, crate::proto::events::permissions(items)).unwrap();
}

/// The session worktree must exist (as a real worktree, not a plain dir)
/// before events are appended by hand; `create_session_worktree` is not
/// idempotent, so only create it when the mount point is absent.
fn ensure_session_worktree(ws: &TempDir, session_id: &str) {
    let log = crate::session::live::log_path(ws.path(), session_id);
    if !log.exists() && !crate::session::live::worktree_dir(ws.path(), session_id).exists() {
        crate::git::Repos::production()
            .traces
            .create_session_worktree(ws.path(), session_id)
            .unwrap();
    }
}

fn ask_item_for(id: &str, tool: &str, args: serde_json::Value) -> pb::PermissionItem {
    pb::PermissionItem {
        id: id.into(),
        cmd: format!("{tool} requires permission"),
        reason: String::new(),
        patterns: vec![format!("{tool}:*")],
        tool_name: tool.into(),
        tool_args: crate::proto::events::to_struct(&args),
        preview: None,
    }
}

fn reply_for(id: &str, decision: pb::Decision) -> pb::PermissionsReplyItem {
    pb::PermissionsReplyItem {
        id: id.into(),
        decision: decision as i32,
        text: None,
        scope: pb::Scope::Unspecified as i32,
    }
}

fn tool_results(events: &[Event]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::ToolResult(tr)) => Some((tr.call_id.clone(), tr.output.clone())),
            _ => None,
        })
        .collect()
}

fn b3_input() -> TurnInput {
    TurnInput {
        auto: false,
        max_iter: None,
        preview_policy: crate::config::PreviewPolicy::default(),
        cancel: None,
        sandbox_on: true,
        sandbox_cfg: crate::config::SandboxConfig::default(),
        relay: None,
        initial_git: None,
        processes: vec![],
    }
}

/// Approved call: the resumed turn runs it once through the gate (the shell
/// really executes, with the `[User approved.]` prefix), then the model's done
/// lands normally. An identical call re-issued with the same id on a later
/// turn must be asked about again.
#[tokio::test]
async fn approved_call_runs_once_and_the_identical_next_call_asks() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb3-approved-01";

    // Turn 1: shell touch, supervised, no allow → the gate asks.
    let provider = single_call_then_done(
        "tc-b3-1",
        "shell",
        serde_json::json!({ "cmd": "touch b3.txt", "reason": "b3" }),
        "done-1",
    );
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![shell.arced(), StructuredDoneTool::new().arced()],
        vec![],
        vec![],
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Permissions), "got {result:?}");

    // The gate asked; the file must not exist yet.
    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let asked: Vec<pb::PermissionItem> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::Permissions(p)) => Some(p.items),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(asked.len(), 1, "expected one ask, got {asked:?}");
    assert_eq!(asked[0].id, "tc-b3-1");
    assert!(!ws.path().join("b3.txt").exists());

    // The user approves; the spine appends its turn_start; the turn re-runs.
    seed_answered_pause(
        &ws,
        session_id,
        &[reply_for("tc-b3-1", pb::Decision::Allow)],
    );
    let provider = done_only("done-2");
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![shell.arced(), StructuredDoneTool::new().arced()],
        vec![],
        vec![],
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, TurnResult::Done { .. }),
        "the resumed turn must finish after running the approved call, got {result:?}"
    );

    let events = read_events(&log).unwrap();
    // The approved call ran once (the shell actually touched the file).
    assert!(ws.path().join("b3.txt").exists());
    let approved_results: Vec<String> = tool_results(&events)
        .into_iter()
        .filter(|(id, _)| id == "tc-b3-1")
        .map(|(_, out)| out)
        .collect();
    assert_eq!(
        approved_results.len(),
        1,
        "the approved call must run exactly once, got {approved_results:?}"
    );
    assert!(
        approved_results[0].contains("[User approved.]"),
        "the run must carry the [User approved.] prefix, got: {:?}",
        approved_results[0]
    );

    // A later turn re-issuing the identical call with the same id must be
    // asked again — the approval covered that one call only.
    let asks_before: usize = events
        .iter()
        .filter(|e| matches!(event_kind(e), Some(payload::Kind::Permissions(_))))
        .count();
    let provider = single_call_then_done(
        "tc-b3-1",
        "shell",
        serde_json::json!({ "cmd": "touch b3.txt", "reason": "b3" }),
        "done-3",
    );
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![shell.arced(), StructuredDoneTool::new().arced()],
        vec![],
        vec![],
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Permissions), "got {result:?}");
    let events = read_events(&log).unwrap();
    let asks_after: usize = events
        .iter()
        .filter(|e| matches!(event_kind(e), Some(payload::Kind::Permissions(_))))
        .count();
    assert_eq!(
        asks_after,
        asks_before + 1,
        "an identical repeat must be asked about again"
    );
}

/// Refused call: the resumed turn records it as denied without running the
/// tool, and the model sees `permission denied by user`.
#[tokio::test]
async fn refused_call_is_recorded_as_denied_and_not_run() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb3-refused-01";

    let item = ask_item_for(
        "tc-b3-2",
        "shell",
        serde_json::json!({ "cmd": "touch b3r.txt" }),
    );
    seed_verifier_ask(&ws, session_id, &[item]);
    seed_answered_pause(&ws, session_id, &[reply_for("tc-b3-2", pb::Decision::Deny)]);

    let provider = done_only("done-1");
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![shell.arced(), StructuredDoneTool::new().arced()],
        vec![],
        vec![],
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, TurnResult::Done { .. }),
        "the resumed turn must finish, got {result:?}"
    );

    // The tool never ran.
    assert!(
        !ws.path().join("b3r.txt").exists(),
        "a refused call must not execute"
    );

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let results: Vec<String> = tool_results(&events)
        .into_iter()
        .filter(|(id, _)| id == "tc-b3-2")
        .map(|(_, out)| out)
        .collect();
    assert_eq!(
        results.len(),
        1,
        "the refused call must produce exactly one (blocked) result, got {results:?}"
    );
    assert!(
        results[0].contains("permission denied by user"),
        "the model must see 'permission denied by user', got: {:?}",
        results[0]
    );
}

/// Even a user-approved call still obeys the deny list: `shell:touch *` is
/// denied in config, so the approved call comes back denied, not run.
#[tokio::test]
async fn approved_call_still_obeys_the_deny_list() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb3-deny-01";

    let item = ask_item_for(
        "tc-b3-3",
        "shell",
        serde_json::json!({ "cmd": "touch b3d.txt" }),
    );
    seed_verifier_ask(&ws, session_id, &[item]);
    seed_answered_pause(
        &ws,
        session_id,
        &[reply_for("tc-b3-3", pb::Decision::Allow)],
    );

    let provider = single_call_then_done(
        "tc-b3-1",
        "shell",
        serde_json::json!({ "cmd": "touch b3d.txt" }),
        "done-1",
    );
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let result = run_turn_test_call(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        provider,
        vec![shell.arced(), StructuredDoneTool::new().arced()],
        vec![],
        vec!["shell:touch *".to_string()],
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Done { .. }), "got {result:?}");

    assert!(
        !ws.path().join("b3d.txt").exists(),
        "deny is a hard floor even for an approved id"
    );
    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let results: Vec<String> = tool_results(&events)
        .into_iter()
        .filter(|(id, _)| id == "tc-b3-3")
        .map(|(_, out)| out)
        .collect();
    assert_eq!(results.len(), 1, "got {results:?}");
    assert!(
        results[0].contains("permission denied"),
        "a deny-listed approved call is denied, got: {:?}",
        results[0]
    );
}

/// Reply item for a once-scope Allow (the user approved this one pause only).
fn once_allow_for(id: &str) -> pb::PermissionsReplyItem {
    pb::PermissionsReplyItem {
        id: id.into(),
        decision: pb::Decision::Allow as i32,
        text: None,
        scope: pb::Scope::Once as i32,
    }
}

/// The `verified_goal` ask the verifier pause writes for `cmd`.
fn verifier_ask_for(cmd: &str) -> pb::PermissionItem {
    ask_item_for(
        "verified_goal",
        "shell",
        serde_json::json!({ "cmd": cmd, "reason": "[verified_goal verifier]" }),
    )
}

/// Status strings of the `verified_goal` events, in log order.
fn verifier_statuses(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::Raw(raw)) if raw.r#type == "verified_goal" => raw
                .payload
                .as_ref()
                .and_then(|p| p.fields.get("status"))
                .and_then(|v| match &v.kind {
                    Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.clone()),
                    _ => None,
                }),
            _ => None,
        })
        .collect()
}

/// A once-approved verifier command runs for the verification it was approved
/// for: the completion passes and the turn is Done.
#[tokio::test]
async fn once_approved_verifier_runs() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb4-verifier-01";
    let cmd = "touch verified-b4.txt".to_string();

    let item = verifier_ask_for(&cmd);
    seed_verifier_ask(&ws, session_id, &[item]);
    seed_answered_pause(&ws, session_id, &[once_allow_for("verified_goal")]);

    let (provider, _captured) = make_mock_provider(vec![vec![
        StreamChunk::Text("Task done".into()),
        StreamChunk::Done,
    ]]);
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let caps = make_resolved_profile_with_verifier(
        provider,
        vec![shell.arced()],
        vec![],
        vec![],
        Some(cmd),
        None,
    );
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Done { .. }), "got {result:?}");
    assert!(ws.path().join("verified-b4.txt").exists());

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    assert_eq!(
        verifier_statuses(&events).last().map(String::as_str),
        Some("passed")
    );
}

/// A verifier approval covers only the command the user saw: resuming with a
/// different `--verified-goal` command pauses again and nothing runs.
#[tokio::test]
async fn verifier_approval_does_not_cover_another_command() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb4-verifier-04";
    let approved_cmd = "touch verified-approved-b4.txt".to_string();
    let resumed_cmd = "touch verified-resumed-b4.txt".to_string();

    let item = verifier_ask_for(&approved_cmd);
    seed_verifier_ask(&ws, session_id, &[item]);
    seed_answered_pause(&ws, session_id, &[once_allow_for("verified_goal")]);

    let (provider, _captured) = make_mock_provider(vec![vec![
        StreamChunk::Text("Task done".into()),
        StreamChunk::Done,
    ]]);
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let caps = make_resolved_profile_with_verifier(
        provider,
        vec![shell.arced()],
        vec![],
        vec![],
        Some(resumed_cmd),
        None,
    );
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Permissions), "got {result:?}");
    assert!(
        !ws.path().join("verified-approved-b4.txt").exists(),
        "the approved command must not run for another verifier"
    );
    assert!(
        !ws.path().join("verified-resumed-b4.txt").exists(),
        "the resumed command must pause, not run"
    );

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    assert_eq!(
        verifier_statuses(&events).last().map(String::as_str),
        Some("pending")
    );
}

/// The once approval covers one verification only: when the approved command
/// fails, the model's next completion asks again instead of running it.
#[tokio::test]
async fn once_approval_does_not_cover_the_next_verification() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb4-verifier-02";
    // One simple command (a `;` list would split into two gate items with the
    // same id): the script records each run and fails.
    let script = ws.path().join("verifier-b4.sh");
    std::fs::write(
        &script,
        "#!/bin/bash\necho ran >> verifier-runs-b4.txt\nexit 1\n",
    )
    .unwrap();
    let cmd = format!("bash {}", script.display());

    let item = verifier_ask_for(&cmd);
    seed_verifier_ask(&ws, session_id, &[item]);
    seed_answered_pause(&ws, session_id, &[once_allow_for("verified_goal")]);

    // Two completions: the first is verified (and fails), the second must pause.
    let (provider, _captured) = make_mock_provider(vec![
        vec![StreamChunk::Text("Task done".into()), StreamChunk::Done],
        vec![
            StreamChunk::Text("Task done again".into()),
            StreamChunk::Done,
        ],
    ]);
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let caps = make_resolved_profile_with_verifier(
        provider,
        vec![shell.arced()],
        vec![],
        vec![],
        Some(cmd),
        None,
    );
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Permissions), "got {result:?}");

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    // Ran exactly once: the approved verification.
    let runs = std::fs::read_to_string(ws.path().join("verifier-runs-b4.txt")).unwrap();
    assert_eq!(runs.lines().count(), 1, "got {runs:?}");
    let statuses = verifier_statuses(&events);
    assert_eq!(statuses.first().map(String::as_str), Some("failed"));
    assert_eq!(statuses.last().map(String::as_str), Some("pending"));
}

/// The approved verifier command is not granted to the model: a model shell
/// call with exactly that command still pauses for approval.
#[tokio::test]
async fn once_approved_verifier_is_not_allowed_to_the_model() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sb4-verifier-03";
    let cmd = "touch verified-model-b4.txt".to_string();

    let item = verifier_ask_for(&cmd);
    seed_verifier_ask(&ws, session_id, &[item]);
    seed_answered_pause(&ws, session_id, &[once_allow_for("verified_goal")]);

    let provider = single_call_then_done(
        "tc-b4-1",
        "shell",
        serde_json::json!({ "cmd": cmd, "reason": "b4" }),
        "done-1",
    );
    let shell = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let caps = make_resolved_profile_with_verifier(
        provider,
        vec![shell.arced(), StructuredDoneTool::new().arced()],
        vec![],
        vec![],
        Some(cmd),
        None,
    );
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Permissions), "got {result:?}");
    assert!(!ws.path().join("verified-model-b4.txt").exists());

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let asked_model_call = events.iter().any(|e| match event_kind(e) {
        Some(payload::Kind::Permissions(p)) => p.items.iter().any(|i| i.id == "tc-b4-1"),
        _ => false,
    });
    assert!(
        asked_model_call,
        "the model's identical shell call must pause"
    );
}

/// A `pre_tool` hook that blocks every tool call.
struct BlockingHook;

#[async_trait::async_trait]
impl crate::types::Hook for BlockingHook {
    fn pre_tool(
        &self,
        _ctx: &crate::types::HookContext,
        _rec: &dyn crate::types::Rec,
    ) -> crate::types::HookAction {
        crate::types::HookAction::Block {
            reason: "blocked by test hook".into(),
        }
    }
}

/// A parallel-safe call blocked by a `pre_tool` hook records its `ToolCall`
/// before the `[Blocked by hook]` `ToolResult`, both with the same id.
#[tokio::test]
async fn hook_blocked_parallel_call_is_recorded_with_its_call() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "sc3-hook-block-01";
    std::fs::write(ws.path().join("a.txt"), "hello\n").unwrap();

    let provider = single_call_then_done(
        "tc-hook-block-1",
        "read",
        serde_json::json!({ "file_path": "a.txt" }),
        "done-hook-1",
    );
    let read = crate::tools::ReadTool::new(crate::tools::ToolCtx::new(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
    ));
    let mut caps = make_resolved_profile_with_verifier(
        provider,
        vec![read.arced(), StructuredDoneTool::new().arced()],
        vec!["read".into()],
        vec![],
        None,
        None,
    );
    caps.hooks = vec![Box::new(BlockingHook)];
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Done { .. }), "got {result:?}");

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let seq: Vec<(bool, String)> = events
        .iter()
        .filter_map(|e| match event_kind(e) {
            Some(payload::Kind::ToolCall(tc)) => Some((true, tc.call_id.clone())),
            Some(payload::Kind::ToolResult(tr)) => Some((false, tr.call_id.clone())),
            _ => None,
        })
        .collect();
    let calls: Vec<usize> = seq
        .iter()
        .enumerate()
        .filter(|(_, (is_call, id))| *is_call && id == "tc-hook-block-1")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(calls.len(), 1, "expected one ToolCall, got {seq:?}");
    let results: Vec<String> = tool_results(&events)
        .into_iter()
        .filter(|(id, _)| id == "tc-hook-block-1")
        .map(|(_, out)| out)
        .collect();
    assert_eq!(results.len(), 1, "expected one ToolResult, got {seq:?}");
    assert!(
        results[0].contains("[Blocked by hook]"),
        "got: {:?}",
        results[0]
    );
    let result_pos = seq
        .iter()
        .position(|(is_call, id)| !*is_call && id == "tc-hook-block-1")
        .expect("ToolResult must be in the log");
    assert!(
        calls[0] < result_pos,
        "the ToolCall must precede its ToolResult: {seq:?}"
    );
}

/// A parallel-mode tool that logs `tool:<name>` before it starts running.
struct LoggingParallelTool {
    name: String,
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::types::Tool for LoggingParallelTool {
    fn name(&self) -> &str {
        &self.name
    }
    fn description(&self) -> &str {
        "test parallel probe"
    }
    fn parameters(&self) -> &serde_json::Value {
        &serde_json::Value::Null
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _rec: &dyn crate::types::Rec,
    ) -> Result<serde_json::Value, crate::types::ToolError> {
        self.log.lock().unwrap().push(format!("tool:{}", self.name));
        tokio::task::yield_now().await;
        Ok(serde_json::json!("ok"))
    }
    fn execution_mode(&self) -> crate::types::ExecutionMode {
        crate::types::ExecutionMode::Parallel
    }
}

/// A `pre_tool` hook that logs `hook:<tool_name>` and lets the call through.
struct LoggingHook {
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl crate::types::Hook for LoggingHook {
    fn pre_tool(
        &self,
        ctx: &crate::types::HookContext,
        _rec: &dyn crate::types::Rec,
    ) -> crate::types::HookAction {
        self.log
            .lock()
            .unwrap()
            .push(format!("hook:{}", ctx.tool_name));
        crate::types::HookAction::Continue
    }
}

/// Every `pre_tool` hook of a parallel batch runs before any tool in the batch
/// starts.
#[tokio::test]
async fn parallel_pre_tool_hooks_all_run_before_any_tool_starts() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "b1-parallel-hooks-01";

    let log: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let probe_a = LoggingParallelTool {
        name: "probe_a".into(),
        log: log.clone(),
    };
    let probe_b = LoggingParallelTool {
        name: "probe_b".into(),
        log: log.clone(),
    };
    let provider = Arc::new(MockProvider {
        responses: Arc::new(vec![
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc-par-1".into(),
                    tool_name: "probe_a".into(),
                    args: serde_json::json!({}),
                },
                StreamChunk::ToolCallComplete {
                    tool_call_id: "tc-par-2".into(),
                    tool_name: "probe_b".into(),
                    args: serde_json::json!({}),
                },
                StreamChunk::Done,
            ],
            vec![
                StreamChunk::ToolCallComplete {
                    tool_call_id: "done-par-1".into(),
                    tool_name: "structured_done".into(),
                    args: serde_json::json!({ "message": "done" }),
                },
                StreamChunk::Done,
            ],
        ]),
        call_idx: Arc::new(AtomicUsize::new(0)),
        captured_messages: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let mut caps = make_resolved_profile_with_verifier(
        provider,
        vec![
            probe_a.arced(),
            probe_b.arced(),
            StructuredDoneTool::new().arced(),
        ],
        vec!["probe_a".into(), "probe_b".into()],
        vec![],
        None,
        None,
    );
    caps.hooks = vec![Box::new(LoggingHook { log: log.clone() })];
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(matches!(result, TurnResult::Done { .. }), "got {result:?}");

    // The second step's serial `structured_done` call also passes through a
    // `pre_tool` hook; the batch under test is the two probes.
    let entries: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| !entry.contains("structured_done"))
        .cloned()
        .collect();
    assert_eq!(
        entries,
        vec![
            "hook:probe_a".to_string(),
            "hook:probe_b".to_string(),
            "tool:probe_a".to_string(),
            "tool:probe_b".to_string(),
        ]
    );
}

/// Provider that records `max_tokens` and whether the request carried the
/// compaction instruction, one entry per `stream` call.
struct CompactionCapProvider {
    calls: Arc<std::sync::Mutex<Vec<(Option<u32>, bool)>>>,
}

/// A `pre_tool` hook that cancels the turn's token and blocks.
struct CancellingBlockHook {
    cancel: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl crate::types::Hook for CancellingBlockHook {
    fn pre_tool(
        &self,
        _ctx: &crate::types::HookContext,
        _rec: &dyn crate::types::Rec,
    ) -> crate::types::HookAction {
        self.cancel.cancel();
        crate::types::HookAction::Block {
            reason: "cancelled during hook".into(),
        }
    }
}

/// A stop that arrives while a serial `pre_tool` hook runs cancels the call:
/// the re-check after the hook wins over the hook's block, so the call is not
/// reported to the model as `[Blocked by hook]`.
#[tokio::test]
async fn a_stop_during_a_serial_pre_tool_hook_cancels_the_call() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "b2-serial-hook-cancel-01";

    let probe = ToolDef {
        name: "probe".into(),
        description: "test probe".into(),
        parameters: serde_json::json!({ "type": "object" }),
        execute: Box::new(|_args| {
            Box::pin(async move { Ok(serde_json::Value::String("ok".into())) })
        }),
        permission: None,
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let provider = single_call_then_done(
        "tc-serial-hook-1",
        "probe",
        serde_json::json!({}),
        "done-serial-hook-1",
    );
    let mut caps = make_resolved_profile_with_verifier(
        provider,
        vec![Arc::new(probe), StructuredDoneTool::new().arced()],
        vec!["probe".into()],
        vec![],
        None,
        None,
    );
    caps.hooks = vec![Box::new(CancellingBlockHook {
        cancel: cancel.clone(),
    })];
    let input = TurnInput {
        cancel: Some(cancel),
        ..b3_input()
    };
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        input,
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, TurnResult::Done { .. } | TurnResult::Cancelled),
        "got {result:?}"
    );

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let blocked: Vec<String> = tool_results(&events)
        .into_iter()
        .filter(|(id, out)| id == "tc-serial-hook-1" && out.contains("[Blocked by hook]"))
        .map(|(_, out)| out)
        .collect();
    assert!(
        blocked.is_empty(),
        "a stop during the serial pre_tool hook must cancel the call, not block it: {blocked:?}"
    );
}

/// A `pre_tool` hook that cancels the turn's token and lets the tool go ahead.
struct CancellingContinueHook {
    cancel: tokio_util::sync::CancellationToken,
}

#[async_trait::async_trait]
impl crate::types::Hook for CancellingContinueHook {
    fn pre_tool(
        &self,
        _ctx: &crate::types::HookContext,
        _rec: &dyn crate::types::Rec,
    ) -> crate::types::HookAction {
        self.cancel.cancel();
        crate::types::HookAction::Continue
    }
}

/// A stop that arrives while a serial `pre_tool` hook runs cancels the call
/// even when the hook returns `Continue`: the tool must not run.
#[tokio::test]
async fn a_stop_during_a_serial_pre_tool_hook_continuing_cancels_the_call() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "b2-serial-hook-continue-cancel-01";

    let probe = ToolDef {
        name: "probe".into(),
        description: "test probe".into(),
        parameters: serde_json::json!({ "type": "object" }),
        execute: Box::new(|_args| {
            Box::pin(async move { Ok(serde_json::Value::String("ok".into())) })
        }),
        permission: None,
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let provider = single_call_then_done(
        "tc-serial-hook-continue-1",
        "probe",
        serde_json::json!({}),
        "done-serial-hook-continue-1",
    );
    let mut caps = make_resolved_profile_with_verifier(
        provider,
        vec![Arc::new(probe), StructuredDoneTool::new().arced()],
        vec!["probe".into()],
        vec![],
        None,
        None,
    );
    caps.hooks = vec![Box::new(CancellingContinueHook {
        cancel: cancel.clone(),
    })];
    let input = TurnInput {
        cancel: Some(cancel),
        ..b3_input()
    };
    let result = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        input,
        crate::git::Repos::production(),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, TurnResult::Done { .. } | TurnResult::Cancelled),
        "got {result:?}"
    );

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    let ran: Vec<String> = tool_results(&events)
        .into_iter()
        .filter(|(id, _)| id == "tc-serial-hook-continue-1")
        .map(|(_, out)| out)
        .collect();
    assert!(
        ran.iter().all(|out| out.contains("[Cancelled]")),
        "a stop during the serial pre_tool hook must cancel the call, not run it: {ran:?}"
    );
}

#[async_trait::async_trait]
impl Provider for CompactionCapProvider {
    fn model_id(&self) -> &str {
        "compaction-cap"
    }

    fn base_url(&self) -> &str {
        ""
    }

    async fn stream(
        &self,
        _system: &str,
        messages: &[Message],
        _tools: &[Arc<dyn Tool>],
        params: &crate::config::LlmParamsConfig,
        _tail_context: Option<&str>,
    ) -> Result<
        std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<StreamChunk, ProviderError>> + Send>,
        >,
        ProviderError,
    > {
        let is_compaction = messages
            .last()
            .is_some_and(|m| m.id() == "compaction-instruction");
        self.calls
            .lock()
            .unwrap()
            .push((params.max_tokens, is_compaction));
        let chunks = vec![StreamChunk::Text("done".into()), StreamChunk::Done];
        Ok(Box::pin(stream! {
            for c in chunks {
                yield Ok(c);
            }
        }))
    }
}

/// The summary call is sent with the profile's own `max_tokens`, not capped
/// below a normal turn: a reasoning model's thinking counts against the limit
/// and would truncate the summary.
#[tokio::test]
async fn the_summary_call_is_not_capped_below_a_normal_turn() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "s-compaction-cap-01";

    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider: Arc<dyn Provider> = Arc::new(CompactionCapProvider {
        calls: calls.clone(),
    });
    let mut caps = crate::profile::ResolvedProfile::for_test(provider, vec![], vec![], vec![]);
    caps.context_policy.compaction_threshold_tokens = 1;
    caps.llm_params.max_tokens = Some(20_000);

    let _ = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await;

    let recorded = calls.lock().unwrap().clone();
    let summary_call = recorded
        .iter()
        .find(|(_, is_compaction)| *is_compaction)
        .unwrap_or_else(|| panic!("no compaction call recorded: {recorded:?}"));
    assert_eq!(summary_call.0, Some(20_000), "recorded: {recorded:?}");
}

/// Provider whose every reply is cut off at the output limit.
struct CutOffProvider;

#[async_trait::async_trait]
impl Provider for CutOffProvider {
    fn model_id(&self) -> &str {
        "cut-off"
    }

    fn base_url(&self) -> &str {
        ""
    }

    async fn stream(
        &self,
        _system: &str,
        _messages: &[Message],
        _tools: &[Arc<dyn Tool>],
        _params: &crate::config::LlmParamsConfig,
        _tail_context: Option<&str>,
    ) -> Result<
        std::pin::Pin<
            Box<dyn futures_util::Stream<Item = Result<StreamChunk, ProviderError>> + Send>,
        >,
        ProviderError,
    > {
        let chunks = vec![
            StreamChunk::Text("partial".into()),
            StreamChunk::CutOff,
            StreamChunk::Done,
        ];
        Ok(Box::pin(stream! {
            for c in chunks {
                yield Ok(c);
            }
        }))
    }
}

/// A summary cut off at the model's output limit is not saved, and the session
/// is not built on it: the turn fails saying the summary was cut off.
#[tokio::test]
async fn a_cut_off_summary_is_not_used() {
    let ws = TempDir::new().unwrap();
    init_git_repo(ws.path());
    let session_id = "s-compaction-cutoff-01";

    let provider: Arc<dyn Provider> = Arc::new(CutOffProvider);
    let mut caps = crate::profile::ResolvedProfile::for_test(provider, vec![], vec![], vec![]);
    caps.context_policy.compaction_threshold_tokens = 1;

    let outcome = run_turn_test_call_with_profile(
        ws.path().to_path_buf(),
        ws.path().to_path_buf(),
        session_id.into(),
        caps,
        b3_input(),
        crate::git::Repos::production(),
    )
    .await;

    let log = crate::session::live::log_path(ws.path(), session_id);
    let events = read_events(&log).unwrap();
    assert!(
        events
            .iter()
            .all(|e| !matches!(event_kind(e), Some(payload::Kind::Summary(_)))),
        "a cut-off summary must not be saved"
    );
    let text = match outcome {
        Ok(TurnResult::Failed { message, .. }) => message,
        Err(error) => error.to_string(),
        other => panic!("expected the turn to fail, got {other:?}"),
    };
    assert!(text.contains("cut off"), "failure text: {text}");
}

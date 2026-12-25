//! Shell-command hook implementation. Reads `HookDef` entries from `gait.jsonc`
//! and dispatches them to the appropriate lifecycle point. Hooks do not run
//! `sh -c` here: every hook command goes through a `CommandRunner` (the same
//! door config tools use), which runs it in a sealed per-call process.
//!
//! All six lifecycle events fire shell commands and record a `hook_run` proto event
//! with the full `HookEnv` snapshot — enabling replay and plugin debugging.
//!
//! Sync methods use `tokio::task::block_in_place` to run the async run
//! from within an async context (valid because the caller is always inside
//! Tokio's multi-thread runtime via `run_turn`).

use std::sync::Arc;

use crate::command_runner::{CommandDir, CommandKind, CommandRequest};
use crate::config::HookDef;
use crate::hook_runner::build_env;
use crate::proto::events;
use crate::types::{Hook, HookAction, HookContext, Message};

pub struct ConfigHook {
    def: HookDef,
    runner: Arc<dyn crate::command_runner::CommandRunner>,
}

impl ConfigHook {
    pub fn new(def: HookDef, runner: Arc<dyn crate::command_runner::CommandRunner>) -> Self {
        Self { def, runner }
    }

    fn matches_event(&self, ctx: &HookContext) -> bool {
        self.def.event == ctx.event
    }

    fn matches_tool(&self, ctx: &HookContext) -> bool {
        match &self.def.tool {
            Some(filter) => *filter == ctx.tool_name,
            None => true,
        }
    }

    /// Run the hook command synchronously via block_in_place.
    /// Run the hook command through the CommandRunner.
    async fn run(&self, ctx: &HookContext) -> (i32, String) {
        let request = CommandRequest {
            cmd: self.def.run.clone(),
            dir: CommandDir::Codebase,
            kind: CommandKind::Hook,
            env: build_env(ctx),
        };
        match self.runner.run(request).await {
            Ok(o) => {
                let out = if o.stderr.is_empty() {
                    o.stdout
                } else {
                    format!("{}{}", o.stdout, o.stderr)
                };
                (o.exit_code, out)
            }
            Err(m) => (-1, m),
        }
    }

    /// Run the hook command synchronously via block_in_place.
    fn run_blocking(&self, ctx: &HookContext) -> (i32, String) {
        tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(self.run(ctx)))
    }

    /// Record a hook_run proto event. Non-fatal — failures are silently dropped.
    fn record(
        &self,
        phase: &str,
        exit_code: i32,
        output: &str,
        ctx: &HookContext,
        rec: &dyn crate::types::Rec,
    ) {
        let _ = rec.record(events::hook_run(
            phase,
            &self.def.run,
            exit_code,
            output,
            ctx,
        ));
    }
}

#[async_trait::async_trait]
impl Hook for ConfigHook {
    fn pre_turn(&self, ctx: &HookContext, rec: &dyn crate::types::Rec) -> Option<String> {
        if !self.matches_event(ctx) {
            return None;
        }
        let (exit, output) = self.run_blocking(ctx);
        self.record("pre_turn", exit, &output, ctx, rec);
        if exit == 0 && !output.trim().is_empty() {
            Some(output)
        } else {
            None
        }
    }

    fn pre_step(
        &self,
        ctx: &HookContext,
        rec: &dyn crate::types::Rec,
        _messages: &[Message],
    ) -> Option<Vec<crate::types::MessageMutation>> {
        if !self.matches_event(ctx) {
            return None;
        }
        let (exit, output) = self.run_blocking(ctx);
        self.record("pre_step", exit, &output, ctx, rec);
        // Shell hooks observe pre_step context via GAIT_* env vars but cannot
        // return structured MessageMutations — that requires Rust-side Hook impls.
        // This is intentional: shell hooks at pre_step are observation-only.
        None
    }

    fn post_step(&self, ctx: &HookContext, rec: &dyn crate::types::Rec) {
        if !self.matches_event(ctx) {
            return;
        }
        let (exit, output) = self.run_blocking(ctx);
        self.record("post_step", exit, &output, ctx, rec);
    }

    fn pre_tool(&self, ctx: &HookContext, rec: &dyn crate::types::Rec) -> HookAction {
        if !self.matches_event(ctx) || !self.matches_tool(ctx) {
            return HookAction::Continue;
        }
        let (exit, output) = self.run_blocking(ctx);
        self.record("pre_tool", exit, &output, ctx, rec);
        if exit != 0 {
            HookAction::Block { reason: output }
        } else {
            HookAction::Continue
        }
    }

    async fn post_tool(&self, ctx: &HookContext, rec: &dyn crate::types::Rec) -> Option<String> {
        if !self.matches_event(ctx) || !self.matches_tool(ctx) {
            return None;
        }
        let (exit_code, output) = self.run(ctx).await;
        self.record("post_tool", exit_code, &output, ctx, rec);
        if exit_code != 0 {
            Some(format!(
                "{}\n[hook {} failed (exit {exit_code})]\n{output}",
                ctx.tool_result, self.def.run
            ))
        } else if !output.trim().is_empty() {
            Some(output)
        } else {
            None
        }
    }

    fn post_turn(&self, ctx: &HookContext, rec: &dyn crate::types::Rec) {
        if !self.matches_event(ctx) {
            return;
        }
        let (exit, output) = self.run_blocking(ctx);
        self.record("post_turn", exit, &output, ctx, rec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command_runner::{CommandOutput, CommandRunner};
    use crate::types::Hook;
    use std::path::PathBuf;

    /// Test-only runner: executes the command with `tokio::process` `sh -c`.
    struct ShRunner;

    #[async_trait::async_trait]
    impl CommandRunner for ShRunner {
        async fn run(&self, request: CommandRequest) -> Result<CommandOutput, String> {
            let output = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(request.cmd)
                .envs(request.env)
                .output()
                .await
                .map_err(|e| e.to_string())?;
            Ok(CommandOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            })
        }
    }

    fn hook(event: &str, tool: Option<&str>, run: &str) -> ConfigHook {
        ConfigHook::new(hook_def(event, tool, run), Arc::new(ShRunner))
    }

    /// Test-only recording runner: returns a canned result and records the request.
    struct RecordingRunner {
        result: Result<CommandOutput, String>,
        seen: std::sync::Mutex<Option<CommandRequest>>,
    }

    #[async_trait::async_trait]
    impl CommandRunner for RecordingRunner {
        async fn run(&self, request: CommandRequest) -> Result<CommandOutput, String> {
            *self.seen.lock().unwrap() = Some(request);
            self.result.clone()
        }
    }

    fn recording_hook(
        event: &str,
        result: Result<CommandOutput, String>,
    ) -> (ConfigHook, Arc<RecordingRunner>) {
        let runner = Arc::new(RecordingRunner {
            result,
            seen: std::sync::Mutex::new(None),
        });
        (
            ConfigHook::new(hook_def(event, None, "cmd"), runner.clone()),
            runner,
        )
    }

    fn hook_def(event: &str, tool: Option<&str>, run: &str) -> HookDef {
        HookDef {
            event: event.into(),
            tool: tool.map(str::to_string),
            run: run.into(),
        }
    }

    fn ctx_for(
        event: &str,
        tool_name: &str,
        tool_result: &str,
        args: serde_json::Value,
    ) -> HookContext {
        HookContext {
            event: event.into(),
            tool_name: tool_name.into(),
            tool_call_id: "call-1".into(),
            tool_result: tool_result.into(),
            tool_args: args,
            gait_dir: PathBuf::from("/tmp"),
            codebase: PathBuf::from("/tmp"),
            ..Default::default()
        }
    }

    fn rec() -> crate::proto::Recorder {
        crate::proto::Recorder::detached()
    }

    // ── post_tool ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn post_tool_success_empty_stdout_returns_none() {
        let hook = hook("post_tool", Some("edit"), "exit 0");
        let ctx = ctx_for("post_tool", "edit", "original", serde_json::json!({}));
        assert!(hook.post_tool(&ctx, &rec()).await.is_none());
    }

    #[tokio::test]
    async fn post_tool_success_nonempty_stdout_replaces_result() {
        let hook = hook("post_tool", Some("edit"), "echo 'replaced'");
        let ctx = ctx_for("post_tool", "edit", "original", serde_json::json!({}));
        let result = hook.post_tool(&ctx, &rec()).await.expect("Some expected");
        assert!(result.contains("replaced"), "got: {result}");
        assert!(
            !result.contains("original"),
            "must not keep old result: {result}"
        );
    }

    #[tokio::test]
    async fn post_tool_failure_annotates_original() {
        let hook = hook("post_tool", Some("edit"), "echo 'bad'; exit 1");
        let ctx = ctx_for("post_tool", "edit", "original", serde_json::json!({}));
        let result = hook.post_tool(&ctx, &rec()).await.expect("Some expected");
        assert!(
            result.contains("original"),
            "must preserve original: {result}"
        );
        assert!(
            result.contains("exit 1"),
            "must include exit code: {result}"
        );
    }

    #[tokio::test]
    async fn post_tool_non_matching_tool_skips() {
        let hook = hook("post_tool", Some("edit"), "exit 1");
        let ctx = ctx_for("post_tool", "shell", "original", serde_json::json!({}));
        assert!(hook.post_tool(&ctx, &rec()).await.is_none());
    }

    #[tokio::test]
    async fn post_tool_wrong_event_skips() {
        let hook = hook("pre_tool", Some("edit"), "exit 1");
        let ctx = ctx_for("post_tool", "edit", "original", serde_json::json!({}));
        assert!(hook.post_tool(&ctx, &rec()).await.is_none());
    }

    #[tokio::test]
    async fn post_tool_args_in_env() {
        let hook = hook(
            "post_tool",
            Some("edit"),
            "[ -n \"$GAIT_ARG_FILE_PATH\" ] || exit 1",
        );
        let ctx = ctx_for(
            "post_tool",
            "edit",
            "original",
            serde_json::json!({"file_path": "src/main.rs"}),
        );
        assert!(
            hook.post_tool(&ctx, &rec()).await.is_none(),
            "GAIT_ARG_FILE_PATH must be set"
        );
    }

    #[tokio::test]
    async fn post_tool_publishes_hook_run_event() {
        use crate::proto::gait::log::v1::{event, payload, stream_item};
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), "h")
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), "h", tx);
        let hook = hook("post_tool", Some("edit"), "exit 0");
        let ctx = ctx_for("post_tool", "edit", "orig", serde_json::json!({}));
        let _ = hook.post_tool(&ctx, &rec).await;
        drop(rec);
        let mut saw = false;
        while let Some(item) = rx.recv().await {
            if let Some(stream_item::Item::Event(ev)) = item.item {
                if let Some(event::Body::Payload(p)) = ev.body {
                    if matches!(p.kind, Some(payload::Kind::HookRun(_))) {
                        saw = true;
                    }
                }
            }
        }
        assert!(saw, "post_tool must publish hook_run event");
    }

    // ── pre_tool ─────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn pre_tool_exit_zero_continues() {
        let hook = hook("pre_tool", Some("bash"), "exit 0");
        let ctx = ctx_for("pre_tool", "bash", "", serde_json::json!({}));
        assert_eq!(hook.pre_tool(&ctx, &rec()), HookAction::Continue);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pre_tool_nonzero_blocks_with_reason() {
        let hook = hook("pre_tool", Some("bash"), "echo 'not allowed'; exit 1");
        let ctx = ctx_for("pre_tool", "bash", "", serde_json::json!({}));
        match hook.pre_tool(&ctx, &rec()) {
            HookAction::Block { reason } => {
                assert!(reason.contains("not allowed"), "got: {reason}")
            }
            HookAction::Continue => panic!("expected Block"),
        }
    }

    #[tokio::test]
    async fn pre_tool_non_matching_tool_continues() {
        let hook = hook("pre_tool", Some("bash"), "exit 1");
        let ctx = ctx_for("pre_tool", "read", "", serde_json::json!({}));
        assert_eq!(hook.pre_tool(&ctx, &rec()), HookAction::Continue);
    }

    // ── pre_turn ─────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn pre_turn_empty_stdout_returns_none() {
        let hook = hook("pre_turn", None, "exit 0");
        let ctx = HookContext {
            event: "pre_turn".into(),
            system_prompt: "original".into(),
            ..Default::default()
        };
        assert!(hook.pre_turn(&ctx, &rec()).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pre_turn_nonempty_stdout_replaces_system_prompt() {
        let hook = hook("pre_turn", None, "echo 'new prompt'");
        let ctx = HookContext {
            event: "pre_turn".into(),
            system_prompt: "original".into(),
            ..Default::default()
        };
        let result = hook.pre_turn(&ctx, &rec()).expect("Some expected");
        assert!(result.contains("new prompt"), "got: {result}");
    }

    #[tokio::test]
    async fn pre_turn_wrong_event_skips() {
        let hook = hook("post_turn", None, "echo hi");
        let ctx = HookContext {
            event: "pre_turn".into(),
            ..Default::default()
        };
        assert!(hook.pre_turn(&ctx, &rec()).is_none());
    }

    // ── post_turn ─────────────────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread")]
    async fn post_turn_fires_without_panic() {
        let hook = hook("post_turn", None, "exit 0");
        let ctx = HookContext {
            event: "post_turn".into(),
            turn_outcome: "done".into(),
            ..Default::default()
        };
        hook.post_turn(&ctx, &rec());
    }

    #[tokio::test]
    async fn post_turn_wrong_event_skips() {
        let hook = hook("pre_turn", None, "exit 1");
        let ctx = HookContext {
            event: "post_turn".into(),
            turn_outcome: "done".into(),
            ..Default::default()
        };
        hook.post_turn(&ctx, &rec()); // must not panic
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hook_runs_through_the_command_runner() {
        let (hook, runner) = recording_hook(
            "post_tool",
            Ok(CommandOutput {
                exit_code: 0,
                stdout: "hi".into(),
                stderr: String::new(),
            }),
        );
        let mut ctx = ctx_for("post_tool", "edit", "orig", serde_json::json!({}));
        ctx.gait_dir = PathBuf::from("/tmp/gait");
        ctx.codebase = PathBuf::from("/tmp/code");
        let _ = hook.post_tool(&ctx, &rec()).await;
        let req = runner.seen.lock().unwrap().clone().expect("runner called");
        assert_eq!(req.cmd, "cmd");
        assert_eq!(req.dir, CommandDir::Codebase);
        assert_eq!(req.kind, CommandKind::Hook);
        assert_eq!(
            req.env.get("GAIT_EVENT").map(String::as_str),
            Some("post_tool")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hook_whose_command_did_not_run_blocks_the_tool() {
        let (hook, runner) = recording_hook("pre_tool", Err("no spine".to_string()));
        let ctx = ctx_for("pre_tool", "bash", "", serde_json::json!({}));
        match hook.pre_tool(&ctx, &rec()) {
            HookAction::Block { reason } => assert_eq!(reason, "no spine"),
            HookAction::Continue => panic!("expected Block"),
        }
        assert!(
            runner.seen.lock().unwrap().is_some(),
            "runner must have been called"
        );
    }
}

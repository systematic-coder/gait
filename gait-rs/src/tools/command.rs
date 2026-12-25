//! The reserved `__command` tool: the hand runs one of the user's configured
//! commands (config tools, hooks) under this name. Never offered to the model.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::tools::shell::model_command;
use crate::tools::ToolError;
use crate::types::Tool;

/// Reserved: the hand runs a configured command under this name. Never offered
/// to the model.
pub(crate) const COMMAND_TOOL: &str = "__command";

/// Reserved: the hand runs a shell hook under this name, with only the
/// allowlisted `GAIT_*` variables. Never offered to the model.
pub(crate) const HOOK_TOOL: &str = "__hook";

/// The one builder of a configured command: `crate::tools::shell::model_command(cmd, cwd,
/// command_telemetry)`, then `.envs(env)`, stdin null, stdout and stderr piped.
pub(crate) fn configured_command(
    cmd: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
    command_telemetry: bool,
) -> tokio::process::Command {
    let mut c = tokio::process::Command::from(model_command(cmd, cwd, command_telemetry));
    c.envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    c
}

pub(crate) struct CommandTool {
    pub codebase: PathBuf,
    pub gait_dir: PathBuf,
    pub session_id: String,
    pub command_telemetry: bool,
    pub name: &'static str,
}

fn invalid_cwd(other: Option<&str>) -> String {
    format!("invalid `cwd`: {other:?} (expected \"codebase\" or \"workspace\")")
}

#[async_trait::async_trait]
impl Tool for CommandTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Run one of the user's configured commands."
    }

    fn parameters(&self) -> &Value {
        static PARAMETERS: OnceLock<Value> = OnceLock::new();
        PARAMETERS.get_or_init(|| json!({"type": "object"}))
    }

    async fn execute(&self, args: Value, _rec: &dyn crate::types::Rec) -> Result<Value, ToolError> {
        let cmd = args
            .get("cmd")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ToolError::Execute("missing `cmd`".into()))?;
        let cwd = if self.name == HOOK_TOOL {
            self.codebase.clone()
        } else {
            match args.get("cwd").and_then(|v| v.as_str()) {
                Some("codebase") => self.codebase.clone(),
                Some("workspace") => self.gait_dir.clone(),
                other => return Err(ToolError::Execute(invalid_cwd(other))),
            }
        };
        let mut env: HashMap<String, String> = match args.get("env") {
            None | Some(Value::Null) => HashMap::new(),
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|err| ToolError::Execute(format!("invalid `env`: {err}")))?,
        };
        if self.name == HOOK_TOOL {
            env.retain(|key, _| gait_state::hook_runner::is_hook_env_key(key));
            env.insert("GAIT_DIR".into(), self.gait_dir.display().to_string());
            env.insert("GAIT_CODEBASE".into(), self.codebase.display().to_string());
            env.insert("GAIT_SESSION_ID".into(), self.session_id.clone());
        } else if !env.is_empty() {
            return Err(ToolError::Execute(
                "invalid `env`: a configured command takes no variables".into(),
            ));
        }

        let mut c = configured_command(cmd, &cwd, &env, self.command_telemetry);
        crate::process::scope::configure_own_group(&mut c);
        let child = c
            .spawn()
            .map_err(|err| ToolError::Execute(format!("could not run command: {err}")))?;
        let pid = child.id().map(|p| p as i32).unwrap_or(0);
        crate::process::scope::set_active(pid);
        let output = child
            .wait_with_output()
            .await
            .map_err(|err| ToolError::Execute(format!("command wait failed: {err}")));
        crate::process::scope::clear_active();
        let output = output?;

        Ok(json!({
            "exit_code": output.status.code().unwrap_or(-1),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }))
    }
}

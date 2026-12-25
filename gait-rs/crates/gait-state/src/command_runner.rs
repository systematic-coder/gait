//! The one door a configured command is run through.

use std::collections::HashMap;

/// Which directory a command runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandDir {
    Codebase,
    Workspace,
}

/// Whether the request is a config tool or a hook (which travels under the
/// reserved `__hook` name and keeps only allowlisted `GAIT_*` variables).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    ConfigTool,
    Hook,
}

/// One configured command to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    pub cmd: String,
    pub dir: CommandDir,
    pub kind: CommandKind,
    pub env: HashMap<String, String>,
}

/// What a command that ran produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs one configured command.
#[async_trait::async_trait]
pub trait CommandRunner: Send + Sync {
    /// Err: the command did not run; the text says why.
    async fn run(&self, request: CommandRequest) -> Result<CommandOutput, String>;
}

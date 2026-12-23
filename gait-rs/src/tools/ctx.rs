use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::sandbox::SandboxScope;
use crate::tools::fs_backend::{FsBackend, LocalFs};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum OutputCaptureTarget {
    #[default]
    Returned,
    Spool(PathBuf),
}

impl OutputCaptureTarget {
    pub fn mode(&self) -> crate::types::OutputCaptureMode {
        match self {
            Self::Returned => crate::types::OutputCaptureMode::Returned,
            Self::Spool(_) => crate::types::OutputCaptureMode::Spool,
        }
    }

    pub fn spool_path(&self) -> Option<&std::path::Path> {
        match self {
            Self::Returned => None,
            Self::Spool(path) => Some(path),
        }
    }
}

#[derive(Clone)]
pub struct ToolCtx {
    pub codebase_path: PathBuf,
    pub gait_dir: PathBuf,
    pub session_id: String,
    /// When `Some`, webfetch only allows requests to these hosts.
    /// `None` means no app-level host restriction (kernel seal still applies).
    /// Set by the hand from `Impulse.requested.network` when mode is `Hosts`.
    pub network_allowlist: Option<Vec<String>>,
    /// When `Some`, the kernel sandbox scope the hand is about to seal (or has
    /// sealed) this process with. Lets tools reject an out-of-scope path
    /// up front instead of committing to it and finding out only when the
    /// sandboxed subprocess later fails. `None` means no scope was supplied
    /// (e.g. most unit tests) — callers should skip the containment check.
    pub scope: Option<SandboxScope>,
    /// Typed output-delivery target. Only tools declaring `Spool` receive a
    /// writable path; ordinary tools return their value to the spine.
    pub output_capture: OutputCaptureTarget,
    /// Filesystem backend: [`LocalFs`] (disk, default) or [`BufferedFs`]
    /// (spine-supplied buffer, set by the hand for delegated ops).
    pub fs: Arc<dyn FsBackend>,
    /// The agent's identity, used to sign direct events this tool writes
    /// (`spawn_agent`). `None` when no identity directory was supplied; tools that
    /// need it fail hard rather than writing unsigned events.
    pub identity: Option<Arc<gait_identity::IdentityContext>>,
    /// Wall-clock timeout (seconds) for a foreground `shell` command. Taken from
    /// the config the caller loaded (the hand's one strict load), not re-read.
    pub shell_timeout_secs: u64,
    /// Wall-clock timeout (seconds) for a single ripgrep invocation backed by
    /// grep/ls. Taken from the config the caller loaded, not re-read.
    pub tool_timeout_secs: u64,
    /// Whether a command the model starts gets gait's telemetry settings.
    pub command_telemetry: bool,
}

// Manual Debug so the trait-object `fs` field (which doesn't impl Debug) is
// rendered as a stable placeholder rather than failing the derive.
impl fmt::Debug for ToolCtx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolCtx")
            .field("codebase_path", &self.codebase_path)
            .field("gait_dir", &self.gait_dir)
            .field("session_id", &self.session_id)
            .field("network_allowlist", &self.network_allowlist)
            .field("scope", &self.scope)
            .field("output_capture", &self.output_capture)
            .field("fs", &"<dyn FsBackend>")
            .field("shell_timeout_secs", &self.shell_timeout_secs)
            .field("tool_timeout_secs", &self.tool_timeout_secs)
            .field("command_telemetry", &self.command_telemetry)
            .finish()
    }
}

impl ToolCtx {
    pub fn new(codebase_path: PathBuf, gait_dir: PathBuf, session_id: String) -> Self {
        let defaults = crate::config::GaitConfig::default();
        Self {
            codebase_path,
            gait_dir,
            session_id,
            network_allowlist: None,
            scope: None,
            output_capture: OutputCaptureTarget::Returned,
            fs: Arc::new(LocalFs),
            identity: None,
            shell_timeout_secs: defaults.shell_timeout_secs,
            tool_timeout_secs: defaults.tool_timeout_secs,
            command_telemetry: defaults.command_telemetry,
        }
    }

    /// Takes the command settings from a config the caller has already loaded (the hand's
    /// one strict load), so tools do not read `gait.jsonc` again.
    pub fn with_config(mut self, config: &crate::config::GaitConfig) -> Self {
        self.shell_timeout_secs = config.shell_timeout_secs;
        self.tool_timeout_secs = config.tool_timeout_secs;
        self.command_telemetry = config.command_telemetry;
        self
    }

    pub fn with_identity(mut self, identity: Option<Arc<gait_identity::IdentityContext>>) -> Self {
        self.identity = identity;
        self
    }

    pub fn with_network_allowlist(mut self, hosts: Vec<String>) -> Self {
        self.network_allowlist = Some(hosts);
        self
    }

    pub fn with_scope(mut self, scope: SandboxScope) -> Self {
        self.scope = Some(scope);
        self
    }

    pub fn with_output_spool(mut self, output_path: PathBuf) -> Self {
        self.output_capture = OutputCaptureTarget::Spool(output_path);
        self
    }
}

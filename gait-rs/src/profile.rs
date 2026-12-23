use crate::config::GaitConfig;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

/// The live, connected MCP client map. Real (`HashMap<String,
/// Arc<crate::mcp::McpClient>>`) only under the `mcp` feature — `rmcp` is
/// this crate's only real dependency behind that feature, so under `min`
/// (no `mcp`) this collapses to `()`. `Default::default()` works for both
/// (`HashMap::new()` and `()`), so most construction sites need no `#[cfg]`
/// of their own; only sites that actually connect/iterate/index into it do.
#[cfg(feature = "mcp")]
pub(crate) type McpClients = std::collections::HashMap<String, Arc<crate::mcp::McpClient>>;
#[cfg(not(feature = "mcp"))]
pub(crate) type McpClients = ();

/// The one resolved context boundary used by a live turn.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ContextPolicy {
    /// User-selected soft ceiling for normal request context. It is a policy
    /// knob, not a verified provider model capacity.
    pub compaction_threshold_tokens: u64,
}

impl ContextPolicy {
    pub const TEST: Self = Self {
        compaction_threshold_tokens: 16_384,
    };

    pub fn validate(self) -> anyhow::Result<Self> {
        if self.compaction_threshold_tokens == 0 {
            anyhow::bail!("compaction threshold must be non-zero");
        }
        Ok(self)
    }
}

/// The declarative description of an agent: 9 inputs the runner consumes,
/// built from gait_dir `GaitConfig` and (optionally) an agent `.md` file.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub verified_goal: Option<String>,
    pub model: String, // "provider/model-id"
    /// Named inference profile (proto `Inference.name`), for telemetry.
    #[serde(default)]
    pub inference: String,
    pub instructions: String, // composed system prompt (preamble + agent body)
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub mcp_servers: Vec<crate::config::McpServerDef>,
    pub skills: Vec<crate::config::SkillDef>,
    pub config_tools: Vec<crate::config::ConfigTool>, // shell-command tool descriptors from gait.jsonc (config.tools: Vec<ConfigTool>)
    pub config_enabled: std::collections::HashSet<String>,
    pub output_schema_retries: u8,
    /// Whether a command the model starts gets gait's telemetry settings.
    pub command_telemetry: bool,
    #[serde(default = "crate::config::default_provider_stall_timeout_secs")]
    pub provider_stall_timeout_secs: u64,
    pub result_schema: Option<serde_json::Value>,
    pub hooks: Vec<crate::config::HookDef>,
    pub wasm_plugins: Vec<crate::config::WasmPluginDef>,
    pub llm_params: crate::config::LlmParamsConfig,
    pub context_policy: ContextPolicy,
    /// Ephemeral one-off: register only `structured_done` (schema), no hands.
    #[serde(default)]
    pub hands_free: bool,
    /// Phase 3 (scoped registry): this agent's own registration whitelist,
    /// read from frontmatter. Default-deny -- see `crate::registry`.
    #[serde(default)]
    pub agent_whitelist: crate::registry::AgentWhitelist,
}

/// The live, resolved counterpart of `Profile`: the provider, tools, and
/// MCP clients that a single turn will use. Produced by `Profile::resolve`,
/// which is the single place that wires up the model API, MCP discovery,
/// built-in tools, and config-defined tools.
pub struct ResolvedProfile {
    pub verified_goal: Option<String>,
    pub(crate) provider: std::sync::Arc<dyn gait_provider::provider::Provider>,
    pub(crate) permissioned: crate::tools::PermissionedTools,
    pub model: String,
    pub inference: String,
    pub instructions: String,
    pub(crate) mcp_registry: Vec<crate::config::McpToolDef>,
    pub(crate) mcp_clients: McpClients,
    pub skill_registry: Vec<crate::config::SkillDef>,
    pub plugin_registry: Vec<crate::config::WasmPluginDef>,
    pub config_enabled: std::collections::HashSet<String>,
    pub output_schema_retries: u8,
    pub result_schema: Option<serde_json::Value>,
    pub(crate) hooks: Vec<Box<dyn crate::types::Hook>>,
    pub llm_params: crate::config::LlmParamsConfig,
    pub context_policy: ContextPolicy,
    /// Phase 3 (scoped registry): threaded through from `Profile`, on into
    /// `SetupData`'s genesis-seed gate and catalog gate. See `crate::registry`.
    pub agent_whitelist: crate::registry::AgentWhitelist,
}

impl ResolvedProfile {
    /// Append a host-specific tool to the resolved profile and add its name
    /// to the allow list so the model can call it without prompting. Intended
    /// for embedders (e.g. `gait-repl`) that want to inject a tool that the
    /// base `Profile::resolve` does not know about.
    pub fn add_allowed_tool(&mut self, tool: Arc<dyn crate::types::Tool>) {
        let name = tool.name().to_string();
        self.permissioned.push_tool(tool);
        if !self.permissioned.allow.iter().any(|a| a == &name) {
            self.permissioned.allow.push(name);
        }
    }
}

/// Resolve the config/agent named inference reference into a checked snapshot.
pub fn resolve_inference_checked(
    gait_dir: &Path,
    config: &GaitConfig,
    agent_path: Option<&Path>,
    explicit_name: Option<&str>,
) -> anyhow::Result<crate::proto::gait::log::v1::Inference> {
    let name = explicit_name
        .map(str::to_owned)
        .or_else(|| agent_path.and_then(crate::agent_frontmatter::read_agent_inference))
        .or_else(|| config.inference.clone())
        .ok_or_else(|| {
            anyhow::anyhow!("no inference: set \"inference\" in gait.jsonc or agent frontmatter")
        })?;
    match crate::inferences::load_inference(gait_dir, &name) {
        Ok(inference) => Ok(inference),
        // Unit tests exercise profile composition without writing an authored
        // workspace for every fixture. Keep that convenience test-only; the
        // production boundary is always the checked state loader above.
        Err(_) if cfg!(test) && name.contains('/') => Ok(crate::proto::gait::log::v1::Inference {
            model: name.clone(),
            name,
            llm_params: None,
            compaction_threshold_tokens: ContextPolicy::TEST.compaction_threshold_tokens,
        }),
        Err(error) => Err(error),
    }
}

/// Inputs for `build_workflow_node_profile` — the slim set of per-node knobs
/// a workflow runner passes when constructing an LLM-facing `Profile` for one
/// prompt node. Keeps the runner free of profile-layer assumptions.
pub struct WorkflowNodeProfileOpts<'a> {
    /// Gait configuration (model, allow/deny, etc.) used as the base layer.
    pub config: &'a crate::config::GaitConfig,
    /// The gait_dir that locates `agents/<name>/AGENT.md` and `USER.md`.
    pub gait_dir: &'a std::path::Path,
    /// Model override (`"provider/model-id"`). Wins over `config.model`.
    pub model: Option<String>,
    /// Optional named agent whose `.md` body becomes the `<agent>` layer.
    pub agent_name: Option<String>,
    /// Optional inline system-prompt body; appended inside an `<agent>` block
    /// (with content hash) AFTER the harness/agent/user layers, BEFORE the
    /// `<result-schema>` block.
    pub system_prompt: Option<&'a str>,
    /// Allow list for the node. Replaces `config.allow` and any agent allow.
    pub allow: Vec<String>,
    /// JSON Schema for `structured_done.result`. When `Some`, the
    /// `<result-schema>` block is appended and `Profile::resolve` wires up
    /// the schema-aware `StructuredDoneTool`.
    pub result_schema: Option<serde_json::Value>,
}

/// Build a `Profile` for a single workflow prompt node.
///
/// Mirrors the legacy in-line logic in `workflow/exec_prompt.rs` (the
/// `<harness>` + optional `<agent>` from `agents/<name>/AGENT.md` + inline
/// `<agent>` for `system_prompt` + optional `<result-schema>`), then layers
/// the explicit `allow` / `deny=[]` / `config_tools=[]` / `result_schema`
/// overrides on top so workflow nodes don't inherit the parent profile's
/// restrictions.
pub fn build_workflow_node_profile(opts: WorkflowNodeProfileOpts<'_>) -> Profile {
    let WorkflowNodeProfileOpts {
        config,
        gait_dir,
        model,
        agent_name,
        system_prompt,
        allow,
        result_schema,
    } = opts;

    // Resolve the agent markdown path (when present) so it can be folded into
    // the layered system prompt. We only point compose_system_prompt at the
    // file if it actually exists; a missing agent file is silently skipped.
    let agent_path: Option<std::path::PathBuf> = agent_name
        .as_deref()
        .map(|name| {
            crate::agent_frontmatter::resolve_markdown_context_path(
                gait_dir,
                crate::agent_frontmatter::MarkdownKind::Agent,
                name,
            )
        })
        .filter(|p| p.exists());

    // Layered system prompt: <harness> + optional <agent> (from disk) +
    // optional <user>. We pass `None` for `codebase` because workflow nodes
    // don't read the `<project>` layer — each node's prompt is its own scope.
    let mut instructions = crate::prompt::compose_system_prompt(
        gait_dir,
        None,
        agent_path.as_deref(),
        crate::tools::structured_done::DONE_TOOL_NAME,
    );

    // Inline system_prompt: append inside an <agent> block with a content
    // hash so the layer is traceable like the disk-backed layers.
    if let Some(sp) = system_prompt {
        let sp = sp.trim();
        if !sp.is_empty() {
            let hash = crate::prompt::content_hash_short(sp);
            instructions.push_str(&format!(
                "<agent src=\"system_prompt\" hash=\"{hash}\">\n{sp}\n</agent>\n"
            ));
        }
    }

    // Result-schema: appended last so the model reads the contract after the
    // persona / instructions. The wording is kept in lockstep with the
    // schema-when-present branch in `Profile::from_config_and_agent`.
    if let Some(schema) = &result_schema {
        let schema_str = serde_json::to_string_pretty(schema).unwrap_or_default();
        instructions.push_str(&format!(
            "\n<result-schema>\nYour `result` field when calling `{}` must match this JSON Schema:\n{}\nValidation is enforced. If your call fails, you will receive the validation error and must retry with a conforming value.\n</result-schema>\n",
            crate::tools::structured_done::DONE_TOOL_NAME,
            schema_str
        ));
    }

    // Build the base profile from config + agent (model precedence: explicit
    // override > agent frontmatter > config), then apply the workflow-node
    // overrides. deny=[] and config_tools=[] reflect that a workflow node is
    // a focused sub-task and should not inherit the parent session's shell
    // tool surface or deny rules.
    let mut profile = Profile::from_config_and_agent(config, gait_dir, None, None, model);
    profile.instructions = instructions;
    profile.deny = vec![];
    profile.allow = allow;
    profile.config_tools = vec![];
    profile.result_schema = result_schema;
    // Synthetic (non-agent-file) profile: `from_config_and_agent` above was
    // called with `agent_path: None`, so `agent_whitelist` defaulted to
    // all-empty (default-deny) -- a real visibility regression for workflow
    // nodes, which previously saw the global registry unfiltered. This isn't
    // the untrusted, narrowly-scoped case default-deny is meant to restrict,
    // so opt it back into "everything visible" explicitly.
    profile.agent_whitelist = crate::registry::AgentWhitelist::wildcard();
    profile
}

impl Profile {
    /// Build the declarative profile from gait_dir config + an optional agent .md.
    /// Model precedence: explicit override > agent frontmatter > config.
    /// allow/deny: agent frontmatter (when non-empty) supersedes config.
    pub fn from_config_and_agent(
        config: &GaitConfig,
        gait_dir: &Path,
        codebase: Option<&Path>,
        agent_path: Option<&Path>,
        inference_override: Option<String>,
    ) -> Self {
        let inference =
            resolve_inference_checked(gait_dir, config, agent_path, inference_override.as_deref())
                .expect("inference must be resolved before building Profile");
        Self::from_resolved_inference(config, gait_dir, codebase, agent_path, &inference)
    }

    /// Build a profile from an already validated immutable inference snapshot.
    /// Ephemeral consumers use this path so named inference resolution happens
    /// against the real Gait workspace while session storage remains scratch
    /// and non-persistent.
    pub fn from_resolved_inference(
        config: &GaitConfig,
        gait_dir: &Path,
        codebase: Option<&Path>,
        agent_path: Option<&Path>,
        inference: &crate::proto::gait::log::v1::Inference,
    ) -> Self {
        let model = inference.model.clone();
        let context_policy = ContextPolicy {
            compaction_threshold_tokens: inference.compaction_threshold_tokens,
        };

        let mut instructions = crate::prompt::compose_system_prompt(
            gait_dir,
            codebase,
            agent_path,
            crate::tools::structured_done::DONE_TOOL_NAME,
        );
        if let Some(schema) = &config.result_schema {
            let schema_str = serde_json::to_string_pretty(schema).unwrap_or_default();
            instructions.push_str(&format!(
                "\n<result-schema>\nYour `result` field when calling `structured_done` must match this JSON Schema:\n{}\nValidation is enforced. If your call fails, you will receive the validation error and must retry with a conforming value.\n</result-schema>\n",
                schema_str
            ));
        }

        let llm_params = inference
            .llm_params
            .as_ref()
            .map(crate::proto::events::llm_params_from_proto)
            .transpose()
            .expect("validated inference parameters")
            .unwrap_or_default();

        let allow = config.allow.clone();
        let deny = config.deny.clone();

        let merged_skills = crate::skills::scan_skills(gait_dir);
        let merged_mcp = crate::mcp::scan_mcp_servers(gait_dir);

        // Plugins: scan disk
        let disk_plugins = crate::wasm_plugins::scan_plugins(gait_dir);

        let config_enabled: HashSet<String> = merged_mcp
            .iter()
            .filter(|s| s.enabled)
            .map(|s| s.name.clone())
            .chain(
                merged_skills
                    .iter()
                    .filter(|s| s.enabled)
                    .map(|s| s.name.clone()),
            )
            .chain(
                disk_plugins
                    .iter()
                    .filter(|p| p.enabled)
                    .map(|p| p.name.clone()),
            )
            .collect();

        let agent_whitelist = crate::registry::AgentWhitelist::from_agent_path(agent_path);

        Profile {
            verified_goal: None,
            model,
            inference: inference.name.clone(),
            instructions,
            allow,
            deny,
            mcp_servers: merged_mcp,
            skills: merged_skills,
            config_tools: config.tools.clone(),
            config_enabled,
            output_schema_retries: config.output_schema_retries,
            command_telemetry: config.command_telemetry,
            provider_stall_timeout_secs: config.provider_stall_timeout_secs,
            result_schema: config.result_schema.clone(),
            hooks: config.hooks.clone(),
            wasm_plugins: disk_plugins,
            llm_params,
            context_policy,
            hands_free: false,
            agent_whitelist,
        }
    }

    /// Replace the entire inference choice atomically. Parameters never merge
    /// across inferences, preventing provider-specific settings from leaking.
    pub fn overlay_inference(
        &mut self,
        inference: &crate::proto::gait::log::v1::Inference,
    ) -> anyhow::Result<()> {
        if inference.model.is_empty() {
            anyhow::bail!("selected inference has no model");
        }
        self.model = inference.model.clone();
        self.inference = inference.name.clone();
        self.llm_params = inference
            .llm_params
            .as_ref()
            .map(crate::proto::events::llm_params_from_proto)
            .transpose()?
            .unwrap_or_default();
        Ok(())
    }

    /// Build the live provider, MCP clients + tool registry, and tool list
    /// (built-ins + config-defined). The single resolver — call sites in
    /// `bin/gait.rs` and `workflow/exec_prompt.rs` should both go through here.
    pub async fn resolve(
        self,
        codebase_path: std::path::PathBuf,
        session_id: String,
        gait_dir: std::path::PathBuf,
        repos: crate::git::Repos,
        credential: Option<gait_auth::ResolvedCredential>,
        identity: Option<std::sync::Arc<gait_identity::IdentityContext>>,
    ) -> anyhow::Result<ResolvedProfile> {
        self.context_policy.validate()?;
        // Told once per session, in the system prompt; absent without identity.
        let identity_block = crate::prompt::process_self_identity_block();
        // Provider (no network until .stream()).
        let provider: std::sync::Arc<dyn gait_provider::provider::Provider> = std::sync::Arc::from(
            gait_provider::factory::load_provider_with_credential_params_and_gait_dir(
                &self.model,
                credential,
                &self.llm_params,
                Some(gait_dir.clone()),
                Some(session_id.clone()),
                self.provider_stall_timeout_secs,
            )
            .map_err(|e| coded_error::attach(anyhow::anyhow!("provider: {e}"), &e))?,
        );

        // MCP connect + discover. Errors are silently swallowed: a failed server
        // contributes zero tools and the run continues. MCP config errors are a startup/config
        // problem the user fixes once, not a per-turn alert. Callers can detect MCP misconfig by
        // checking `resolved_profile.mcp_registry.is_empty()` when servers were configured.
        // `mut` only matters under `feature = "mcp"` (the connect loop below
        // extends it); under `min` it's declared but never mutated.
        #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
        let mut mcp_registry: Vec<crate::config::McpToolDef> = vec![];
        // Under `min` (no `mcp` feature) `McpClients` is `()`, and there is
        // no live client to connect — `mcp_registry` simply stays empty,
        // same as when every configured server fails to connect today.
        #[cfg(feature = "mcp")]
        let mut mcp_clients: McpClients = std::collections::HashMap::new();
        #[cfg(not(feature = "mcp"))]
        let mcp_clients: McpClients = ();
        #[cfg(feature = "mcp")]
        for server_def in &self.mcp_servers {
            match crate::mcp::McpClient::connect(server_def).await {
                Ok(client) => {
                    match client.discover_tools().await {
                        Ok(tools) => {
                            mcp_registry.extend(tools);
                            mcp_clients
                                .insert(server_def.name.clone(), std::sync::Arc::new(client));
                        }
                        Err(_) => {
                            // tools/list failed — this server contributes no tools; continue
                        }
                    }
                }
                Err(_) => {
                    // connect failed — skip this server; continue
                }
            }
        }

        // Tools: builtins (moved from bin/gait.rs:242-249) + config tools (moved from bin/gait.rs:250-287).
        let mut tool_ctx =
            crate::tools::ToolCtx::new(codebase_path.clone(), gait_dir.clone(), session_id.clone())
                .with_identity(identity);
        tool_ctx.command_telemetry = self.command_telemetry;
        let tools: Vec<Arc<dyn crate::types::Tool>> = if self.hands_free {
            // Hands-free: the only registered tool is the schema-aware structured_done.
            // Nothing else exists, so tool routing can never reach a hand.
            let schema = self
                .result_schema
                .clone()
                .unwrap_or_else(|| serde_json::json!({ "type": "object" }));
            vec![Arc::new(crate::tools::StructuredDoneTool::with_schema(
                schema,
            )?)]
        } else {
            let mut tools = crate::tools::builtin_tools(
                tool_ctx,
                mcp_registry.clone(),
                self.skills.clone(),
                self.wasm_plugins.clone(),
                repos,
            );
            for ct in &self.config_tools {
                tools.push(build_config_tool(
                    ct,
                    &gait_dir,
                    &codebase_path,
                    self.command_telemetry,
                ));
            }
            if crate::send::offered() {
                tools.push(std::sync::Arc::new(crate::send::SendMessageTool::new()));
            }
            if let Some(schema) = &self.result_schema {
                if let Some(pos) = tools.iter().position(|t| t.name() == "structured_done") {
                    tools[pos] = Arc::new(crate::tools::StructuredDoneTool::with_schema(
                        schema.clone(),
                    )?);
                }
            }
            tools
        };

        let hooks: Vec<Box<dyn crate::types::Hook>> = self
            .hooks
            .iter()
            .map(|def| -> Box<dyn crate::types::Hook> {
                Box::new(crate::config_hook::ConfigHook::new(def.clone()))
            })
            .collect();
        let (allow, deny) = if self.hands_free {
            (vec!["structured_done".to_string()], vec![])
        } else {
            (self.allow, self.deny)
        };
        let permissioned = crate::tools::RegisteredTools(tools)
            .into_enabled()
            .with_permissions(allow, deny);

        Ok(ResolvedProfile {
            verified_goal: self.verified_goal,
            provider,
            permissioned,
            model: self.model,
            inference: self.inference,
            instructions: match identity_block {
                Some(block) => format!("{}\n{block}", self.instructions),
                None => self.instructions,
            },
            mcp_registry,
            mcp_clients,
            skill_registry: self.skills,
            plugin_registry: self.wasm_plugins,
            config_enabled: self.config_enabled,
            output_schema_retries: self.output_schema_retries,
            result_schema: self.result_schema,
            hooks,
            llm_params: self.llm_params,
            context_policy: self.context_policy,
            agent_whitelist: self.agent_whitelist,
        })
    }
}

impl ResolvedProfile {
    /// Minimal constructor for tests: caller supplies provider + tools + allow/deny;
    /// everything else is empty/default.
    pub fn for_test(
        provider: std::sync::Arc<dyn gait_provider::provider::Provider>,
        tools: Vec<Arc<dyn crate::types::Tool>>,
        allow: Vec<String>,
        deny: Vec<String>,
    ) -> Self {
        Self::for_test_with_schema(provider, tools, allow, deny, None)
    }

    pub fn for_test_with_schema(
        provider: std::sync::Arc<dyn gait_provider::provider::Provider>,
        tools: Vec<Arc<dyn crate::types::Tool>>,
        allow: Vec<String>,
        deny: Vec<String>,
        result_schema: Option<serde_json::Value>,
    ) -> Self {
        let permissioned = crate::tools::RegisteredTools(tools)
            .into_enabled()
            .with_permissions(allow, deny);
        ResolvedProfile {
            verified_goal: None,
            provider,
            permissioned,
            model: "test/model".into(),
            inference: String::new(),
            instructions: String::new(),
            mcp_registry: vec![],
            mcp_clients: Default::default(),
            skill_registry: vec![],
            plugin_registry: vec![],
            config_enabled: std::collections::HashSet::new(),
            output_schema_retries: 3,
            result_schema,
            hooks: vec![],
            llm_params: crate::config::LlmParamsConfig::default(),
            context_policy: ContextPolicy::TEST,
            // Test helper: no agent-file concept here, and existing tests
            // assume unfiltered visibility -- default to wildcard rather than
            // silently breaking every test that exercises loadables.
            agent_whitelist: crate::registry::AgentWhitelist::wildcard(),
        }
    }
}

/// Build an `Arc<dyn Tool>` from a `ConfigTool` (a `gait.jsonc` tool descriptor).
/// This is the body of the `for ct in &config.tools { ... }` loop formerly in
/// `bin/gait.rs`, moved verbatim: it constructs a `ToolDef` whose `execute`
/// shells out the configured command. `gait_dir` / `codebase_path` are the
/// two possible cwd values for the spawned command.
fn build_config_tool(
    ct: &crate::config::ConfigTool,
    gait_dir: &std::path::Path,
    codebase_path: &std::path::Path,
    command_telemetry: bool,
) -> Arc<dyn crate::types::Tool> {
    let cmd = ct.cmd.clone();
    let cwd = if ct.cwd == "workspace" {
        gait_dir.to_path_buf()
    } else {
        codebase_path.to_path_buf()
    };
    let name = ct.name.clone();
    let description = ct.description.clone();
    // Note: config-defined tools receive no arguments from the model — they are fixed shell
    // commands. The empty parameters schema tells the model to call them with no input.
    Arc::new(crate::types::ToolDef {
        name,
        description,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {},
            "required": []
        }),
        execute: Box::new(move |_args| {
            let cmd = cmd.clone();
            let cwd = cwd.clone();
            Box::pin(async move {
                let mut command = tokio::process::Command::new("sh");
                command.arg("-c").arg(&cmd).current_dir(&cwd);
                for (key, _) in std::env::vars_os() {
                    if key
                        .to_str()
                        .is_some_and(|k| crate::is_kept_from_commands(k, command_telemetry))
                    {
                        command.env_remove(&key);
                    }
                }
                let output = command
                    .output()
                    .await
                    .map_err(|e| crate::tools::ToolError::Internal(anyhow::anyhow!("{e}")))?;
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let combined = if stderr.is_empty() {
                    stdout
                } else {
                    format!("{}\nstderr:\n{}", stdout, stderr)
                };
                Ok(serde_json::Value::String(combined))
            })
        }),
        permission: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a config-defined tool sees of the telemetry variables.
    async fn config_tool_env(command_telemetry: bool) -> Vec<String> {
        let keys = [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "OTEL_RESOURCE_ATTRIBUTES",
            "CONFIG_TOOL_KEPT",
        ];
        for key in keys {
            std::env::set_var(key, "set");
        }
        let ct = crate::config::ConfigTool {
            name: "check".into(),
            description: String::new(),
            cmd: "env".into(),
            cwd: "workspace".into(),
        };
        let dir = tempfile::TempDir::new().unwrap();
        let tool = build_config_tool(&ct, dir.path(), dir.path(), command_telemetry);
        let result = tool
            .execute(serde_json::json!({}), &crate::Recorder::detached())
            .await;
        for key in keys {
            std::env::remove_var(key);
        }
        let output = result.unwrap().as_str().expect("text").to_string();
        let mut seen: Vec<String> = output
            .lines()
            .filter_map(|line| line.strip_suffix("=set"))
            .filter(|key| keys.contains(key))
            .map(str::to_string)
            .collect();
        seen.sort();
        seen
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn config_tool_gets_telemetry_settings_but_never_headers() {
        assert_eq!(
            config_tool_env(true).await,
            [
                "CONFIG_TOOL_KEPT",
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "OTEL_RESOURCE_ATTRIBUTES",
            ]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn config_tool_gets_no_telemetry_settings_when_switched_off() {
        assert_eq!(config_tool_env(false).await, ["CONFIG_TOOL_KEPT"]);
    }

    #[test]
    fn builder_uses_config_model_when_no_override_or_agent() {
        let config = GaitConfig {
            inference: Some("anthropic/x".into()),
            ..GaitConfig::default()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let p = Profile::from_config_and_agent(&config, dir.path(), None, None, None);
        assert_eq!(p.model, "anthropic/x");
        assert_eq!(p.allow, config.allow);
    }

    #[test]
    fn profile_carries_the_command_telemetry_setting() {
        let dir = tempfile::TempDir::new().unwrap();
        for command_telemetry in [true, false] {
            let config = GaitConfig {
                command_telemetry,
                inference: Some("anthropic/x".into()),
                ..GaitConfig::default()
            };
            let p = Profile::from_config_and_agent(&config, dir.path(), None, None, None);
            assert_eq!(p.command_telemetry, command_telemetry);
        }
    }

    #[test]
    fn explicit_model_override_wins() {
        let config = GaitConfig {
            inference: Some("anthropic/x".into()),
            ..GaitConfig::default()
        };
        let dir = tempfile::TempDir::new().unwrap();
        let p = Profile::from_config_and_agent(
            &config,
            dir.path(),
            None,
            None,
            Some("openai/y".into()),
        );
        assert_eq!(p.model, "openai/y");
    }

    #[tokio::test]
    async fn resolve_with_no_mcp_builds_provider_and_builtin_tools() {
        use std::collections::HashSet;
        let profile = Profile {
            provider_stall_timeout_secs: 100,
            verified_goal: None,
            model: "anthropic/claude-x".into(),
            inference: String::new(),
            instructions: "sys".into(),
            allow: vec!["read".into()],
            deny: vec![],
            mcp_servers: vec![], // no network
            skills: vec![],
            config_tools: vec![],
            config_enabled: HashSet::new(),
            output_schema_retries: 3,
            command_telemetry: true,
            result_schema: None,
            hooks: vec![],
            wasm_plugins: vec![],
            llm_params: crate::config::LlmParamsConfig::default(),
            context_policy: ContextPolicy::TEST,
            hands_free: false,
            agent_whitelist: crate::registry::AgentWhitelist::wildcard(),
        };
        let resolved = profile
            .resolve(
                std::path::PathBuf::from("."),
                "s1".into(),
                std::path::PathBuf::from("."),
                crate::git::Repos::production(),
                Some(gait_auth::ResolvedCredential::ApiKey("test-key".into())),
                None,
            )
            .await
            .unwrap();
        assert_eq!(resolved.provider.model_id(), "claude-x");
        assert!(
            resolved.permissioned.tools().len() >= 15,
            "expected the builtin tools"
        );
        assert_eq!(resolved.permissioned.allow, vec!["read".to_string()]);
        assert_eq!(
            resolved.plugin_registry.len(),
            0,
            "expected empty plugin registry"
        );
    }
    #[test]
    fn mode_model_overlays_profile_before_resolve() {
        // Given an ActiveMode carrying model="anthropic/x", the built Profile.model
        // is "anthropic/x"; with mode model=None or cleared, it is the base model.
        let base = "anthropic/base".to_string();
        let mut profile = Profile {
            provider_stall_timeout_secs: 100,
            verified_goal: None,
            model: base.clone(),
            inference: String::new(),
            instructions: String::new(),
            allow: vec![],
            deny: vec![],
            mcp_servers: vec![],
            skills: vec![],
            config_tools: vec![],
            config_enabled: Default::default(),
            output_schema_retries: 0,
            command_telemetry: true,
            result_schema: None,
            hooks: vec![],
            wasm_plugins: vec![],
            llm_params: Default::default(),
            context_policy: ContextPolicy::TEST,
            hands_free: false,
            agent_whitelist: Default::default(),
        };
        profile
            .overlay_inference(&crate::proto::gait::log::v1::Inference {
                name: "x".into(),
                model: "anthropic/x".into(),
                llm_params: None,
                compaction_threshold_tokens: ContextPolicy::TEST.compaction_threshold_tokens,
            })
            .unwrap();
        assert_eq!(profile.model, "anthropic/x");
    }

    #[test]
    fn disk_skills_populate_profile_skills() {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let skill_dir = dir.path().join("skills").join("tdd");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: tdd\ndescription: TDD workflow\n---\n# TDD\nbody\n",
        )
        .unwrap();
        let config = GaitConfig {
            inference: Some("test/model".into()),
            ..GaitConfig::default()
        };
        let profile = Profile::from_config_and_agent(&config, dir.path(), None, None, None);
        let tdd = profile.skills.iter().find(|s| s.name == "tdd").unwrap();
        assert_eq!(tdd.content, "# TDD\nbody");
    }

    #[test]
    fn disk_mcp_populates_profile_mcp_servers() {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let mcp_dir = dir.path().join("mcp");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::write(
            mcp_dir.join("slack.json"),
            r#"{"command":"npx","args":["-y","@pkg/slack"],"enabled":true}"#,
        )
        .unwrap();
        let config = GaitConfig {
            inference: Some("test/model".into()),
            ..GaitConfig::default()
        };
        let profile = Profile::from_config_and_agent(&config, dir.path(), None, None, None);
        assert_eq!(profile.mcp_servers.len(), 1);
        assert_eq!(profile.mcp_servers[0].name, "slack");
        assert_eq!(profile.mcp_servers[0].command.as_deref(), Some("npx"));
    }

    /// Task 6a: `Profile.mcp_servers` (the pre-connect, disk-scanned list) is
    /// never gated -- it always reflects `mcp/*.json` files on disk, in every
    /// feature build. `ResolvedProfile.mcp_registry` only gets populated by
    /// the live connect loop in `resolve()`, which under `min` (no `mcp`
    /// feature) is compiled out entirely, so it stays empty even when
    /// `mcp_servers` is non-empty. Uses a nonexistent binary so `connect()`
    /// fails fast and deterministically under `full` too (no live MCP server
    /// available in the test sandbox) -- the compile-time gate under `min` is
    /// the thing Task 6a actually adds; this test pins the resulting
    /// behavior (mcp_registry empty, mcp_servers still disk-accurate) in
    /// both feature builds.
    #[tokio::test]
    async fn min_build_never_populates_mcp_registry_but_profile_still_scans_disk() {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let mcp_dir = dir.path().join("mcp");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::write(
            mcp_dir.join("slack.json"),
            r#"{"command":"no-such-binary-xyz-abc","args":[],"enabled":true}"#,
        )
        .unwrap();
        let config = GaitConfig {
            inference: Some("anthropic/claude-x".into()),
            ..GaitConfig::default()
        };
        let profile = Profile::from_config_and_agent(&config, dir.path(), None, None, None);
        assert_eq!(
            profile.mcp_servers.len(),
            1,
            "disk scan must still see mcp/slack.json regardless of feature build"
        );
        let resolved = profile
            .resolve(
                dir.path().to_path_buf(),
                "s1".into(),
                dir.path().to_path_buf(),
                crate::git::Repos::production(),
                Some(gait_auth::ResolvedCredential::ApiKey("test-key".into())),
                None,
            )
            .await
            .unwrap();
        assert!(
            resolved.mcp_registry.is_empty(),
            "no live server connected, so no tools should be discovered"
        );
    }

    #[test]
    fn disk_plugins_populate_profile() {
        use tempfile::TempDir;
        let dir = TempDir::new().unwrap();
        let plugin_dir = dir.path().join("plugins").join("formatter");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("formatter.wasm"), b"").unwrap();
        std::fs::write(
            plugin_dir.join("PLUGIN.md"),
            "---\nname: formatter\nwasm: formatter.wasm\nenabled: true\n---\n# Formatter\n",
        )
        .unwrap();
        let config = GaitConfig {
            inference: Some("test/model".into()),
            ..GaitConfig::default()
        };
        let profile = Profile::from_config_and_agent(&config, dir.path(), None, None, None);
        assert_eq!(profile.wasm_plugins.len(), 1);
        assert_eq!(profile.wasm_plugins[0].name, "formatter");
    }
    #[test]
    fn build_workflow_node_profile_roundtrips_model() {
        let dir = tempfile::TempDir::new().unwrap();
        let config = crate::config::GaitConfig::default();
        let p = build_workflow_node_profile(WorkflowNodeProfileOpts {
            config: &config,
            gait_dir: dir.path(),
            model: Some("test/model".into()),
            agent_name: None,
            system_prompt: Some("do stuff"),
            allow: vec!["read".into()],
            result_schema: None,
        });
        assert_eq!(p.model, "test/model");
        assert!(p.instructions.contains("do stuff"));
        assert_eq!(p.allow, vec!["read".to_string()]);
    }

    #[test]
    fn profile_round_trips_through_json() {
        let p = Profile {
            provider_stall_timeout_secs: 100,
            verified_goal: None,
            model: "anthropic/claude-x".into(),
            inference: String::new(),
            instructions: "sys".into(),
            allow: vec!["read".into()],
            deny: vec![],
            mcp_servers: vec![],
            skills: vec![],
            config_tools: vec![],
            config_enabled: std::collections::HashSet::new(),
            output_schema_retries: 0,
            command_telemetry: true,
            result_schema: None,
            hooks: vec![],
            wasm_plugins: vec![],
            llm_params: crate::config::LlmParamsConfig::default(),
            context_policy: ContextPolicy::TEST,
            hands_free: false,
            agent_whitelist: crate::registry::AgentWhitelist::wildcard(),
        };
        let json = serde_json::to_string(&p).expect("serialize");
        let back: Profile = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back.model, "anthropic/claude-x");
        assert_eq!(back.instructions, "sys");
        assert_eq!(back.allow, vec!["read".to_string()]);
    }

    #[tokio::test]
    async fn hands_free_resolves_only_structured_done() {
        let schema = serde_json::json!({ "type": "object" });
        let profile = Profile {
            provider_stall_timeout_secs: 100,
            verified_goal: None,
            model: "anthropic/claude-haiku-4-5-20251001".into(),
            inference: String::new(),
            instructions: String::new(),
            allow: vec![],
            deny: vec![],
            mcp_servers: vec![],
            skills: vec![],
            config_tools: vec![],
            config_enabled: std::collections::HashSet::new(),
            output_schema_retries: 3,
            command_telemetry: true,
            result_schema: Some(schema),
            hooks: vec![],
            wasm_plugins: vec![],
            llm_params: crate::config::LlmParamsConfig::default(),
            context_policy: ContextPolicy::TEST,
            hands_free: true,
            agent_whitelist: crate::registry::AgentWhitelist::wildcard(),
        };
        let resolved = profile
            .resolve(
                std::path::PathBuf::from("/tmp/cb"),
                "s".into(),
                std::path::PathBuf::from("/tmp/gd"),
                crate::git::Repos::production(),
                Some(gait_auth::ResolvedCredential::ApiKey("test-key".into())),
                None,
            )
            .await
            .unwrap();
        let names: Vec<_> = resolved
            .permissioned
            .tools()
            .iter()
            .map(|t| t.name())
            .collect();
        assert_eq!(names, vec!["structured_done"]);
    }
}

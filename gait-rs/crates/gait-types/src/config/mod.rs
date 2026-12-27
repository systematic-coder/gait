use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub mod defaults;
pub mod resolver;

pub use resolver::{ConfigResolver, Overrides};

/// A config-defined shell-command tool exposed to the model.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ConfigTool {
    /// Name used to invoke the tool.
    pub name: String,
    /// Description shown to the model.
    pub description: String,
    /// Shell command to run.
    pub cmd: String,
    /// Working directory for the command; defaults to `codebase`.
    #[serde(default = "default_cwd")]
    pub cwd: String,
}

fn default_cwd() -> String {
    "codebase".into()
}

fn default_enabled() -> bool {
    true
}

/// Config-level: how to connect to one MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerDef {
    pub name: String,
    /// Ecosystem-standard stdio: executable name (e.g. "npx", "uvx", "node")
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Ecosystem-standard stdio: arguments to pass to the command
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Ecosystem-standard stdio: environment variables to set
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<std::collections::HashMap<String, String>>,
    /// Ecosystem-standard HTTP: URL of an already-running MCP server
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Optional description for the <loadable-index>.
    #[serde(default)]
    pub description: Option<String>,
}

/// Runtime: one tool discovered from an MCP server via tools/list.
/// Populated by McpClient::discover_tools(), not from config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolDef {
    pub server_name: String,
    pub name: String,
    pub description: String,
    pub schema: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDef {
    pub name: String,
    pub description: String,
    pub content: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether this skill is exposed to model-facing catalogs and loading.
    #[serde(default = "default_model_invocable")]
    pub model_invocable: bool,
}

fn default_model_invocable() -> bool {
    true
}

/// Definition of a disk-discovered WASM plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WasmPluginDef {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allow_exec: Vec<String>,
    #[serde(default)]
    pub allow_fs: Vec<String>,
}
/// One entry in the `gait.jsonc` `"hooks"` array, running a shell command at a lifecycle event.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct HookDef {
    /// Lifecycle event: `pre_turn`, `pre_step`, `post_step`, `pre_tool`, `post_tool`, or `post_turn`.
    pub event: String,
    /// Optional tool-name filter, applicable to `pre_tool` and `post_tool`; absent means all tools.
    #[serde(default)]
    pub tool: Option<String>,
    /// Shell command to run; all `GAIT_*` environment variables are set before execution.
    pub run: String,
}

// ── Sandbox ────────────────────────────────────────────────────────────────
// `NetworkConfig` deliberately uses a custom Deserialize (NOT `#[serde(untagged)]`)
// so bare strings get exact, non-silent handling: "*" is All, "off" is Off, and
// anything else (e.g. a bare hostname, or a typo like "all") is a hard parse
// error rather than silently becoming a one-host allowlist. Multi-host allowlists
// must use the JSON array form.

/// Network policy for the sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NetworkConfig {
    /// No network access (default).
    #[default]
    Off,
    /// Allow-list of hostnames.
    Hosts(Vec<String>),
    /// Allow all egress.
    All,
}

impl<'de> serde::Deserialize<'de> for NetworkConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{self, Unexpected};
        struct V;
        impl<'de> de::Visitor<'de> for V {
            type Value = NetworkConfig;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, "false, \"off\", \"*\", or an array of hostnames")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<NetworkConfig, E> {
                if !v {
                    Ok(NetworkConfig::Off)
                } else {
                    Err(E::invalid_value(Unexpected::Bool(v), &self))
                }
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<NetworkConfig, E> {
                match v {
                    "*" => Ok(NetworkConfig::All),
                    "off" => Ok(NetworkConfig::Off),
                    other => Err(E::invalid_value(Unexpected::Str(other), &self)),
                }
            }
            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<NetworkConfig, A::Error> {
                let mut hosts = Vec::new();
                while let Some(h) = seq.next_element::<String>()? {
                    hosts.push(h);
                }
                Ok(NetworkConfig::Hosts(hosts))
            }
        }
        d.deserialize_any(V)
    }
}

impl serde::Serialize for NetworkConfig {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            NetworkConfig::Off => s.serialize_bool(false),
            NetworkConfig::All => s.serialize_str("*"),
            NetworkConfig::Hosts(h) => h.serialize(s),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SandboxConfig {
    /// Whether the sandbox is engaged. Default: true (strict).
    #[serde(default = "default_true")]
    pub on: bool,
    /// Paths the sandbox allows reading from.
    #[serde(default)]
    pub readable: Vec<String>,
    /// Paths the sandbox allows writing to.
    #[serde(default)]
    pub writable: Vec<String>,
    /// Network policy applied to sandboxed processes: `false`/`off` disables, `*` allows all, or an array of hostnames.
    #[serde(default)]
    #[schemars(with = "serde_json::Value")]
    pub network: NetworkConfig,
    /// Shell-only command patterns pre-authorized for extra sandbox scope.
    /// Grants may also include `unsandbox` to run the matching hand without its
    /// kernel seal; the brain remains sandboxed. `sockets` lifts the
    /// `sandbox.deny.connect` list for that one call only; the seal stays on.
    /// Only `shell` tool calls are ever checked against this list — see
    /// `whitelist_match` in gait-state::permissions::matching.
    #[serde(default)]
    pub shell_whitelist: Vec<SandboxWhitelistEntry>,
    /// Per-tool overrides of the built-in sandbox floor (see
    /// `gait_sandbox::ceiling::access_for_tool` for the defaults each tool
    /// gets when not listed here). Unset fields on an entry keep the
    /// built-in default for that dimension.
    #[serde(default)]
    pub tools: std::collections::HashMap<String, ToolAccessOverride>,
    /// Exact files and directories denied inside `readable`/`writable`. Present
    /// in a user's `gait.jsonc` (scaffolded by `gait init`), authoritative once
    /// there — see spec §3. Every entry is a literal path or directory; a
    /// wildcard or relative entry is a config error. Missing sub-fields (not
    /// present at all, distinct from an empty array) fall back to
    /// `default_deny_paths()` via the function-based serde default above.
    #[serde(default)]
    pub deny: DenyConfig,
    /// Fail a tool call instead of running it unsandboxed when the kernel seal
    /// cannot be applied (Landlock missing or disabled, or the apply fails).
    /// Default: false. Read from the hand's local config only, never from the
    /// brain's request.
    #[serde(default)]
    pub require: bool,
    /// Sandbox for hooks. Only this section scopes them. Default: codebase read and write, no network.
    #[serde(default)]
    pub hooks: HookSandbox,
}

/// Enforcement: each entry is an exact file or directory carved out of the
/// granted trees — a denied directory denies its whole subtree, so the `shell`
/// tool is covered too (on Linux Landlock denies the carved paths; on macOS the
/// Seatbelt profile emits the matching `deny` rules). The `read`, `write` and
/// `apply_patch` tools also check this list before any disk I/O
/// (`gait_core::turn::hand::classify_proactive_denial`).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DenyConfig {
    /// Exact files/directories denied within the read scope. This list IS the
    /// effective list — no hidden merge with built-in defaults once present in a
    /// user's config.
    #[serde(default = "crate::config::defaults::default_deny_paths")]
    pub read: Vec<String>,
    /// Exact files/directories denied within the write scope.
    #[serde(default = "crate::config::defaults::default_deny_paths")]
    pub write: Vec<String>,
    /// Exact socket paths a sealed process may not `connect()` to. Unlike
    /// `read`/`write` this list has NO built-in default: absent or empty means
    /// nothing is denied, so no existing config changes behaviour. Same path
    /// forms as the other deny lists (literal absolute / `~` / `$CODEBASE`
    /// paths; no wildcards, no relative entries).
    #[serde(default)]
    pub connect: Vec<String>,
}

impl Default for DenyConfig {
    fn default() -> Self {
        Self {
            read: crate::config::defaults::default_deny_paths(),
            write: crate::config::defaults::default_deny_paths(),
            connect: Vec::new(),
        }
    }
}

/// A shell command pattern and the extra sandbox scope it grants when matched.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SandboxWhitelistEntry {
    /// Shell command pattern to match.
    pub pattern: String,
    /// Extra scope granted by a match, e.g. `network`; `unsandbox` runs the matching hand without its kernel seal; `sockets` lets the matching hand connect to the `sandbox.deny.connect` sockets.
    #[serde(default)]
    pub grants: Vec<String>,
}

/// Per-tool overrides for the built-in sandbox access floor.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ToolAccessOverride {
    /// Override whether this tool may read when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<bool>,
    /// Override whether this tool may write when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<bool>,
    /// Override whether this tool may use the network when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<bool>,
    /// Override whether this tool may use local bind when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_bind: Option<bool>,
}

/// Sandbox access for hooks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct HookSandbox {
    // reads, writes, network, local_bind
    #[serde(flatten)]
    pub access: ToolAccessOverride,
    /// Run hooks without the sandbox. Default: false.
    #[serde(default)]
    pub unsandboxed: bool,
}

fn default_true() -> bool {
    true
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            on: true,
            readable: vec![],
            writable: vec![],
            network: NetworkConfig::default(),
            shell_whitelist: vec![],
            tools: std::collections::HashMap::new(),
            deny: DenyConfig::default(),
            require: false,
            hooks: Default::default(),
        }
    }
}

// ── LLM parameter surface ─────────────────────────────────────────────────────
// These serde structs are the JSON-facing layer (gait.jsonc + agent frontmatter).
// The proto `LlmParams` message family is the log-facing layer.
// Conversion: events::llm_params_to_proto(&LlmParamsConfig) → pb::LlmParams.

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnthropicThinkingConfig {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>, // "adaptive"|"disabled"|"enabled"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>, // "summarized"|"omitted"
}

/// Whether the request forces a tool call. `any`: the model must call one of
/// the offered tools (the default when unset). `auto`: no `tool_choice` is
/// sent. Models that reject forced tool use declare `auto` in their profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicToolChoice {
    Any,
    Auto,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AnthropicLlmParamsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>, // "low"|"medium"|"high"|"xhigh"|"max"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<AnthropicThinkingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<AnthropicToolChoice>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenAILlmParamsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>, // "none"|"minimal"|"low"|"medium"|"high"|"xhigh"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_tools: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GeminiThinkingConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_thoughts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>, // "minimal"|"low"|"medium"|"high"
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GeminiLlmParamsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<GeminiThinkingConfig>,
}

/// Settings for Gait's in-process GGUF provider. The path is deliberately an
/// authored inference setting rather than an environment variable: it becomes
/// part of the selected inference snapshot and therefore of the session log.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalLlmParamsConfig {
    pub model_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_layers: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LlmParamsConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    // NOTE: show_thinking is intentionally absent here — it belongs to GaitConfig
    // as a pure UI render toggle. ThinkingBlock events are always written to the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<AnthropicLlmParamsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<OpenAILlmParamsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gemini: Option<GeminiLlmParamsConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalLlmParamsConfig>,
}

impl LlmParamsConfig {
    /// Merge config-level params with agent-level params. Agent fields win
    /// (agent-specific settings override the workspace defaults).
    pub fn merged_with(self, agent: LlmParamsConfig) -> LlmParamsConfig {
        LlmParamsConfig {
            max_tokens: agent.max_tokens.or(self.max_tokens),
            temperature: agent.temperature.or(self.temperature),
            top_p: agent.top_p.or(self.top_p),
            anthropic: agent.anthropic.or(self.anthropic),
            openai: agent.openai.or(self.openai),
            gemini: agent.gemini.or(self.gemini),
            local: agent.local.or(self.local),
        }
    }
}

/// When to render edit/write previews. `on-ask` (default): only at the permission
/// prompt. `always`: also stream the diff live (ephemeral) for auto/allow-listed
/// tools. `off`: never.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PreviewPolicy {
    #[default]
    OnAsk,
    Always,
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GaitConfig {
    /// The selected model, e.g. "anthropic/claude-sonnet-4-6".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference: Option<String>,
    /// Tool-name / pattern allowlist.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Tool-name / pattern denylist.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Config-defined shell-command tools.
    #[serde(default)]
    pub tools: Vec<ConfigTool>,
    /// Lifecycle hook definitions (event, tool filter, shell command).
    #[serde(default)]
    pub hooks: Vec<HookDef>,
    /// Max retries when an LLM result fails output_schema validation.
    #[serde(default = "default_output_schema_retries")]
    pub output_schema_retries: u8,
    /// Max turn iterations before giving up. Defaults to 100 when absent.
    #[serde(default)]
    pub max_iter: Option<usize>,
    /// Wall-clock timeout (seconds) for a foreground `shell` command. On expiry
    /// the command's process subtree is SIGKILLed and the tool returns exit 124
    /// with a nudge to use `detached:true`. User-set only; the agent never picks it.
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    /// Wall-clock timeout (seconds) for a single ripgrep subprocess invocation
    /// backed by grep/ls. On expiry the tool returns an error result
    /// instead of blocking the turn on a hung `rg` process — the same
    /// unbounded-subprocess risk `shell_timeout_secs` guards against, so it
    /// shares that default. NOT sized to preempt the spine's watchdog: the
    /// watchdog's phase-duration cap is already suppressed while tools are
    /// running (see `SpinePhase::HandsPhase` in `watchdog_breach`,
    /// `turn/spine.rs`) and its only live check during a tool call is brain
    /// ping-liveness, which is unaffected by how long a tool takes. User-set
    /// only; the agent never picks it.
    #[serde(default = "default_tool_timeout_secs")]
    pub tool_timeout_secs: u64,
    /// Seconds without model output (text, reasoning or tool-call data;
    /// keepalives do not count) before a model call is cut off with a stall
    /// timeout. User-set only; the agent never picks it.
    #[serde(default = "default_provider_stall_timeout_secs")]
    pub provider_stall_timeout_secs: u64,
    /// When to render edit/write previews. Defaults to on-ask.
    #[serde(default)]
    pub preview: PreviewPolicy,

    /// JSON Schema that `result` in `structured_done` must conform to.
    /// If set, harness validates and retries on mismatch (up to output_schema_retries).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_schema: Option<serde_json::Value>,

    /// Whether to render thinking/reasoning blocks in the terminal output.
    /// This is a pure UI preference — ThinkingBlock events are ALWAYS written
    /// to the session log regardless of this flag. Default: false.
    #[serde(default)]
    pub show_thinking: bool,

    /// Whether the commands gait runs for the model (shell and config-defined
    /// tools) get gait's telemetry settings, so that tools among them report
    /// into the same collector and trace. Default: true. Set false where a
    /// gait only implements and tests, so a project's tests do not report.
    /// `OTEL_EXPORTER_OTLP_*_HEADERS` are never passed: a header can hold a key.
    #[serde(default = "default_true")]
    pub command_telemetry: bool,

    /// Sandbox policy for shell/process/file execution. Strict-by-default
    /// (`on: true`, empty allow-lists, network off) so that engagement is
    /// safe unless the user explicitly opts in.
    #[serde(default)]
    pub sandbox: SandboxConfig,

    /// User-defined provider entries. A new id adds an OpenAI-chat-wire
    /// provider used as `<id>/<model>`; a built-in id overrides only that
    /// provider's base URL. Syntax-validated in Strict config loads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ProviderConfig>,
}

/// One entry in the `gait.jsonc` `providers` array.
///
/// There is deliberately no `wire` field: user providers speak the OpenAI
/// chat wire only, so there is nothing to choose.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
    /// Provider id used in model strings (`<id>/<model>`). Lowercase
    /// alphanumerics and dashes; a built-in id overrides that provider's
    /// base URL.
    pub id: String,
    /// Base URL of the OpenAI-chat-compatible endpoint.
    pub base_url: String,
    /// Optional NAME of the environment variable holding the API key. Never
    /// a key itself. When absent the auth store is consulted by provider id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Whether the provider needs a key. Defaults to true; set false for a
    /// keyless local server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_key: Option<bool>,
}

fn default_output_schema_retries() -> u8 {
    defaults::default_output_schema_retries()
}

fn default_shell_timeout_secs() -> u64 {
    300
}

fn default_tool_timeout_secs() -> u64 {
    300
}

/// Default seconds without model output before a provider call is cut off.
pub fn default_provider_stall_timeout_secs() -> u64 {
    100
}

impl Default for GaitConfig {
    fn default() -> Self {
        Self {
            inference: None,
            allow: defaults::default_allow(),
            deny: defaults::default_deny(),
            tools: vec![],
            hooks: vec![],
            output_schema_retries: defaults::default_output_schema_retries(),
            max_iter: defaults::default_max_iter(),
            shell_timeout_secs: 300,
            tool_timeout_secs: 300,
            provider_stall_timeout_secs: default_provider_stall_timeout_secs(),
            preview: defaults::default_preview(),
            result_schema: None,
            show_thinking: defaults::default_show_thinking(),
            command_telemetry: true,
            sandbox: defaults::default_sandbox(),
            providers: vec![],
        }
    }
}

/// Syntax-validate the `providers` entries. Called in the Strict branch of
/// `load_config_with` so a bad entry is a loud load error. The key_env
/// suffix/denylist policy (an exfiltration guard) is enforced by the provider
/// registry at install time, not here.
pub fn validate_providers(providers: &[ProviderConfig]) -> anyhow::Result<()> {
    let mut seen: Vec<&str> = Vec::new();
    for entry in providers {
        if !entry
            .id
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            || entry.id.contains('/')
            || !entry
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(invalid(format!(
                "providers entry {:?}: id must match [a-z0-9][a-z0-9-]* (lowercase, digits and dashes, no '/')",
                entry.id
            )));
        }
        let url_ok =
            entry.base_url.starts_with("http://") || entry.base_url.starts_with("https://");
        let rest = if entry.base_url.starts_with("https://") {
            &entry.base_url["https://".len()..]
        } else {
            &entry.base_url["http://".len()..]
        };
        // The part after the scheme must begin like a host (not e.g. ":80" or " x").
        let rest_ok = rest
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '[' || c == '.');
        if !url_ok || !rest_ok {
            return Err(invalid(format!(
                "providers entry {:?}: base_url {:?} must parse as an http or https URL",
                entry.id, entry.base_url
            )));
        }
        if let Some(key_env) = &entry.key_env {
            let first_ok = key_env
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_uppercase() || c == '_');
            if !first_ok
                || !key_env
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
            {
                return Err(invalid(format!(
                    "providers entry {:?}: key_env {:?} must be an environment variable name ([A-Z_][A-Z0-9_]*)",
                    entry.id, key_env
                )));
            }
        }
        if seen.contains(&entry.id.as_str()) {
            return Err(invalid(format!(
                "providers entry {:?}: duplicate provider id",
                entry.id
            )));
        }
        seen.push(&entry.id);
    }
    Ok(())
}

pub fn strip_jsonc_comments(input: &str) -> String {
    input
        .lines()
        .map(|line| {
            // Find // that isn't inside a string (count unescaped " before pos)
            let mut in_string = false;
            let mut prev_char = '\0';
            let chars: Vec<char> = line.chars().collect();
            for i in 0..chars.len() {
                if chars[i] == '"' && prev_char != '\\' {
                    in_string = !in_string;
                }
                if !in_string && i + 1 < chars.len() && chars[i] == '/' && chars[i + 1] == '/' {
                    return line[..i].trim_end().to_string();
                }
                prev_char = chars[i];
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// How `load_config_with` reacts to a *present-but-invalid or unreadable* `gait.jsonc`.
///
/// A missing file is not an error in either policy (the library must not
/// require the config to exist). The split exists because silently defaulting
/// at CLI/REPL entry points was the original footgun: one stray character and
/// gait would run on full defaults (different model, default allow/deny) with
/// no signal, then a later `append_*` could persist on top of the misparse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigLoadPolicy {
    /// Surface parse errors to the caller. Use this at CLI/REPL entry points.
    Strict,
    /// Silently fall back to defaults on parse errors. Use this for the ~20
    /// deep runtime reload sites (tools, spine mid-turn) where surfacing a
    /// parse error mid-tool-call would be worse than the silent default.
    Lenient,
}

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.config")]
pub enum ConfigError {
    #[error("{0}")]
    #[coded(code = "invalid", class = Logical)]
    Invalid(String),
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    coded_error::into_anyhow(ConfigError::Invalid(message.into()))
}

pub fn load_config_with(gait_dir: &Path, policy: ConfigLoadPolicy) -> anyhow::Result<GaitConfig> {
    let path = gait_dir.join("gait.jsonc");
    let raw = match std::fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(read_error) => {
            let missing_path = matches!(
                std::fs::symlink_metadata(&path),
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound
            );
            let dangling_symlink_ancestor = path.ancestors().any(|ancestor| {
                matches!(
                    std::fs::symlink_metadata(ancestor),
                    Ok(metadata) if metadata.file_type().is_symlink()
                        && std::fs::metadata(ancestor).is_err()
                )
            });
            let nothing_there = missing_path && !dangling_symlink_ancestor;
            if read_error.kind() == std::io::ErrorKind::NotFound && nothing_there {
                return Ok(GaitConfig::default());
            }
            return match policy {
                ConfigLoadPolicy::Strict => Err(invalid(format!(
                    "gait.jsonc cannot be read at {}: {read_error}",
                    path.display()
                ))),
                ConfigLoadPolicy::Lenient => Ok(GaitConfig::default()),
            };
        }
    };
    let stripped = strip_jsonc_comments(&raw);
    match serde_json::from_str::<GaitConfig>(&stripped) {
        Ok(config) => match policy {
            ConfigLoadPolicy::Strict => {
                for entry in &config.sandbox.readable {
                    if let Some(problem) = sandbox_path_entry_problem("sandbox.readable", entry) {
                        return Err(invalid(format!(
                            "gait.jsonc at {}: {problem}",
                            path.display()
                        )));
                    }
                }
                for entry in &config.sandbox.writable {
                    if let Some(problem) = sandbox_path_entry_problem("sandbox.writable", entry) {
                        return Err(invalid(format!(
                            "gait.jsonc at {}: {problem}",
                            path.display()
                        )));
                    }
                }
                for (field, entries) in [
                    ("sandbox.deny.read", &config.sandbox.deny.read),
                    ("sandbox.deny.write", &config.sandbox.deny.write),
                    ("sandbox.deny.connect", &config.sandbox.deny.connect),
                ] {
                    for entry in entries {
                        if let Some(problem) = sandbox_deny_entry_problem(field, entry) {
                            return Err(invalid(format!(
                                "gait.jsonc at {}: {problem}",
                                path.display()
                            )));
                        }
                    }
                }
                if let Err(problem) = validate_providers(&config.providers) {
                    return Err(invalid(format!(
                        "gait.jsonc at {}: {problem}",
                        path.display()
                    )));
                }
                if config.provider_stall_timeout_secs == 0 {
                    return Err(invalid(format!(
                        "gait.jsonc at {}: provider_stall_timeout_secs must be at least 1",
                        path.display()
                    )));
                }
                Ok(config)
            }
            ConfigLoadPolicy::Lenient => {
                // Lenient defaults on any invalid content, so a bad provider
                // entry yields an empty providers list (the other settings are
                // kept) and never reaches the registry install step.
                let mut config = config;
                if config.provider_stall_timeout_secs == 0 {
                    config.provider_stall_timeout_secs = default_provider_stall_timeout_secs();
                }
                if validate_providers(&config.providers).is_err() {
                    config.providers.clear();
                }
                Ok(config)
            }
        },
        Err(e) => match policy {
            ConfigLoadPolicy::Strict => Err(invalid(format!(
                "gait.jsonc parse error in {}: {e}",
                path.display()
            ))),
            ConfigLoadPolicy::Lenient => Ok(GaitConfig::default()),
        },
    }
}

/// The path forms a sandbox entry may take: absolute, `~` (`~/...`),
/// `$CODEBASE` (`$CODEBASE/...`). `*` is deliberately absent — only
/// `sandbox.readable` accepts the allow-all, and a deny never does.
pub fn sandbox_entry_anchored(entry: &str) -> bool {
    entry.starts_with('/')
        || entry == "~"
        || entry.starts_with("~/")
        || entry == "$CODEBASE"
        || entry.starts_with("$CODEBASE/")
}

/// Return a problem message for sandbox path entries that could never match an absolute target:
/// a relative entry like `src/` expands to a relative path and is silently
/// dead at enforcement time. Accept absolute paths, `~/...`, `$CODEBASE/...`
/// (and `*` for the readable allow-all).
///
/// Returns `None` when the entry is acceptable.
fn sandbox_path_entry_problem(field: &str, entry: &str) -> Option<String> {
    if sandbox_entry_anchored(entry) || (field == "sandbox.readable" && entry == "*") {
        return None;
    }
    Some(format!(
        "{field} entry {entry:?} is relative and would never match an absolute path; \
         use an absolute path, \"~/...\" or \"$CODEBASE/...\" instead"
    ))
}

/// Return a problem message for `sandbox.deny` entries: a deny is an exact
/// file or directory, so a glob (`*`, `?`, `[`, including a trailing `/**`)
/// and a relative path are both refused — neither can ever name the literal
/// target the caller meant. Same anchoring rule as
/// [`sandbox_path_entry_problem`], minus the `*` allow-all.
///
/// Returns `None` when the entry is acceptable.
pub(crate) fn sandbox_deny_entry_problem(field: &str, entry: &str) -> Option<String> {
    if entry.contains(['*', '?', '[']) {
        return Some(format!(
            "{field} entry {entry:?} is a pattern; a deny is an exact file or directory; \
             write the literal path or the directory"
        ));
    }
    if !sandbox_entry_anchored(entry) {
        return Some(format!(
            "{field} entry {entry:?} is relative and would never match an absolute path; \
             a deny is an exact file or directory; write the literal path or the directory"
        ));
    }
    None
}

/// Infallible, lenient config load — preserves the historical signature so the
/// ~20 deep mid-turn callers (tools, spine, exec_prompt, spawn_agent, etc.) do
/// not need to handle parse errors. New CLI/REPL entry points should use
/// `load_config_with(..., ConfigLoadPolicy::Strict)` instead.
pub fn load_config(gait_dir: &Path) -> GaitConfig {
    // Lenient + unwrap_or_default matches the historical `unwrap_or_default()`
    // on both the file read and the parse. The `Err` branch of
    // `load_config_with(_, Lenient)` is unreachable — Lenient always returns
    // `Ok(default)` on parse failure and `Ok(default)` on missing file —
    // but we keep `unwrap_or_default` so a future invariant violation still
    // degrades to defaults rather than panicking the whole process.
    load_config_with(gait_dir, ConfigLoadPolicy::Lenient).unwrap_or_default()
}
fn append_list_field(field: &str, pattern: &str, path: &Path) -> anyhow::Result<()> {
    let mut obj: serde_json::Map<String, serde_json::Value> = if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        let stripped = strip_jsonc_comments(&raw);
        match serde_json::from_str::<serde_json::Value>(&stripped) {
            Ok(serde_json::Value::Object(m)) => m,
            Ok(_) => {
                return Err(invalid(format!(
                    "gait.jsonc at {}: root is not a JSON object",
                    path.display()
                )))
            }
            Err(e) => {
                return Err(invalid(format!(
                    "gait.jsonc parse error in {}: {e}",
                    path.display()
                )))
            }
        }
    } else {
        serde_json::Map::new()
    };
    let list = obj
        .entry(field)
        .or_insert_with(|| serde_json::Value::Array(vec![]))
        .as_array_mut()
        .ok_or_else(|| {
            invalid(format!(
                "gait.jsonc at {}: {field} field is not an array",
                path.display()
            ))
        })?;
    if !list.iter().any(|v| v.as_str() == Some(pattern)) {
        list.push(serde_json::Value::String(pattern.to_string()));
    }
    let pretty = serde_json::to_string_pretty(&serde_json::Value::Object(obj))?;
    std::fs::write(path, pretty + "\n")?;
    Ok(())
}

pub fn append_allow_pattern(gait_dir: &Path, pattern: &str) -> anyhow::Result<()> {
    append_list_field("allow", pattern, &gait_dir.join("gait.jsonc"))
}

/// Append a value to a list nested at `obj["sandbox"][field]`, creating the
/// sandbox block and/or array if absent. Strips JSONC comments (consistent
/// with pre-existing behavior of `append_list_field`).
fn append_sandbox_field(field: &str, value: &str, path: &Path) -> anyhow::Result<()> {
    if field == "readable" {
        if let Some(problem) = sandbox_path_entry_problem("sandbox.readable", value) {
            return Err(invalid(problem));
        }
    } else if field == "writable" {
        if let Some(problem) = sandbox_path_entry_problem("sandbox.writable", value) {
            return Err(invalid(problem));
        }
    }

    let mut obj: serde_json::Map<String, serde_json::Value> = if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        let stripped = strip_jsonc_comments(&raw);
        match serde_json::from_str::<serde_json::Value>(&stripped) {
            Ok(serde_json::Value::Object(m)) => m,
            Ok(_) => {
                return Err(invalid(format!(
                    "gait.jsonc at {}: root is not a JSON object",
                    path.display()
                )))
            }
            Err(e) => {
                return Err(invalid(format!(
                    "gait.jsonc parse error in {}: {e}",
                    path.display()
                )))
            }
        }
    } else {
        serde_json::Map::new()
    };

    // Navigate/create sandbox block
    let sandbox = obj
        .entry("sandbox")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            invalid(format!(
                "gait.jsonc at {}: 'sandbox' is not an object",
                path.display()
            ))
        })?;

    let list = sandbox
        .entry(field)
        .or_insert_with(|| serde_json::Value::Array(vec![]))
        .as_array_mut()
        .ok_or_else(|| {
            invalid(format!(
                "gait.jsonc at {}: sandbox.{field} is not an array",
                path.display()
            ))
        })?;

    if !list.iter().any(|v| v.as_str() == Some(value)) {
        list.push(serde_json::Value::String(value.to_string()));
    }

    let pretty = serde_json::to_string_pretty(&serde_json::Value::Object(obj))?;
    std::fs::write(path, pretty + "\n")?;
    Ok(())
}

/// Append a path to `gait.jsonc` → `sandbox.writable` (global grant persistence).
pub fn append_sandbox_writable(gait_dir: &Path, path: &str) -> anyhow::Result<()> {
    append_sandbox_field("writable", path, &gait_dir.join("gait.jsonc"))
}

/// Append a path to `gait.jsonc` → `sandbox.readable` (global grant persistence).
pub fn append_sandbox_readable(gait_dir: &Path, path: &str) -> anyhow::Result<()> {
    append_sandbox_field("readable", path, &gait_dir.join("gait.jsonc"))
}

/// Append a host to `gait.jsonc` → `sandbox.network` (global grant persistence).
/// If `sandbox.network` is currently `false` (Off), it becomes `[host]`.
/// If it is `"*"` (All), it stays `"*"` (already maximally permissive).
pub fn append_sandbox_network_host(gait_dir: &Path, host: &str) -> anyhow::Result<()> {
    let path = gait_dir.join("gait.jsonc");
    let mut obj: serde_json::Map<String, serde_json::Value> = if path.exists() {
        let raw = std::fs::read_to_string(&path)?;
        let stripped = strip_jsonc_comments(&raw);
        match serde_json::from_str::<serde_json::Value>(&stripped) {
            Ok(serde_json::Value::Object(m)) => m,
            Ok(_) => {
                return Err(invalid(format!(
                    "gait.jsonc at {}: root is not a JSON object",
                    path.display()
                )))
            }
            Err(e) => {
                return Err(invalid(format!(
                    "gait.jsonc parse error in {}: {e}",
                    path.display()
                )))
            }
        }
    } else {
        serde_json::Map::new()
    };

    let sandbox = obj
        .entry("sandbox")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .ok_or_else(|| {
            invalid(format!(
                "gait.jsonc at {}: 'sandbox' is not an object",
                path.display()
            ))
        })?;

    // If network is "*" (All), nothing to do — already maximally permissive.
    if sandbox.get("network").and_then(|v| v.as_str()) == Some("*") {
        return Ok(());
    }

    // Normalize to an array (handles false / absent / existing array)
    let list = match sandbox.get_mut("network") {
        Some(serde_json::Value::Array(arr)) => arr,
        _ => {
            sandbox.insert("network".to_string(), serde_json::Value::Array(vec![]));
            sandbox["network"].as_array_mut().unwrap()
        }
    };

    if !list.iter().any(|v| v.as_str() == Some(host)) {
        list.push(serde_json::Value::String(host.to_string()));
    }

    let pretty = serde_json::to_string_pretty(&serde_json::Value::Object(obj))?;
    std::fs::write(&path, pretty + "\n")?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod strict_load_io_tests {
    use super::*;
    use tempfile::TempDir;

    fn assert_refused_and_lenient_default(dir: &std::path::Path) {
        let path = dir.join("gait.jsonc");
        let err = load_config_with(dir, ConfigLoadPolicy::Strict)
            .expect_err("Strict must refuse an unreadable gait.jsonc");
        let facts = coded_error::facts_anyhow(&err);
        assert_eq!(facts.code, "gait.config.invalid");
        let message = format!("{err}");
        assert!(message.contains(path.to_str().unwrap()), "{message}");
        assert!(message.contains("cannot be read"), "{message}");
        let lenient = load_config_with(dir, ConfigLoadPolicy::Lenient)
            .expect("Lenient must default on an unreadable gait.jsonc");
        assert_eq!(lenient.inference, GaitConfig::default().inference);
        assert_eq!(lenient.deny, GaitConfig::default().deny);
    }

    #[test]
    fn strict_load_refuses_non_utf8() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("gait.jsonc"), [0xff, 0xfe]).unwrap();
        assert_refused_and_lenient_default(dir.path());
    }

    #[test]
    fn strict_load_refuses_a_directory() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("gait.jsonc")).unwrap();
        assert_refused_and_lenient_default(dir.path());
    }

    #[cfg(unix)]
    #[test]
    fn strict_load_refuses_a_dangling_symlink() {
        let dir = TempDir::new().unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing"), dir.path().join("gait.jsonc"))
            .unwrap();
        assert_refused_and_lenient_default(dir.path());
    }

    #[cfg(unix)]
    #[test]
    fn strict_load_refuses_a_dangling_gait_dir_symlink() {
        let parent = TempDir::new().unwrap();
        let gait_dir = parent.path().join("gait");
        std::os::unix::fs::symlink(parent.path().join("missing"), &gait_dir).unwrap();
        let err = load_config_with(&gait_dir, ConfigLoadPolicy::Strict)
            .expect_err("Strict must refuse a dangling gait directory symlink");
        assert_eq!(coded_error::facts_anyhow(&err).code, "gait.config.invalid");

        let real_parent = TempDir::new().unwrap();
        let link_parent = real_parent.path().join("parent-link");
        std::os::unix::fs::symlink(real_parent.path().join("missing-parent"), &link_parent)
            .unwrap();
        let nested_gait_dir = link_parent.join("gait");
        let err = load_config_with(&nested_gait_dir, ConfigLoadPolicy::Strict)
            .expect_err("Strict must refuse a dangling parent symlink");
        assert_eq!(coded_error::facts_anyhow(&err).code, "gait.config.invalid");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_dir_or_a_live_symlinked_dir_is_default() {
        let parent = TempDir::new().unwrap();
        let missing_dir = parent.path().join("missing");
        let missing = load_config_with(&missing_dir, ConfigLoadPolicy::Strict).unwrap();
        assert_eq!(missing.deny, GaitConfig::default().deny);

        let real_dir = parent.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let linked_dir = parent.path().join("linked");
        std::os::unix::fs::symlink(&real_dir, &linked_dir).unwrap();
        let live_link = load_config_with(&linked_dir, ConfigLoadPolicy::Strict).unwrap();
        assert_eq!(live_link.deny, GaitConfig::default().deny);
    }

    #[test]
    fn strict_load_refuses_when_the_gait_dir_is_a_file() {
        let parent = TempDir::new().unwrap();
        let gait_dir = parent.path().join("gait");
        std::fs::write(&gait_dir, b"not a directory").unwrap();
        assert_refused_and_lenient_default(&gait_dir);
    }

    #[test]
    fn missing_file_is_default_under_both_policies() {
        let dir = TempDir::new().unwrap();
        for policy in [ConfigLoadPolicy::Strict, ConfigLoadPolicy::Lenient] {
            let config = load_config_with(dir.path(), policy).unwrap();
            assert_eq!(config.inference, GaitConfig::default().inference);
            assert_eq!(config.deny, GaitConfig::default().deny);
        }
    }

    #[test]
    fn strict_load_names_the_file_for_a_relative_sandbox_entry() {
        for field in ["readable", "writable"] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("gait.jsonc");
            std::fs::write(&path, format!(r#"{{"sandbox":{{"{field}":["src/"]}}}}"#)).unwrap();
            let err = load_config_with(dir.path(), ConfigLoadPolicy::Strict)
                .expect_err("Strict must refuse a relative sandbox entry");
            assert_eq!(coded_error::facts_anyhow(&err).code, "gait.config.invalid");
            let message = format!("{err}");
            assert!(message.contains(path.to_str().unwrap()), "{message}");
            assert!(message.contains(&format!("sandbox.{field}")), "{message}");
            assert!(message.contains("\"src/\""), "{message}");
        }
    }

    #[test]
    fn append_errors_name_the_file() {
        type Append = fn(&std::path::Path) -> anyhow::Result<()>;
        let cases: Vec<(&str, Append)> = vec![
            ("{", |d| append_allow_pattern(d, "x")),
            ("{", |d| append_sandbox_writable(d, "/abs")),
            ("{", |d| append_sandbox_network_host(d, "example.com")),
            ("[]", |d| append_allow_pattern(d, "x")),
            ("[]", |d| append_sandbox_writable(d, "/abs")),
            ("[]", |d| append_sandbox_network_host(d, "example.com")),
            (r#"{"allow":1}"#, |d| append_allow_pattern(d, "x")),
            (r#"{"sandbox":1}"#, |d| append_sandbox_writable(d, "/abs")),
            (r#"{"sandbox":1}"#, |d| {
                append_sandbox_network_host(d, "example.com")
            }),
            (r#"{"sandbox":{"writable":1}}"#, |d| {
                append_sandbox_writable(d, "/abs")
            }),
        ];
        for (text, append) in cases {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("gait.jsonc");
            std::fs::write(&path, text).unwrap();
            let err = append(dir.path()).expect_err("append must refuse a malformed gait.jsonc");
            assert_eq!(coded_error::facts_anyhow(&err).code, "gait.config.invalid");
            let message = format!("{err}");
            assert!(message.contains(path.to_str().unwrap()), "{message}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
    }
}

#[cfg(test)]
mod schema_tests {
    use super::GaitConfig;

    #[test]
    fn nested_config_schema_documents_every_sandbox_field() {
        let schema = schemars::schema_for!(GaitConfig);

        for type_name in [
            "SandboxConfig",
            "DenyConfig",
            "ConfigTool",
            "HookDef",
            "SandboxWhitelistEntry",
            "ToolAccessOverride",
        ] {
            let definition = schema
                .definitions
                .get(type_name)
                .unwrap_or_else(|| panic!("missing schema definition for {type_name}"));
            let definition = serde_json::to_value(definition).expect("schema definition JSON");
            let properties = definition
                .get("properties")
                .and_then(serde_json::Value::as_object)
                .unwrap_or_else(|| panic!("missing properties for {type_name}"));
            for (field_name, field) in properties {
                assert!(
                    field
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .is_some(),
                    "missing description for {type_name}.{field_name}"
                );
            }
        }
    }
}

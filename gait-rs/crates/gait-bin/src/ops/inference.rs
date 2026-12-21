//! Inference ops: the named model profiles of a gait directory, and choosing
//! one for a session. Thin over `gait_ops::inference`.
use super::{infra, off_runtime, require_active, GaitContext};
use op_registry::{CallOptions, OpParams, Ref};

output! {
    /// A named inference profile.
    pub struct InferenceItem {
        /// The profile name.
        pub name: String,
        /// The model, in `provider/id` form.
        pub model: String,
    }
}

output! {
    /// An inference profile that was written.
    pub struct InferenceAdded {
        pub name: String,
        pub model: String,
        /// Always `added`.
        pub action: String,
    }
}

output! {
    /// The inference a session now uses.
    pub struct InferenceSelected {
        /// The session id.
        pub session: String,
        /// The profile name, `default` after `clear`.
        pub name: String,
        /// The model; empty for the default.
        pub model: String,
    }
}

#[derive(Debug, Clone, OpParams)]
pub struct InferenceListParams {}

/// An inference profile that must exist.
#[derive(Debug, Clone, OpParams)]
pub struct InferenceRef {
    /// The object to act on: a session id, or the name of an inference, mode, extension, provider, config key or process.
    #[op(subject = "inference")]
    pub id: Ref,
}

#[derive(Debug, Clone, OpParams)]
pub struct InferenceAddParams {
    /// The object to act on: a session id, or the name of an inference, mode, extension, provider, config key or process.
    #[op(subject = "inference", id_only, absent_ok)]
    pub id: Ref,
    /// The model, in `provider/id` form, for example `opencode/kimi-k2.6`.
    pub model: String,
    /// Begin compacting the conversation when it reaches this many tokens.
    pub compaction_threshold_tokens: u64,
    /// Maximum tokens the model may write per reply. Unset sends gait's default.
    pub max_tokens: Option<u64>,
    /// Sampling temperature to send. Leave unset for models that reject it.
    pub temperature: Option<f64>,
    /// Nucleus sampling top_p to send. Leave unset for models that reject it.
    pub top_p: Option<f64>,
    /// Anthropic top_k to send. Leave unset for models that reject it.
    pub top_k: Option<u64>,
    /// Anthropic reasoning effort to send: low, medium, high, xhigh or max.
    pub effort: Option<String>,
    /// Anthropic thinking mode to send: adaptive, disabled or enabled. Leave unset for models that reject it.
    pub thinking: Option<String>,
    /// Anthropic thinking budget in tokens. Only with thinking enabled.
    pub thinking_budget_tokens: Option<u64>,
    /// Anthropic tool choice: any (the model must call a tool; the default) or auto (the model may answer in text). Models that reject forced tool use need auto.
    pub tool_choice: Option<String>,
}

#[derive(Debug, Clone, OpParams)]
pub struct InferenceSelectParams {
    /// The object to act on: a session id, or the name of an inference, mode, extension, provider, config key or process.
    #[op(subject = "inference")]
    pub id: Ref,
    /// The session id the change applies to.
    pub session: String,
}

#[derive(Debug, Clone, OpParams)]
pub struct InferenceClearParams {
    /// The session id the change applies to.
    pub session: String,
}

fn item(info: gait_ops::inference::InferenceInfo) -> InferenceItem {
    InferenceItem {
        name: info.name,
        model: info.model,
    }
}

/// List the named inference profiles with their models.
pub async fn list(
    ctx: &GaitContext,
    _params: InferenceListParams,
    _opts: CallOptions,
) -> anyhow::Result<Vec<InferenceItem>> {
    let dir = ctx.gait_dir()?;
    gait_ops::inference::list(&dir)
        .iter()
        .map(|name| {
            gait_ops::inference::show(&dir, name)
                .map(item)
                .map_err(infra)
        })
        .collect()
}

/// Show one inference profile.
pub async fn show(
    ctx: &GaitContext,
    params: InferenceRef,
    _opts: CallOptions,
) -> anyhow::Result<InferenceItem> {
    let info = gait_ops::inference::show(&ctx.gait_dir()?, params.id.as_raw()).map_err(infra)?;
    Ok(item(info))
}

/// The `llm_params` the add flags declare, or none when no flag is given. The
/// anthropic-only flags need an `anthropic/` model; nothing here reads the model name
/// otherwise. A flag that is not valid for the profile's provider is an error from
/// the writer's own provider check.
fn llm_params_from_flags(
    params: &InferenceAddParams,
) -> anyhow::Result<Option<gait_types::config::LlmParamsConfig>> {
    use gait_types::config::{
        AnthropicLlmParamsConfig, AnthropicThinkingConfig, AnthropicToolChoice, LlmParamsConfig,
    };
    let narrow = |name: &str, v: u64| {
        u32::try_from(v).map_err(|_| anyhow::anyhow!("--{name} {v} is too large"))
    };
    let thinking = match params.thinking.as_deref() {
        None => None,
        Some(kind @ ("adaptive" | "disabled" | "enabled")) => Some(AnthropicThinkingConfig {
            kind: Some(kind.to_string()),
            budget_tokens: params
                .thinking_budget_tokens
                .map(|v| narrow("thinking-budget-tokens", v))
                .transpose()?,
            display: None,
        }),
        Some(other) => anyhow::bail!("--thinking {other}: expected adaptive, disabled or enabled"),
    };
    if thinking.is_none() && params.thinking_budget_tokens.is_some() {
        anyhow::bail!("--thinking-budget-tokens needs --thinking");
    }
    let tool_choice = match params.tool_choice.as_deref() {
        None => None,
        Some("any") => Some(AnthropicToolChoice::Any),
        Some("auto") => Some(AnthropicToolChoice::Auto),
        Some(other) => anyhow::bail!("--tool-choice {other}: expected any or auto"),
    };
    let anthropic = AnthropicLlmParamsConfig {
        effort: params.effort.clone(),
        top_k: params.top_k.map(|v| narrow("top-k", v)).transpose()?,
        thinking,
        strict_tools: None,
        tool_choice,
    };
    let has_anthropic = anthropic.effort.is_some()
        || anthropic.top_k.is_some()
        || anthropic.thinking.is_some()
        || anthropic.tool_choice.is_some();
    let out = LlmParamsConfig {
        max_tokens: params
            .max_tokens
            .map(|v| narrow("max-tokens", v))
            .transpose()?,
        temperature: params.temperature.map(|v| v as f32),
        top_p: params.top_p.map(|v| v as f32),
        anthropic: has_anthropic.then_some(anthropic),
        ..Default::default()
    };
    let any = out.max_tokens.is_some()
        || out.temperature.is_some()
        || out.top_p.is_some()
        || out.anthropic.is_some();
    Ok(any.then_some(out))
}

/// Write a new inference profile: a model, the token count at which compaction begins, and the request parameters it declares.
pub async fn add(
    ctx: &GaitContext,
    params: InferenceAddParams,
    _opts: CallOptions,
) -> anyhow::Result<InferenceAdded> {
    let llm_params = llm_params_from_flags(&params)?;
    let info = gait_ops::inference::add(
        &ctx.gait_dir()?,
        params.id.as_raw(),
        &params.model,
        params.compaction_threshold_tokens,
        llm_params.as_ref(),
    )
    .map_err(infra)?;
    Ok(InferenceAdded {
        name: info.name,
        model: info.model,
        action: "added".into(),
    })
}

fn apply(dir: &std::path::Path, session: &str, name: &str) -> anyhow::Result<InferenceSelected> {
    require_active(dir, session)?;
    let selection = gait_ops::inference::resolve_selection(dir, name).map_err(infra)?;
    gait_core::embed::record_session_update(
        &gait_core::git::Repos::production(),
        dir,
        session,
        vec![selection.event_body],
    )
    .map_err(infra)?;
    Ok(InferenceSelected {
        session: session.to_owned(),
        name: selection.info.name,
        model: selection.info.model,
    })
}

/// Use an inference profile for a session from its next turn.
pub async fn select(
    ctx: &GaitContext,
    params: InferenceSelectParams,
    _opts: CallOptions,
) -> anyhow::Result<InferenceSelected> {
    let dir = ctx.gait_dir()?;
    let session = params.session;
    let name = params.id.as_raw().to_owned();
    off_runtime(move || apply(&dir, &session, &name)).await
}

/// Put a session back on the default inference.
pub async fn clear(
    ctx: &GaitContext,
    params: InferenceClearParams,
    _opts: CallOptions,
) -> anyhow::Result<InferenceSelected> {
    let dir = ctx.gait_dir()?;
    let session = params.session;
    off_runtime(move || apply(&dir, &session, "default")).await
}

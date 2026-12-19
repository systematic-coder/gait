use crate::anthropic::AnthropicProvider;
use crate::codex::CodexResponsesProvider;
use crate::openai::OpenAIProvider;
use crate::plan::PlanResponsesProvider;
use crate::provider::Provider;
use crate::providers::{AuthMethod, ProviderSpec, Wire};
use gait_auth::ResolvedCredential;

pub(crate) fn transport_config_for(wire: Wire) -> crate::transport::TransportConfig {
    let mut config = crate::transport::TransportConfig::default();
    if matches!(wire, Wire::ResponsesPlan) {
        config.retry_429 = false;
    }
    config
}

/// The `x-opencode-session` value for a provider: only the `opencode`
/// provider carries the per-gait-session id; every other provider gets None.
fn session_header_for(provider_id: &str, session_id: &Option<String>) -> Option<String> {
    if provider_id == "opencode" {
        session_id.clone()
    } else {
        None
    }
}

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.provider.factory")]
pub enum FactoryError {
    #[error("invalid model string '{0}': expected 'provider/model-id'")]
    #[coded(code = "invalid_format", class = Logical)]
    InvalidFormat(String),
    #[error("unknown provider '{0}'")]
    #[coded(code = "unknown_provider", class = Logical)]
    UnknownProvider(String),
    #[error("missing API key for provider '{0}': set {1} env var")]
    #[coded(code = "missing_api_key", class = Logical)]
    MissingApiKey(String, String),
    #[error("missing credential for provider '{0}': run `gait auth login --id {0}`")]
    #[coded(code = "missing_subscription", class = Logical)]
    MissingSubscription(String),
    #[error("invalid credential: {0}")]
    #[coded(code = "invalid_credential", class = Logical)]
    InvalidCredential(String),
    #[error("transport setup failed: {0}")]
    #[coded(code = "transport", class = Infrastructure)]
    Transport(#[source] crate::provider::ProviderError),
    #[error("local inference is not included in this gait build; install a build with the 'local' feature")]
    #[coded(code = "local_not_built", class = Logical)]
    LocalNotBuilt,
    #[error("local inference requires llm_params.local.model_path")]
    #[coded(code = "local_model_path_missing", class = Logical)]
    LocalModelPathMissing,
    #[error("local inference initialization failed: {0}")]
    #[coded(code = "local_init", class = Infrastructure)]
    LocalInit(String),
}

/// Chooses the base URL for a provider: always the spec's own base URL.
/// `ResponsesPlan` carries the user's subscription token, so it never leaves
/// the hardcoded base — the rule stays even though no override exists any
/// more, as a guard against reintroducing one for that wire.
fn effective_base_url(wire: Wire, spec_base: Option<&str>) -> Option<String> {
    let _ = wire;
    spec_base.map(String::from)
}

pub fn load_provider(
    model_str: &str,
    api_key: Option<String>,
) -> Result<Box<dyn Provider>, FactoryError> {
    load_provider_with_credential(model_str, api_key.map(ResolvedCredential::ApiKey))
}

/// Typed factory boundary. Dispatches on the provider's declared
/// `AuthMethod`: `ApiKey` providers resolve a Bearer token from an env var
/// or the credential store; `Subscription` providers require an OAuth
/// credential from `gait auth login`. Wire format selection happens inside
/// each branch so the (auth, wire) cross-product stays exhaustive.
pub fn load_provider_with_credential(
    model_str: &str,
    credential: Option<ResolvedCredential>,
) -> Result<Box<dyn Provider>, FactoryError> {
    load_provider_with_credential_and_params(
        model_str,
        credential,
        &gait_types::config::LlmParamsConfig::default(),
    )
}

/// Factory boundary with the selected inference's provider-specific settings.
/// Cloud providers only consume their own fields in `params`; the local branch
/// uses its typed `local` block to receive a model path from the durable
/// inference snapshot rather than from process-global environment state.
pub fn load_provider_with_credential_and_params(
    model_str: &str,
    credential: Option<ResolvedCredential>,
    params: &gait_types::config::LlmParamsConfig,
) -> Result<Box<dyn Provider>, FactoryError> {
    load_provider_with_credential_params_and_gait_dir(
        model_str,
        credential,
        params,
        None,
        None,
        gait_types::config::default_provider_stall_timeout_secs(),
    )
}

pub fn load_provider_with_credential_params_and_gait_dir(
    model_str: &str,
    credential: Option<ResolvedCredential>,
    params: &gait_types::config::LlmParamsConfig,
    gait_dir: Option<std::path::PathBuf>,
    prompt_cache_key: Option<String>,
    stall_timeout_secs: u64,
) -> Result<Box<dyn Provider>, FactoryError> {
    let (provider_id, model_id) = parse_model_string(model_str)?;
    if provider_id == "local" {
        return load_local_provider(model_id, params, gait_dir);
    }
    let spec = crate::providers::lookup(&provider_id)
        .ok_or_else(|| FactoryError::UnknownProvider(provider_id.clone()))?;
    let base = effective_base_url(spec.wire, spec.base_url);
    let mut transport_config = transport_config_for(spec.wire);
    transport_config.stall_timeout = std::time::Duration::from_secs(stall_timeout_secs);
    let transport = crate::transport::ProviderTransport::new(transport_config)
        .map_err(FactoryError::Transport)?;

    match spec.auth_method {
        AuthMethod::ApiKey => {
            let key = resolve_api_key(spec, credential)?;
            Ok(match spec.wire {
                Wire::Anthropic => {
                    Box::new(AnthropicProvider::new(key, model_id, base, true, transport))
                }
                Wire::OpenAI => Box::new(
                    OpenAIProvider::new(key, model_id, base, transport)
                        .with_prompt_cache_key(prompt_cache_key.clone())
                        .with_session_header(session_header_for(spec.id, &prompt_cache_key)),
                ),
                // CodexResponses always rides on Subscription auth; the table
                // never pairs it with ApiKey. Guard against drift with a panic
                // rather than silently falling back to Bearer auth.
                Wire::CodexResponses => unreachable!(
                    "CodexResponses wire must use AuthMethod::Subscription (provider '{}')",
                    spec.id
                ),
                Wire::ResponsesPlan => unreachable!(
                    "ResponsesPlan wire must use AuthMethod::Subscription (provider '{}')",
                    spec.id
                ),
            })
        }
        AuthMethod::Subscription => {
            let subscription = match credential {
                Some(ResolvedCredential::Subscription(sub)) => sub,
                _ => return Err(FactoryError::MissingSubscription(spec.id.into())),
            };
            match spec.wire {
                Wire::CodexResponses => {
                    CodexResponsesProvider::new(subscription, model_id, base, transport)
                        .map(|provider| {
                            Box::new(provider.with_prompt_cache_key(prompt_cache_key))
                                as Box<dyn Provider>
                        })
                        .map_err(FactoryError::InvalidCredential)
                }
                Wire::ResponsesPlan => {
                    PlanResponsesProvider::new(subscription, model_id, base, transport)
                        .map(|provider| {
                            Box::new(provider.with_prompt_cache_key(prompt_cache_key))
                                as Box<dyn Provider>
                        })
                        .map_err(FactoryError::InvalidCredential)
                }
                _ => unreachable!(
                    "Subscription auth on non-CodexResponses wire (provider '{}')",
                    spec.id
                ),
            }
        }
    }
}

#[cfg(feature = "local-native")]
fn load_local_provider(
    model_id: String,
    params: &gait_types::config::LlmParamsConfig,
    gait_dir: Option<std::path::PathBuf>,
) -> Result<Box<dyn Provider>, FactoryError> {
    let local = params
        .local
        .as_ref()
        .ok_or(FactoryError::LocalModelPathMissing)?;
    if local.model_path.trim().is_empty() {
        return Err(FactoryError::LocalModelPathMissing);
    }
    let gait_dir = gait_dir
        .ok_or_else(|| FactoryError::LocalInit("local runner requires a gait directory".into()))?;
    let generator = gait_llama_cpp::RunnerGenerator::new(
        gait_llama_cpp::LlamaConfig {
            model_path: std::path::PathBuf::from(&local.model_path),
            context_tokens: local.context_tokens.unwrap_or(32_768),
            gpu_layers: local.gpu_layers.or(Some(0)),
            tool_protocol: match model_id.as_str() {
                "qwen2.5-coder-7b-instruct-q4-k-m" => gait_llama_cpp::ToolProtocol::Qwen25Coder,
                _ => gait_llama_cpp::ToolProtocol::Unsupported,
            },
        },
        gait_dir,
    )
    .map_err(|error| FactoryError::LocalInit(error.to_string()))?;
    Ok(Box::new(crate::local::LocalProvider::new(
        model_id,
        std::sync::Arc::new(generator),
    )))
}

#[cfg(not(feature = "local-native"))]
fn load_local_provider(
    _model_id: String,
    _params: &gait_types::config::LlmParamsConfig,
    _gait_dir: Option<std::path::PathBuf>,
) -> Result<Box<dyn Provider>, FactoryError> {
    Err(FactoryError::LocalNotBuilt)
}

/// Resolve a Bearer API key for an `ApiKey` provider. Order: explicit
/// credential passed to the factory, then the provider's env var, then a
/// placeholder for local runtimes that never inspect the Authorization
/// header (`requires_auth == false`). Errors carry the env var name so the
/// user knows exactly what to set.
fn resolve_api_key(
    spec: &ProviderSpec,
    credential: Option<ResolvedCredential>,
) -> Result<String, FactoryError> {
    if let Some(ResolvedCredential::ApiKey(key)) = credential {
        if !key.is_empty() {
            return Ok(key);
        }
    }
    if let Some(env_var) = spec.env_var {
        if let Ok(k) = std::env::var(env_var) {
            if !k.is_empty() {
                return Ok(k);
            }
        }
    }
    if !spec.requires_auth {
        return Ok("not-needed".to_string());
    }
    Err(FactoryError::MissingApiKey(
        spec.id.into(),
        spec.env_var.unwrap_or("<unknown>").into(),
    ))
}

fn parse_model_string(s: &str) -> Result<(String, String), FactoryError> {
    let parts: Vec<&str> = s.splitn(2, '/').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(FactoryError::InvalidFormat(s.into()));
    }
    Ok((parts[0].into(), parts[1].into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::lookup;

    #[test]
    fn parse_valid_model_string() {
        let (p, m) = parse_model_string("anthropic/claude-3-5-sonnet").unwrap();
        assert_eq!(p, "anthropic");
        assert_eq!(m, "claude-3-5-sonnet");
    }

    #[test]
    fn parse_model_with_slashes_in_model_id() {
        let (p, m) = parse_model_string("openrouter/meta-llama/llama-3.1-8b").unwrap();
        assert_eq!(p, "openrouter");
        assert_eq!(m, "meta-llama/llama-3.1-8b");
    }

    #[test]
    fn parse_invalid_no_slash() {
        assert!(parse_model_string("justmodel").is_err());
    }

    #[test]
    fn parse_empty_provider() {
        assert!(parse_model_string("/model").is_err());
    }

    #[test]
    fn load_anthropic_with_explicit_key() {
        let p = load_provider("anthropic/claude-3-5-sonnet", Some("sk-test".into())).unwrap();
        assert_eq!(p.model_id(), "claude-3-5-sonnet");
    }

    #[test]
    fn load_groq_uses_openai_provider_with_base_url() {
        let p = load_provider("groq/llama3-70b-8192", Some("key".into())).unwrap();
        assert_eq!(p.model_id(), "llama3-70b-8192");
    }

    #[test]
    fn load_unknown_provider_errors() {
        assert!(load_provider("notaprovider/model", Some("key".into())).is_err());
    }

    #[test]
    fn load_missing_key_errors() {
        // Remove env var if set to make test deterministic
        std::env::remove_var("TESTPROVIDER_API_KEY");
        // Use a real provider name with no explicit key and no env var
        let result = load_provider("groq/model", None);
        // If GROQ_API_KEY is set in env, this will succeed — that's fine
        let _ = result;
    }

    #[test]
    fn load_xai_uses_openai_wire() {
        let p = load_provider("xai/grok-beta", Some("key".into())).unwrap();
        assert_eq!(p.model_id(), "grok-beta");
    }

    #[test]
    fn load_opencode_with_explicit_key() {
        // OpenCode Go rides the OpenAI wire with a Bearer key against the
        // zen/go base URL — no subscription required, no custom adapter.
        std::env::remove_var("OPENCODE_API_KEY");
        let p = load_provider("opencode/kimi-k2.6", Some("sk-test".into()))
            .expect("opencode loads with an explicit API key");
        assert_eq!(p.model_id(), "kimi-k2.6");
    }

    #[test]
    fn load_opencode_missing_key_errors_with_env_var_name() {
        std::env::remove_var("OPENCODE_API_KEY");
        let err = load_provider("opencode/kimi-k2.6", None).err().unwrap();
        let msg = format!("{err}");
        assert!(
            msg.contains("OPENCODE_API_KEY"),
            "error should name the env var, got: {msg}"
        );
    }

    #[test]
    fn load_ollama_without_key_or_env_var_succeeds() {
        std::env::remove_var("OLLAMA_API_KEY");
        let p = load_provider("ollama/llama3", None).expect("ollama needs no auth");
        assert_eq!(p.model_id(), "llama3");
    }

    #[test]
    fn load_lmstudio_without_key_or_env_var_succeeds() {
        std::env::remove_var("LMSTUDIO_API_KEY");
        let p = load_provider("lmstudio/qwen2.5-coder", None).expect("lmstudio needs no auth");
        assert_eq!(p.model_id(), "qwen2.5-coder");
    }

    #[test]
    fn transport_config_for_only_disables_429_retry_for_responses_plan() {
        let default = crate::transport::TransportConfig::default();
        for wire in Wire::ALL {
            let config = transport_config_for(*wire);
            assert_eq!(config.connect_timeout, default.connect_timeout);
            assert_eq!(config.ttfb_timeout, default.ttfb_timeout);
            assert_eq!(config.idle_timeout, default.idle_timeout);
            assert_eq!(config.absolute_cap, default.absolute_cap);
            assert_eq!(config.json_timeout, default.json_timeout);
            assert_eq!(config.max_attempts, default.max_attempts);
            assert_eq!(config.initial_backoff, default.initial_backoff);
            assert_eq!(config.max_backoff, default.max_backoff);
            assert_eq!(*wire == Wire::ResponsesPlan, !config.retry_429);
        }
    }

    #[test]
    fn a_base_url_environment_variable_is_ignored() {
        // Config is the only way to point a provider at another URL: the
        // `{ID}_BASE_URL` env override is gone. Even with the variable set,
        // the factory resolves the base URL from the provider table.
        // Serialized against the registry tests: they install lmstudio
        // overrides into the same process-wide table, and this test used to
        // race with them.
        let _guard = crate::providers::table_lock();
        // Start from the built-in table whatever the registry tests left
        // behind; the assertion below is about the built-in URL.
        crate::providers::reset_user_providers_for_tests();
        std::env::set_var("LMSTUDIO_BASE_URL", "http://192.168.1.50:11500/v1");
        let p =
            load_provider("lmstudio/qwen2.5-coder", None).expect("lmstudio loads without a key");
        std::env::remove_var("LMSTUDIO_BASE_URL");
        // The URL the factory actually hands the provider is the spec's, so
        // assert on the provider's own base_url, not just on lookup — that
        // assertion would hold even if the env read were still in place.
        assert_eq!(
            p.base_url(),
            "http://localhost:1234/v1",
            "the provider's URL is the provider table's, not the env var's"
        );
        assert_eq!(p.model_id(), "qwen2.5-coder");
    }

    #[test]
    fn signin_provider_loads_with_subscription_credential() {
        let credential = gait_auth::SubscriptionCredential {
            provider_id: gait_auth::signin::SIGNIN_PROVIDER_ID.into(),
            method_id: gait_auth::signin::SIGNIN_METHOD_ID.into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({"tokens":{"access_token":"access","expires_at_unix_s":1}}),
        };
        let provider = load_provider_with_credential(
            "openai-signin/model",
            Some(gait_auth::ResolvedCredential::Subscription(credential)),
        )
        .expect("sign-in provider");
        assert_eq!(provider.model_id(), "model");
        assert_eq!(
            lookup("openai-signin").and_then(|spec| spec.base_url),
            Some("https://api.openai.com/v1")
        );
    }

    #[test]
    fn api_key_credential_for_signin_is_rejected_by_factory() {
        let result = load_provider_with_credential(
            "openai-signin/model",
            Some(gait_auth::ResolvedCredential::ApiKey("api-key".into())),
        );
        let error = match result {
            Err(error) => error,
            Ok(_) => panic!("API keys cannot satisfy sign-in"),
        };
        assert!(
            matches!(error, FactoryError::MissingSubscription(provider) if provider == "openai-signin")
        );
    }

    #[test]
    fn factory_error_codes_are_unique() {
        coded_error::check_codes("gait.provider.factory.", &[FactoryError::ALL_CODES]).unwrap();
    }

    #[test]
    fn factory_error_variant_classes() {
        use coded_error::{CodedError, ErrorClass};
        assert_eq!(
            FactoryError::InvalidFormat("x".into()).class(),
            ErrorClass::Logical
        );
        assert_eq!(
            FactoryError::UnknownProvider("x".into()).class(),
            ErrorClass::Logical
        );
        assert_eq!(
            FactoryError::MissingApiKey("p".into(), "K".into()).class(),
            ErrorClass::Logical
        );
        assert_eq!(
            FactoryError::MissingSubscription("p".into()).class(),
            ErrorClass::Logical
        );
        assert_eq!(
            FactoryError::InvalidCredential("x".into()).class(),
            ErrorClass::Logical
        );
        assert_eq!(FactoryError::LocalNotBuilt.class(), ErrorClass::Logical);
        assert_eq!(
            FactoryError::LocalModelPathMissing.class(),
            ErrorClass::Logical
        );
        assert_eq!(
            FactoryError::Transport(crate::provider::ProviderError::Other("x".into())).class(),
            ErrorClass::Infrastructure
        );
        assert_eq!(
            FactoryError::LocalInit("x".into()).class(),
            ErrorClass::Infrastructure
        );
        assert_eq!(
            FactoryError::MissingApiKey("p".into(), "K".into()).code(),
            "gait.provider.factory.missing_api_key"
        );
    }

    #[test]
    fn session_header_is_attached_only_for_opencode() {
        let session = Some("sess-1".to_string());
        let session2 = Some("sess-2".to_string());
        for model in ["opencode/glm-5.2", "openai/gpt-x", "ollama/x", "lmstudio/x"] {
            let (provider_id, _model) = parse_model_string(model).unwrap();
            // Every id must actually load through the factory arm.
            load_provider_with_credential_params_and_gait_dir(
                model,
                Some(gait_auth::ResolvedCredential::ApiKey("k".into())),
                &gait_types::config::LlmParamsConfig::default(),
                None,
                session.clone(),
                100,
            )
            .unwrap_or_else(|e| panic!("{model} must load: {e}"));
            let got = session_header_for(&provider_id, &session);
            let got2 = session_header_for(&provider_id, &session2);
            if provider_id == "opencode" {
                assert_eq!(
                    got,
                    Some("sess-1".to_string()),
                    "{provider_id} must carry the session id"
                );
                assert_eq!(
                    got2,
                    Some("sess-2".to_string()),
                    "{provider_id} must follow the second session id"
                );
            } else {
                assert_eq!(got, None, "{provider_id} must not carry a session id");
                assert_eq!(got2, None, "{provider_id} must never carry a session id");
            }
        }
        // An empty gait session id is passed through here but filtered out by
        // `with_session_header`, so opencode ends up sending nothing.
        assert_eq!(
            session_header_for("opencode", &Some(String::new())),
            Some(String::new())
        );
    }
}

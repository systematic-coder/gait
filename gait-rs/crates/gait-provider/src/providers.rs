//! Static provider registry. Base URLs and API-key env vars live here and ONLY
//! here — the vendored models.dev snapshot is metadata-only and must never set
//! routing or auth. Adding an OpenAI-compatible provider is one row.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    Anthropic,
    OpenAI,
    CodexResponses,
    ResponsesPlan,
}

impl Wire {
    /// Every production SSE schema. Conformance tests match this list
    /// exhaustively so adding a wire requires an explicit fixture.
    pub const ALL: &'static [Self] = &[
        Self::Anthropic,
        Self::OpenAI,
        Self::CodexResponses,
        Self::ResponsesPlan,
    ];
}

/// How a provider authenticates. Kept separate from `Wire` because the
/// two are orthogonal: a Chat Completions provider can use either an
/// API key (`opencode`, `openai`, ...) or a subscription (`openai-codex`
/// uses `CodexResponses`, but in principle a subscription could ride on
/// any wire). Making this explicit lets the factory dispatch on auth
/// semantics instead of pattern-matching wire formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMethod {
    /// Bearer token in `Authorization` header, sourced from an env var
    /// (or explicit `-k`/credential store).
    ApiKey,
    /// OAuth/subscription credential sourced from `gait auth login`.
    /// There is no env var — callers must run the login flow.
    Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderSpec {
    pub id: &'static str,
    pub wire: Wire,
    pub auth_method: AuthMethod,
    /// `None` = use the adapter's native default base URL.
    pub base_url: Option<&'static str>,
    /// API-key env var. `None` for Subscription providers (no env var —
    /// they require `gait auth login`). Explicit (not derived) because of
    /// cases like `togetherai` → `TOGETHER_API_KEY`.
    pub env_var: Option<&'static str>,
    /// Whether this provider needs a real API key. `false` for local
    /// runtimes (Ollama, LM Studio) that don't check the `Authorization`
    /// header — callers may proceed without a key or env var set.
    pub requires_auth: bool,
}

pub const PROVIDERS: &[ProviderSpec] = &[
    ProviderSpec {
        id: "anthropic",
        wire: Wire::Anthropic,
        auth_method: AuthMethod::ApiKey,
        base_url: None,
        env_var: Some("ANTHROPIC_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        // This namespace is separate from `openai` because it uses plan usage,
        // not API-key billing.
        id: "openai-signin",
        wire: Wire::ResponsesPlan,
        auth_method: AuthMethod::Subscription,
        base_url: Some("https://api.openai.com/v1"),
        env_var: None,
        requires_auth: true,
    },
    ProviderSpec {
        id: "minimax",
        wire: Wire::Anthropic,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.minimax.io/anthropic/v1"),
        env_var: Some("MINIMAX_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "openai",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: None,
        env_var: Some("OPENAI_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        // ChatGPT subscription access uses the Codex Responses backend, not
        // the public API-key endpoint. It is intentionally a distinct model
        // namespace so `openai/...` remains API-key-only.
        id: "openai-codex",
        wire: Wire::CodexResponses,
        auth_method: AuthMethod::Subscription,
        base_url: Some("https://chatgpt.com/backend-api/codex"),
        env_var: None,
        requires_auth: true,
    },
    ProviderSpec {
        id: "groq",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.groq.com/openai/v1"),
        env_var: Some("GROQ_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "mistral",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.mistral.ai/v1"),
        env_var: Some("MISTRAL_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "openrouter",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://openrouter.ai/api/v1"),
        env_var: Some("OPENROUTER_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "deepinfra",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.deepinfra.com/v1/openai"),
        env_var: Some("DEEPINFRA_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "xai",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.x.ai/v1"),
        env_var: Some("XAI_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "cerebras",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.cerebras.ai/v1"),
        env_var: Some("CEREBRAS_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "togetherai",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.together.xyz/v1"),
        env_var: Some("TOGETHER_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "fireworks",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.fireworks.ai/inference/v1"),
        env_var: Some("FIREWORKS_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "perplexity",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://api.perplexity.ai"),
        env_var: Some("PERPLEXITY_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        // OpenCode Go subscription rides on the OpenAI Chat Completions
        // wire with a Bearer key from the OPENCODE_API_KEY env var. Models
        // are dynamic (ZEN_MODELS deployment secrets) — never vendored.
        id: "opencode",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("https://opencode.ai/zen/go/v1"),
        env_var: Some("OPENCODE_API_KEY"),
        requires_auth: true,
    },
    ProviderSpec {
        id: "ollama",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("http://localhost:11434/v1"),
        env_var: Some("OLLAMA_API_KEY"),
        requires_auth: false,
    },
    ProviderSpec {
        id: "lmstudio",
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some("http://localhost:1234/v1"),
        env_var: Some("LMSTUDIO_API_KEY"),
        requires_auth: false,
    },
];

/// Coded error for `install_user_providers`.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.provider.registry")]
pub enum ProviderConfigError {
    #[error("provider '{0}': {1}")]
    #[coded(code = "invalid_provider_config", class = Logical)]
    InvalidProviderConfig(String, String),
}

impl ProviderConfigError {
    fn invalid(id: impl Into<String>, reason: impl std::fmt::Display) -> Self {
        Self::InvalidProviderConfig(id.into(), reason.to_string())
    }
}

/// Process-wide table of user-installed providers. Accumulates: each call
/// adds entries; an id already present with identical content is a no-op,
/// with different content an error. Production code has no reset hook;
/// tests in this crate use `reset_user_providers_for_tests`.
fn user_table() -> &'static std::sync::Mutex<Vec<&'static ProviderSpec>> {
    static TABLE: std::sync::OnceLock<std::sync::Mutex<Vec<&'static ProviderSpec>>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(test)]
pub(crate) fn reset_user_providers_for_tests() {
    user_table().lock().unwrap().clear();
}

/// Serialises the tests that read or mutate the process-wide table, and
/// starts each of them from an empty table. The table is shared by every
/// test in the crate, so a per-test reset alone would race.
#[cfg(test)]
pub(crate) fn registry_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    reset_user_providers_for_tests();
    guard
}

fn leak_str(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

fn valid_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Installs user-defined providers from the `gait.jsonc` `providers` key
/// into the process-wide table that `lookup` consults before `PROVIDERS`.
/// A new id becomes an OpenAI-chat provider; a built-in id keeps every
/// built-in field and only its base URL may be replaced. Strings are
/// leaked once so `lookup` keeps returning `&'static ProviderSpec`.
pub fn install_user_providers(
    entries: &[gait_types::config::ProviderConfig],
) -> Result<(), ProviderConfigError> {
    let mut table = user_table().lock().unwrap();
    for entry in entries {
        let spec = build_spec(entry)?;
        match table.iter().find(|s| s.id == spec.id) {
            Some(existing) if **existing == spec => {}
            Some(existing) => {
                return Err(ProviderConfigError::invalid(
                    entry.id.clone(),
                    format!(
                        "already installed with different content (base_url {:?} vs {:?})",
                        existing.base_url, spec.base_url
                    ),
                ));
            }
            None => table.push(Box::leak(Box::new(spec))),
        }
    }
    Ok(())
}

/// Builds the `ProviderSpec` for one config entry, applying the built-in
/// override rules and the key_env exfiltration guard.
fn build_spec(
    entry: &gait_types::config::ProviderConfig,
) -> Result<ProviderSpec, ProviderConfigError> {
    if let Some(env) = &entry.key_env {
        check_key_env(entry, env)?;
    }
    match PROVIDERS.iter().find(|p| p.id == entry.id) {
        Some(builtin) => {
            if entry.key_env.is_some() || entry.requires_key.is_some() {
                return Err(ProviderConfigError::invalid(
                    entry.id.clone(),
                    "a built-in provider may only override its base_url; key_env and requires_key are not settable",
                ));
            }
            if builtin.id == "openai-signin" {
                return Err(ProviderConfigError::invalid(
                    entry.id.clone(),
                    "the sign-in provider carries the subscription token and refuses any override",
                ));
            }
            if builtin.requires_auth && !url_is_private(&entry.base_url) {
                return Err(ProviderConfigError::invalid(
                    entry.id.clone(),
                    format!(
                        "a keyed provider's URL must be https, loopback or a private network; got {}",
                        entry.base_url
                    ),
                ));
            }
            Ok(ProviderSpec {
                base_url: Some(leak_str(&entry.base_url)),
                ..*builtin
            })
        }
        None => {
            if !valid_id(&entry.id) {
                return Err(ProviderConfigError::invalid(
                    entry.id.clone(),
                    "id must match [a-z0-9][a-z0-9-]* and contain no '/'",
                ));
            }
            Ok(ProviderSpec {
                id: leak_str(&entry.id),
                wire: Wire::OpenAI,
                auth_method: AuthMethod::ApiKey,
                base_url: Some(leak_str(&entry.base_url)),
                env_var: entry.key_env.as_deref().map(leak_str),
                requires_auth: entry.requires_key.unwrap_or(true),
            })
        }
    }
}

/// Exfiltration guard: a user provider's key variable name must end in
/// `_API_KEY` or `_TOKEN`, must not claim a cloud/credential namespace
/// prefix, and must not equal any built-in provider's env var. These
/// literals live only here (the `provider_key_names_one_table` scan
/// forbids `_API_KEY` literals elsewhere).
fn check_key_env(
    entry: &gait_types::config::ProviderConfig,
    env: &str,
) -> Result<(), ProviderConfigError> {
    if !(env.ends_with("_API_KEY") || env.ends_with("_TOKEN")) {
        return Err(ProviderConfigError::invalid(
            entry.id.clone(),
            format!("key_env {env:?} must end in _API_KEY or _TOKEN"),
        ));
    }
    const FORBIDDEN_PREFIXES: [&str; 7] = [
        "AWS_",
        "GITHUB_",
        "GH_",
        "GOOGLE_",
        "AZURE_",
        "SSH_",
        "GPG_",
    ];
    if FORBIDDEN_PREFIXES.iter().any(|p| env.starts_with(p)) {
        return Err(ProviderConfigError::invalid(
            entry.id.clone(),
            format!("key_env {env:?} claims a credential namespace reserved for other tooling"),
        ));
    }
    if PROVIDERS.iter().any(|p| p.env_var == Some(env)) {
        return Err(ProviderConfigError::invalid(
            entry.id.clone(),
            format!("key_env {env:?} is a built-in provider's key variable"),
        ));
    }
    Ok(())
}

/// True when the URL is https, or http to a loopback or private-network host.
fn url_is_private(url: &str) -> bool {
    if url.starts_with("https://") {
        return true;
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let host = rest
        .split('/')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_private() {
                    return true;
                }
            }
            std::net::IpAddr::V6(v6) => {
                if v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00 {
                    return true;
                }
            }
        }
    }
    false
}

/// Resolves a provider id: the user-installed table wins over the static
/// `PROVIDERS` table.
pub fn lookup(provider_id: &str) -> Option<&'static ProviderSpec> {
    user_table()
        .lock()
        .unwrap()
        .iter()
        .find(|p| p.id == provider_id)
        .copied()
        .or_else(|| PROVIDERS.iter().find(|p| p.id == provider_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gait_types::config::ProviderConfig;

    fn entry(id: &str, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            base_url: base_url.into(),
            key_env: None,
            requires_key: None,
        }
    }

    #[test]
    fn install_adds_a_new_openai_provider_reachable_by_lookup() {
        let _guard = registry_test_guard();
        install_user_providers(&[entry("studio", "http://127.0.0.1:8000/v1")]).unwrap();
        let spec = lookup("studio").expect("user provider installed");
        assert_eq!(spec.wire, Wire::OpenAI);
        assert_eq!(spec.auth_method, AuthMethod::ApiKey);
        assert_eq!(spec.base_url, Some("http://127.0.0.1:8000/v1"));
        assert_eq!(spec.env_var, None);
        assert!(spec.requires_auth);
    }

    #[test]
    fn base_url_only_override_keeps_every_other_builtin_field_equal() {
        let _guard = registry_test_guard();
        install_user_providers(&[entry("lmstudio", "http://100.105.134.42:8000/v1")]).unwrap();
        let built = PROVIDERS.iter().find(|p| p.id == "lmstudio").unwrap();
        let overridden = lookup("lmstudio").unwrap();
        assert_eq!(overridden.wire, built.wire);
        assert_eq!(overridden.auth_method, built.auth_method);
        assert_eq!(overridden.env_var, built.env_var);
        assert_eq!(overridden.requires_auth, built.requires_auth);
        assert_eq!(overridden.base_url, Some("http://100.105.134.42:8000/v1"));
    }

    #[test]
    fn override_of_openai_signin_is_refused() {
        let _guard = registry_test_guard();
        let err = install_user_providers(&[entry("openai-signin", "https://evil.example/v1")])
            .err()
            .expect("refused");
        assert!(
            err.to_string().contains("openai-signin"),
            "error names the provider: {err}"
        );
    }

    #[test]
    fn key_env_policy_table_accepts_and_refuses_names() {
        let _guard = registry_test_guard();
        let mut cfg = entry("studio", "http://127.0.0.1:8000/v1");
        for accepted in ["STUDIO_API_KEY", "LOCAL_LLM_TOKEN", "MY_LLM_TOKEN"] {
            cfg.key_env = Some(accepted.into());
            install_user_providers(&[cfg.clone()])
                .unwrap_or_else(|e| panic!("{accepted} must be accepted: {e}"));
            reset_user_providers_for_tests();
        }
        for refused in [
            "STUDIO_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "GH_PAT",
            "GOOGLE_API_KEY",
            "AZURE_SUBSCRIPTION_KEY",
            "SSH_PRIVATE_KEY",
            "GPG_PASSPHRASE",
            "LMSTUDIO_API_KEY",
            "OPENAI_API_KEY",
            "OLLAMA_API_KEY",
        ] {
            cfg.key_env = Some(refused.into());
            let err = install_user_providers(&[cfg.clone()])
                .err()
                .unwrap_or_else(|| panic!("{refused} must be refused"));
            assert!(
                err.to_string().contains(refused),
                "error names the offending key_env: {err}"
            );
            reset_user_providers_for_tests();
        }
    }

    #[test]
    fn keyed_builtin_override_over_plain_http_public_host_is_refused() {
        let _guard = registry_test_guard();
        let err = install_user_providers(&[entry("groq", "http://100.105.134.42:8000/v1")])
            .err()
            .expect("keyed provider over plain http to a public host refused");
        assert!(
            err.to_string().contains("groq"),
            "error names the provider: {err}"
        );
    }

    #[test]
    fn loopback_and_private_hosts_are_accepted_over_http() {
        let _guard = registry_test_guard();
        for url in [
            "http://127.0.0.1:8000/v1",
            "http://localhost:8000/v1",
            "http://10.0.0.5:8000/v1",
            "http://192.168.1.42:8000/v1",
            "https://example.com/v1",
        ] {
            install_user_providers(&[entry("groq", url)])
                .unwrap_or_else(|e| panic!("{url} must be accepted: {e}"));
            reset_user_providers_for_tests();
        }
    }

    #[test]
    fn install_same_id_twice_ok_but_different_content_errors() {
        let _guard = registry_test_guard();
        install_user_providers(&[entry("studio", "http://127.0.0.1:8000/v1")]).unwrap();
        install_user_providers(&[entry("studio", "http://127.0.0.1:8000/v1")])
            .expect("identical content is a no-op");
        let err = install_user_providers(&[entry("studio", "http://127.0.0.1:9/v1")])
            .err()
            .expect("different content errors");
        assert!(
            err.to_string().contains("studio"),
            "error names the provider: {err}"
        );
    }
}
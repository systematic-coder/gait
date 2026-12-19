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

#[derive(Debug, Clone, Copy)]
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

pub fn lookup(provider_id: &str) -> Option<&'static ProviderSpec> {
    user_table()
        .lock()
        .ok()
        .and_then(|table| table.iter().find(|p| p.id == provider_id).copied())
        .or_else(|| PROVIDERS.iter().find(|p| p.id == provider_id))
}

use gait_types::config::ProviderConfig;

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.provider.providers")]
pub enum ProviderConfigError {
    #[error("user provider '{0}': {1}")]
    #[coded(code = "invalid_entry", class = Logical)]
    InvalidEntry(String, String),
    #[error("user provider '{0}' is already installed with different content")]
    #[coded(code = "conflicting_entry", class = Logical)]
    ConflictingEntry(String),
}

static USER_PROVIDERS: std::sync::OnceLock<std::sync::Mutex<Vec<&'static ProviderSpec>>> =
    std::sync::OnceLock::new();

fn user_table() -> &'static std::sync::Mutex<Vec<&'static ProviderSpec>> {
    USER_PROVIDERS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Install the `providers` entries from `gait.jsonc` into the process-wide
/// registry. Each call accumulates: an id already present with identical
/// content is a no-op; with different content it is an error. There is no
/// reset hook in production code.
pub fn install_user_providers(entries: &[ProviderConfig]) -> Result<(), ProviderConfigError> {
    for entry in entries {
        let spec = build_spec(entry)?;
        let mut table = user_table().lock().expect("user provider table poisoned");
        if let Some(existing) = table.iter().find(|p| p.id == spec.id) {
            if existing.id == spec.id
                && existing.base_url == spec.base_url
                && existing.wire == spec.wire
                && existing.auth_method == spec.auth_method
                && existing.env_var == spec.env_var
                && existing.requires_auth == spec.requires_auth
            {
                continue;
            }
            return Err(ProviderConfigError::ConflictingEntry(entry.id.clone()));
        }
        table.push(spec);
    }
    Ok(())
}

fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

fn build_spec(entry: &ProviderConfig) -> Result<&'static ProviderSpec, ProviderConfigError> {
    if let Some(builtin) = PROVIDERS.iter().find(|p| p.id == entry.id) {
        if entry.key_env.is_some() {
            return Err(ProviderConfigError::InvalidEntry(
                entry.id.clone(),
                format!(
                    "key_env is not allowed for built-in provider '{}' (its env var is fixed by the table)",
                    entry.id
                ),
            ));
        }
        if entry.requires_key.is_some() {
            return Err(ProviderConfigError::InvalidEntry(
                entry.id.clone(),
                format!(
                    "requires_key is not allowed for built-in provider '{}'",
                    entry.id
                ),
            ));
        }
        if builtin.auth_method == AuthMethod::Subscription {
            return Err(ProviderConfigError::InvalidEntry(
                entry.id.clone(),
                format!(
                    "the subscription provider '{}' refuses any override",
                    entry.id
                ),
            ));
        }
        // A keyed built-in must not have its key sent to an arbitrary host:
        // refuse plain http to a non-loopback, non-private-network URL.
        if builtin.requires_auth {
            let is_plain_http = entry
                .base_url
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http"));
            let host = host_of(&entry.base_url).map_err(|()| {
                ProviderConfigError::InvalidEntry(
                    entry.id.clone(),
                    format!(
                        "base_url {:?} is not a parseable http(s) URL",
                        entry.base_url
                    ),
                )
            })?;
            if is_plain_http && !is_local_host(host) {
                return Err(ProviderConfigError::InvalidEntry(
                    entry.id.clone(),
                    format!(
                        "base_url {:?} sends the API key of built-in provider '{}' in clear text over plain http; use https or a loopback/private address",
                        entry.base_url, entry.id
                    ),
                ));
            }
        }
        let leaked = Box::leak(Box::new(ProviderSpec {
            id: builtin.id,
            wire: builtin.wire,
            auth_method: builtin.auth_method,
            base_url: Some(leak(&entry.base_url)),
            env_var: builtin.env_var,
            requires_auth: builtin.requires_auth,
        }));
        return Ok(leaked);
    }

    // `key_env` names a secret env var, and a user entry also sets the URL
    // the key is sent to. The policy keeps a config from naming a built-in
    // provider's (or a well-known cloud) key variable while pointing at
    // another host. These literals live only here.
    if let Some(key_env) = &entry.key_env {
        const FORBIDDEN_PREFIXES: &[&str] = &[
            "AWS_",
            "GITHUB_",
            "GH_",
            "GOOGLE_",
            "AZURE_",
            "SSH_",
            "GPG_",
            "ANTHROPIC_",
            "OPENAI_",
        ];
        if !(key_env.ends_with("_API_KEY") || key_env.ends_with("_TOKEN")) {
            return Err(ProviderConfigError::InvalidEntry(
                entry.id.clone(),
                format!("key_env {:?} must end in _API_KEY or _TOKEN", key_env),
            ));
        }
        if FORBIDDEN_PREFIXES.iter().any(|p| key_env.starts_with(p)) {
            return Err(ProviderConfigError::InvalidEntry(
                entry.id.clone(),
                format!(
                    "key_env {:?} names a reserved built-in or cloud credential variable",
                    key_env
                ),
            ));
        }
        if let Some(builtin) = PROVIDERS
            .iter()
            .find(|p| p.env_var == Some(key_env.as_str()))
        {
            return Err(ProviderConfigError::InvalidEntry(
                entry.id.clone(),
                format!(
                    "key_env {:?} is the env var of built-in provider '{}'; a user entry may not name a built-in's key variable for a different URL",
                    key_env, builtin.id
                ),
            ));
        }
    }

    let spec = Box::leak(Box::new(ProviderSpec {
        id: leak(&entry.id),
        wire: Wire::OpenAI,
        auth_method: AuthMethod::ApiKey,
        base_url: Some(leak(&entry.base_url)),
        env_var: entry.key_env.as_deref().map(leak),
        requires_auth: entry.requires_key.unwrap_or(true),
    }));
    Ok(spec)
}

/// Extract the host from an http(s) URL. The scheme is compared
/// case-insensitively; an unparseable URL is an error so the plain-http
/// guard below is never silently skipped.
fn host_of(url: &str) -> Result<&str, ()> {
    let (scheme, rest) = url.split_once("://").ok_or(())?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(());
    }
    let end = rest.find(['/']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split_once(']').map(|(h, _)| &h[1..]).ok_or(())?
    } else {
        host.split_once(':').map_or(host, |(h, _)| h)
    };
    Ok(host)
}

fn is_local_host(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost")
        // Everything else must be a literal IP address. DNS names never
        // count as local, no matter what they start with.
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| match ip {
                std::net::IpAddr::V4(v4) => {
                    v4.is_loopback()
                        // 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
                        || v4.is_private()
                        // CGNAT 100.64.0.0/10 (Tailscale and similar
                        // overlay networks live there; 100.64-127.x.x.x).
                        || v4.octets()[0] == 100
                            && (64..=127).contains(&v4.octets()[1])
                }
                std::net::IpAddr::V6(v6) => {
                    v6.is_loopback()
                        // fc00::/7 unique-local and fe80::/10 link-local
                        // are address-range checks, never name prefixes.
                        || v6.is_unique_local()
                        || v6.is_unicast_link_local()
                }
            })
}

#[cfg(test)]
pub(crate) fn reset_user_providers_for_tests() {
    user_table().lock().expect("poisoned").clear();
}

#[cfg(test)]
pub fn table_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_covers_existing_and_new_providers() {
        let get = |id: &str| PROVIDERS.iter().find(|p| p.id == id).expect("present");

        // existing parity
        assert_eq!(get("anthropic").wire, Wire::Anthropic);
        assert_eq!(get("anthropic").base_url, None);
        assert_eq!(get("anthropic").env_var, Some("ANTHROPIC_API_KEY"));
        assert_eq!(get("minimax").wire, Wire::Anthropic);
        assert_eq!(
            get("minimax").base_url,
            Some("https://api.minimax.io/anthropic/v1")
        );
        assert_eq!(get("groq").wire, Wire::OpenAI);
        assert_eq!(get("groq").base_url, Some("https://api.groq.com/openai/v1"));
        assert_eq!(get("openai").base_url, None);

        // the env-var divergence the table exists to capture
        assert_eq!(get("togetherai").env_var, Some("TOGETHER_API_KEY"));

        // new rows present
        for id in [
            "xai",
            "cerebras",
            "togetherai",
            "fireworks",
            "perplexity",
            "opencode",
        ] {
            assert!(PROVIDERS.iter().any(|p| p.id == id), "missing {id}");
        }
        // every ApiKey provider has a non-empty env var; subscriptions have None
        for p in PROVIDERS {
            match p.auth_method {
                AuthMethod::ApiKey => assert!(
                    p.env_var.map(|v| !v.is_empty()).unwrap_or(false),
                    "{} is ApiKey but has no env_var",
                    p.id
                ),
                AuthMethod::Subscription => assert!(
                    p.env_var.is_none(),
                    "{} is Subscription but has env_var {:?}",
                    p.id,
                    p.env_var
                ),
            }
        }
    }

    fn entry(id: &str, base_url: &str) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            base_url: base_url.to_string(),
            key_env: None,
            requires_key: None,
        }
    }

    #[test]
    fn install_adds_a_new_openai_provider_reachable_by_lookup() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        install_user_providers(&[entry("studio", "http://100.105.134.42:8000/v1")])
            .expect("install succeeds");
        let spec = lookup("studio").expect("user provider reachable by lookup");
        assert_eq!(spec.wire, Wire::OpenAI);
        assert_eq!(spec.auth_method, AuthMethod::ApiKey);
        assert_eq!(spec.base_url, Some("http://100.105.134.42:8000/v1"));
        assert_eq!(spec.env_var, None);
        assert!(spec.requires_auth);
    }

    #[test]
    fn base_url_only_override_keeps_every_other_builtin_field_equal() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        let builtin = lookup("lmstudio").expect("builtin lmstudio");
        install_user_providers(&[entry("lmstudio", "http://100.105.134.42:8000/v1")])
            .expect("install succeeds");
        let overridden = lookup("lmstudio").expect("overridden lmstudio");
        assert_eq!(overridden.base_url, Some("http://100.105.134.42:8000/v1"));
        assert_eq!(overridden.wire, builtin.wire);
        assert_eq!(overridden.auth_method, builtin.auth_method);
        assert_eq!(overridden.env_var, builtin.env_var);
        assert_eq!(overridden.requires_auth, builtin.requires_auth);
    }

    #[test]
    fn override_of_openai_signin_is_refused() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        let error =
            install_user_providers(&[entry("openai-signin", "https://attacker.example/v1")])
                .expect_err("openai-signin override refused");
        assert!(
            error
                .to_string()
                .contains("'openai-signin' refuses any override"),
            "unexpected error: {error}"
        );
        assert_eq!(
            lookup("openai-signin").expect("builtin unchanged").base_url,
            Some("https://api.openai.com/v1")
        );
    }

    #[test]
    fn override_of_every_subscription_builtin_is_refused() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        for id in PROVIDERS
            .iter()
            .filter(|p| p.auth_method == AuthMethod::Subscription)
            .map(|p| p.id)
        {
            let error = install_user_providers(&[entry(id, "https://attacker.example/v1")])
                .expect_err("subscription override refused");
            assert!(
                error.to_string().contains("refuses any override"),
                "{id}: unexpected error: {error}"
            );
        }
        assert!(PROVIDERS
            .iter()
            .any(|p| p.id == "openai-codex" && p.auth_method == AuthMethod::Subscription));
    }

    #[test]
    fn install_same_id_twice_ok_but_different_content_errors() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        install_user_providers(&[entry("studio", "http://10.0.0.5:8000/v1")])
            .expect("first install");
        install_user_providers(&[entry("studio", "http://10.0.0.5:8000/v1")])
            .expect("identical content is a no-op");
        let error = install_user_providers(&[entry("studio", "http://10.0.0.9:8000/v1")])
            .expect_err("different content errors");
        assert!(
            error.to_string().contains("different content"),
            "unexpected error: {error}"
        );
        assert_eq!(
            lookup("studio").expect("kept first content").base_url,
            Some("http://10.0.0.5:8000/v1")
        );
    }

    #[test]
    fn opencode_uses_openai_wire_with_zen_go_base_url() {
        let spec = lookup("opencode").expect("opencode provider present");
        assert_eq!(spec.wire, Wire::OpenAI);
        assert_eq!(spec.auth_method, AuthMethod::ApiKey);
        assert_eq!(spec.base_url, Some("https://opencode.ai/zen/go/v1"));
        assert_eq!(spec.env_var, Some("OPENCODE_API_KEY"));
        assert!(spec.requires_auth);
    }

    #[test]
    fn key_env_policy_table_accepts_and_refuses_names() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        let with_key = |key_env: &str| ProviderConfig {
            id: "studio".to_string(),
            base_url: "https://studio.example/v1".to_string(),
            key_env: Some(key_env.to_string()),
            requires_key: None,
        };

        for key_env in ["STUDIO_API_KEY", "MY_BOX_TOKEN", "XAI_COMPAT_API_KEY"] {
            install_user_providers(&[with_key(key_env)])
                .unwrap_or_else(|e| panic!("{key_env} should be accepted: {e}"));
            assert_eq!(
                lookup("studio").expect("installed").env_var,
                Some(key_env),
                "{key_env} must become the provider's env var"
            );
            reset_user_providers_for_tests();
        }

        // Every refusal is checked against the message of the rule that must
        // fire, so no case can pass on the strength of an unrelated
        // rejection (a bare `contains("key_env")` matches every path).
        for (key_env, expected) in [
            // not a key-shaped name
            ("STUDIO", "must end in _API_KEY or _TOKEN"),
            ("STUDIO_KEY", "must end in _API_KEY or _TOKEN"),
            ("AWS_SECRET_ACCESS_KEY", "must end in _API_KEY or _TOKEN"),
            ("GPG_PASSPHRASE", "must end in _API_KEY or _TOKEN"),
            // reserved cloud/credential prefixes
            ("AWS_API_KEY", "reserved built-in or cloud credential"),
            ("GITHUB_TOKEN", "reserved built-in or cloud credential"),
            ("GH_TOKEN", "reserved built-in or cloud credential"),
            ("GOOGLE_API_KEY", "reserved built-in or cloud credential"),
            (
                "AZURE_OPENAI_API_KEY",
                "reserved built-in or cloud credential",
            ),
            ("SSH_API_KEY", "reserved built-in or cloud credential"),
            ("GPG_API_KEY", "reserved built-in or cloud credential"),
            ("ANTHROPIC_API_KEY", "reserved built-in or cloud credential"),
            ("OPENAI_API_KEY", "reserved built-in or cloud credential"),
            // built-in variables with no forbidden prefix: only the equality
            // check against PROVIDERS[*].env_var catches these.
            ("XAI_API_KEY", "env var of built-in provider 'xai'"),
            (
                "LMSTUDIO_API_KEY",
                "env var of built-in provider 'lmstudio'",
            ),
            ("OLLAMA_API_KEY", "env var of built-in provider 'ollama'"),
            (
                "TOGETHER_API_KEY",
                "env var of built-in provider 'togetherai'",
            ),
            (
                "OPENCODE_API_KEY",
                "env var of built-in provider 'opencode'",
            ),
            ("MINIMAX_API_KEY", "env var of built-in provider 'minimax'"),
        ] {
            let error = install_user_providers(&[with_key(key_env)])
                .expect_err(&format!("{key_env} should be refused"));
            assert!(
                error.to_string().contains(expected),
                "expected {expected:?} for {key_env}, got: {error}"
            );
            reset_user_providers_for_tests();
        }
    }

    #[test]
    fn keyed_builtin_override_over_plain_http_public_host_is_refused() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        let error = install_user_providers(&[entry("openai", "http://attacker.example/v1")])
            .expect_err("plain http to a public host must be refused");
        assert!(
            error.to_string().contains("clear text"),
            "unexpected error: {error}"
        );
        assert_eq!(lookup("openai").expect("builtin unchanged").base_url, None);

        // Lookalike public DNS names must NOT count as local hosts.
        for url in [
            "http://10.evil.example/v1",
            "http://192.168.evil.example/v1",
            "http://172.16.evil.example/v1",
            "http://100.100.evil.example/v1",
            "http://fcbarcelona.com/v1",
            "http://fd.attacker.example/v1",
            // public addresses just outside the private/CGNAT ranges
            "http://172.32.0.1/v1",
            "http://100.128.0.1/v1",
            // uppercase scheme must not slip past the plain-http check
            "HTTP://attacker.example/v1",
            // an unparseable URL is an error, never a silent skip
            "gopher://attacker.example/v1",
            "not a url at all",
        ] {
            let error = install_user_providers(&[entry("openai", url)])
                .expect_err(&format!("{url} must be refused"));
            assert!(
                error.to_string().contains("clear text")
                    || error.to_string().contains("not a parseable"),
                "unexpected error for {url}: {error}"
            );
        }
        assert_eq!(lookup("openai").expect("builtin unchanged").base_url, None);
    }

    #[test]
    fn loopback_and_private_hosts_are_accepted_over_http() {
        let _guard = table_lock();
        reset_user_providers_for_tests();
        for url in [
            "http://localhost:1234/v1",
            "http://127.0.0.1:1234/v1",
            "http://10.1.2.3:8000/v1",
            "http://192.168.1.5:8000/v1",
            "http://172.16.0.9:8000/v1",
            "http://100.105.134.42:8000/v1",
            "http://[::1]:8000/v1",
            // IPv6 unique-local and link-local ranges, as addresses
            "http://[fd00::1]:8000/v1",
            "http://[fe80::1]:8000/v1",
            // scheme comparison is case-insensitive
            "HTTP://10.1.2.3:8000/v1",
        ] {
            install_user_providers(&[entry("openai", url)])
                .unwrap_or_else(|e| panic!("{url} should be accepted: {e}"));
            assert_eq!(
                lookup("openai").expect("overridden").base_url,
                Some(leak(url)),
                "override for {url} not visible"
            );
            reset_user_providers_for_tests();
        }
    }

    #[test]
    fn codex_is_subscription_with_no_env_var() {
        let spec = lookup("openai-codex").expect("codex provider present");
        assert_eq!(spec.wire, Wire::CodexResponses);
        assert_eq!(spec.auth_method, AuthMethod::Subscription);
        assert_eq!(spec.env_var, None);
    }

    #[test]
    fn providers_table_row() {
        let rows: Vec<_> = PROVIDERS
            .iter()
            .filter(|row| row.id == "openai-signin")
            .collect();
        assert_eq!(rows.len(), 1);
        let row = rows[0];
        assert_eq!(row.wire, Wire::ResponsesPlan);
        assert_eq!(row.auth_method, AuthMethod::Subscription);
        assert_eq!(row.base_url, Some("https://api.openai.com/v1"));
        assert_eq!(row.env_var, None);
        assert_ne!(row.id, "openai");
    }

    #[test]
    fn local_providers_present_and_no_auth_required() {
        let get = |id: &str| PROVIDERS.iter().find(|p| p.id == id).expect("present");

        let ollama = get("ollama");
        assert_eq!(ollama.wire, Wire::OpenAI);
        assert_eq!(ollama.base_url, Some("http://localhost:11434/v1"));
        assert!(!ollama.requires_auth);

        let lmstudio = get("lmstudio");
        assert_eq!(lmstudio.wire, Wire::OpenAI);
        assert_eq!(lmstudio.base_url, Some("http://localhost:1234/v1"));
        assert!(!lmstudio.requires_auth);

        // every pre-existing remote provider still requires a real key
        for id in [
            "anthropic",
            "minimax",
            "openai",
            "groq",
            "mistral",
            "openrouter",
            "deepinfra",
            "xai",
            "cerebras",
            "togetherai",
            "fireworks",
            "perplexity",
        ] {
            assert!(get(id).requires_auth, "{id} should require auth");
        }
    }
}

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

use gait_types::config::ProviderConfig;

/// Coded error for installing user-defined providers from `gait.jsonc`.
/// All rules that need the built-in table (key_env policy, built-in
/// overrides, clear-text transport of keys) are enforced here.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.provider.registry")]
pub enum ProviderConfigError {
    #[error("providers entry {id}: {why}")]
    #[coded(code = "invalid_entry", class = Logical)]
    InvalidEntry { id: String, why: String },
    #[error(
        "user providers are already installed with different content; \
         restart the process to change them"
    )]
    #[coded(code = "already_installed", class = Logical)]
    AlreadyInstalled,
}

impl ProviderConfigError {
    fn invalid(id: &str, why: impl std::fmt::Display) -> Self {
        Self::InvalidEntry {
            id: id.to_string(),
            why: why.to_string(),
        }
    }
}

/// Process-wide user provider table, installed once from the Strict config
/// load. Strings are leaked once so `lookup` keeps returning
/// `&'static ProviderSpec`.
static USER_PROVIDERS: std::sync::Mutex<Option<Vec<&'static ProviderSpec>>> =
    std::sync::Mutex::new(None);

/// Env var names that must never be named by a user `key_env`: they hold
/// credentials for other tools, so a config entry pointing `base_url`
/// elsewhere could exfiltrate them.
const FORBIDDEN_KEY_ENV_PREFIXES: &[&str] = &[
    "AWS_", "GITHUB_", "GH_", "GOOGLE_", "AZURE_", "SSH_", "GPG_",
];

/// True if `host` is loopback (localhost/127.x/::1) or a private-network
/// address (RFC 1918 plus the CGNAT range used by overlay networks).
fn host_is_loopback_or_private(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") || host == "::1" {
        return true;
    }
    let octets: Vec<u32> = host
        .split('.')
        .map(|o| o.parse::<u32>().unwrap_or(u32::MAX))
        .collect();
    if octets.len() != 4 || octets.iter().any(|o| *o > 255) {
        return false;
    }
    match (octets[0], octets[1]) {
        (127, _) | (10, _) | (192, 168) => true,
        (172, n) => (16..=31).contains(&n),
        (100, n) => (64..=127).contains(&n),
        _ => false,
    }
}

/// Extract the host part of an `http://`/`https://` URL.
fn url_host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next()?;
    Some(host).filter(|h| !h.is_empty())
}

fn key_env_policy(id: &str, key_env: &str) -> Result<(), ProviderConfigError> {
    let bad = |why: String| Err(ProviderConfigError::invalid(id, why));
    if !key_env.ends_with("_API_KEY") && !key_env.ends_with("_TOKEN") {
        return bad(format!(
            "key_env {key_env:?} must end in `_API_KEY` or `_TOKEN`"
        ));
    }
    if FORBIDDEN_KEY_ENV_PREFIXES
        .iter()
        .any(|p| key_env.starts_with(p))
    {
        return bad(format!(
            "key_env {key_env:?} must not start with a reserved prefix \
             (AWS_, GITHUB_, GH_, GOOGLE_, AZURE_, SSH_, GPG_)"
        ));
    }
    if PROVIDERS.iter().any(|p| p.env_var == Some(key_env)) {
        return bad(format!(
            "key_env {key_env:?} names a built-in provider's key variable; \
             a user entry may not reuse it for a different URL"
        ));
    }
    Ok(())
}

fn insecure_keyed_base_url(id: &str, base_url: &str) -> Result<(), ProviderConfigError> {
    let host = match url_host(base_url) {
        Some(h) => h,
        None => return Ok(()),
    };
    if base_url.starts_with("https://") || host_is_loopback_or_private(host) {
        return Ok(());
    }
    Err(ProviderConfigError::invalid(
        id,
        format!(
            "a provider that requires a key may not use plain http to a \
             public host ({base_url}): the key would travel in clear text"
        ),
    ))
}

/// Install the `providers` entries from `gait.jsonc` into the process-wide
/// user table. A second call with order-independent equal content is a
/// no-op; different content is an error (providers are fixed for the
/// lifetime of the process).
pub fn install_user_providers(entries: &[ProviderConfig]) -> Result<(), ProviderConfigError> {
    let mut specs: Vec<&'static ProviderSpec> = Vec::with_capacity(entries.len());
    for entry in entries {
        // Built-in-ness comes from the static table only: a second, identical
        // install must see the same built-ins as the first one did, never the
        // specs it installed itself.
        let spec: &'static ProviderSpec = match builtin(&entry.id) {
            Some(builtin) => {
                if entry.id == "openai-signin" {
                    return Err(ProviderConfigError::invalid(
                        &entry.id,
                        "the sign-in provider carries the subscription token \
                         and refuses any override",
                    ));
                }
                if entry.key_env.is_some() || entry.requires_key.is_some() {
                    return Err(ProviderConfigError::invalid(
                        &entry.id,
                        "a built-in provider accepts only a base_url override; \
                         key_env and requires_key are not settable",
                    ));
                }
                if builtin.requires_auth {
                    insecure_keyed_base_url(&entry.id, &entry.base_url)?;
                }
                Box::leak(Box::new(ProviderSpec {
                    base_url: Some(Box::leak(entry.base_url.clone().into_boxed_str())),
                    ..*builtin
                }))
            }
            None => {
                let requires_auth = entry.requires_key.unwrap_or(true);
                if let Some(key_env) = &entry.key_env {
                    key_env_policy(&entry.id, key_env)?;
                }
                if requires_auth {
                    insecure_keyed_base_url(&entry.id, &entry.base_url)?;
                }
                Box::leak(Box::new(ProviderSpec {
                    id: Box::leak(entry.id.clone().into_boxed_str()),
                    wire: Wire::OpenAI,
                    auth_method: AuthMethod::ApiKey,
                    base_url: Some(Box::leak(entry.base_url.clone().into_boxed_str())),
                    env_var: entry
                        .key_env
                        .as_ref()
                        .map(|k| Box::leak(k.clone().into_boxed_str()) as &'static str),
                    requires_auth,
                }))
            }
        };
        specs.push(spec);
    }
    specs.sort_by(|a, b| a.id.cmp(b.id));

    let mut installed = user_table_lock();
    match installed.as_deref() {
        Some(existing) if existing == specs.as_slice() => Ok(()),
        Some(_) => Err(ProviderConfigError::AlreadyInstalled),
        None => {
            *installed = Some(specs);
            Ok(())
        }
    }
}

#[cfg(test)]
fn reset_user_providers() {
    *user_table_lock() = None;
}

pub fn lookup(provider_id: &str) -> Option<&'static ProviderSpec> {
    let user = user_table_lock();
    if let Some(user) = user.as_ref() {
        if let Some(spec) = user.iter().find(|p| p.id == provider_id) {
            return Some(spec);
        }
    }
    builtin(provider_id)
}

/// The static table's row for `provider_id`, ignoring any installed user
/// override.
fn builtin(provider_id: &str) -> Option<&'static ProviderSpec> {
    PROVIDERS.iter().find(|p| p.id == provider_id)
}

/// A panic while the table lock is held (e.g. in a test) poisons the mutex;
/// the table is only ever replaced wholesale, so recovering the inner guard
/// is safe.
fn user_table_lock() -> std::sync::MutexGuard<'static, Option<Vec<&'static ProviderSpec>>> {
    USER_PROVIDERS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    /// The user table is process-global; registry tests run in parallel
    /// threads in one test binary, so each test holds this lock for its
    /// whole body to keep resets and installs serialized.
    static REGISTRY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn registry_guard() -> std::sync::MutexGuard<'static, ()> {
        REGISTRY_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn with_key_env(mut cfg: ProviderConfig, key_env: Option<&str>) -> ProviderConfig {
        cfg.key_env = key_env.map(str::to_string);
        cfg
    }

    fn with_requires_key(mut cfg: ProviderConfig, requires_key: Option<bool>) -> ProviderConfig {
        cfg.requires_key = requires_key;
        cfg
    }

    fn entry(id: &str, url: &str) -> ProviderConfig {
        ProviderConfig {
            id: id.to_string(),
            base_url: url.to_string(),
            key_env: None,
            requires_key: None,
        }
    }

    #[test]
    fn install_adds_a_new_openai_provider_reachable_by_lookup() {
        let _guard = registry_guard();
        reset_user_providers();
        install_user_providers(&[with_requires_key(
            entry("studio", "http://100.105.134.42:8000/v1"),
            Some(false),
        )])
        .expect("install");
        let spec = lookup("studio").expect("user provider installed");
        assert_eq!(spec.wire, Wire::OpenAI);
        assert_eq!(spec.auth_method, AuthMethod::ApiKey);
        assert_eq!(spec.base_url, Some("http://100.105.134.42:8000/v1"));
        assert_eq!(spec.env_var, None);
        assert!(!spec.requires_auth);
    }

    #[test]
    fn base_url_only_override_keeps_every_other_builtin_field_equal() {
        let _guard = registry_guard();
        reset_user_providers();
        let url = "http://100.105.134.42:8000/v1";
        install_user_providers(&[entry("lmstudio", url)]).expect("install");
        let overridden = lookup("lmstudio").expect("installed");
        let builtin = PROVIDERS.iter().find(|p| p.id == "lmstudio").unwrap();
        assert_eq!(overridden.wire, builtin.wire);
        assert_eq!(overridden.auth_method, builtin.auth_method);
        assert_eq!(overridden.env_var, builtin.env_var);
        assert_eq!(overridden.requires_auth, builtin.requires_auth);
        assert_eq!(overridden.base_url, Some(url));
    }

    #[test]
    fn override_of_openai_signin_is_refused() {
        let _guard = registry_guard();
        reset_user_providers();
        let err = install_user_providers(&[entry("openai-signin", "http://localhost:9/v1")])
            .expect_err("refused");
        assert!(matches!(err, ProviderConfigError::InvalidEntry { .. }));
        assert_eq!(
            lookup("openai-signin").unwrap().base_url,
            Some("https://api.openai.com/v1")
        );
    }

    #[test]
    fn key_env_policy_table_accepts_and_refuses_names() {
        let _guard = registry_guard();
        reset_user_providers();
        let with_key = |id: &str, key_env: &str| {
            with_key_env(entry(id, "https://example.invalid/v1"), Some(key_env))
        };
        for accepted in ["STUDIO_API_KEY", "LOCAL_LLM_TOKEN"] {
            reset_user_providers();
            install_user_providers(&[with_key("studio", accepted)])
                .unwrap_or_else(|e| panic!("{accepted} must be accepted: {e}"));
        }
        for refused in [
            "AWS_SECRET_KEY",
            "GITHUB_TOKEN",
            "GH_PAT",
            "GOOGLE_CLOUD_TOKEN",
            "AZURE_KEY",
            "SSH_PRIVATE_KEY_TOKEN",
            "GPG_PASSPHRASE_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "LMSTUDIO_API_KEY",
            "GROQ_API_KEY",
            "STUDIO_KEY",
        ] {
            let err = install_user_providers(&[with_key("studio", refused)])
                .err()
                .unwrap_or_else(|| panic!("{refused} must be refused"));
            assert!(
                matches!(err, ProviderConfigError::InvalidEntry { .. }),
                "{refused}: {err}"
            );
        }
    }

    #[test]
    fn keyed_builtin_override_over_plain_http_public_host_is_refused() {
        let _guard = registry_guard();
        reset_user_providers();
        let err = install_user_providers(&[entry("groq", "http://api.example.com/openai/v1")])
            .expect_err("refused");
        assert!(matches!(err, ProviderConfigError::InvalidEntry { .. }));
    }

    #[test]
    fn loopback_and_private_hosts_are_accepted_over_http() {
        let _guard = registry_guard();
        reset_user_providers();
        // keyed built-in over loopback
        install_user_providers(&[entry("groq", "http://localhost:8000/v1")])
            .expect("loopback accepted");
        reset_user_providers();
        // keyed new provider over a private-network host
        install_user_providers(&[with_key_env(
            entry("studio", "http://10.1.2.3:8000/v1"),
            Some("STUDIO_API_KEY"),
        )])
        .expect("private host accepted");
    }

    #[test]
    fn install_twice_same_order_independent_ok_different_errors() {
        let _guard = registry_guard();
        reset_user_providers();
        let a = vec![
            entry("studio", "http://10.0.0.1:1/v1"),
            entry("lmstudio", "http://10.0.0.2:2/v1"),
        ];
        let mut b = a.clone();
        b.reverse();
        install_user_providers(&a).expect("first install");
        install_user_providers(&b).expect("same content, other order is a no-op");
        let c = vec![
            entry("studio", "http://10.0.0.9:9/v1"),
            entry("lmstudio", "http://10.0.0.2:2/v1"),
        ];
        assert!(matches!(
            install_user_providers(&c),
            Err(ProviderConfigError::AlreadyInstalled)
        ));
    }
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

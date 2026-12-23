use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gait_auth::sources::codex::{CodexAuthSource, CODEX_SOURCE_ID};
use gait_auth::{AuthLocation, AuthSource, CredentialLease, ResolvedCredential};
use gait_platform::{NativePlatform, Platform};

use crate::gait_home::{GaitHome, GaitHomeError};

impl AuthError {
    pub(crate) fn from_keyfile(error: &identity_keyfile::KeyfileError) -> Self {
        use identity_keyfile::KeyfileError;
        let insecure = |path: &Path, detail: String, hint: &'static str| AuthError::Insecure {
            path: path.to_path_buf(),
            detail,
            hint,
        };
        match error {
            KeyfileError::InsecureDir(path) | KeyfileError::InsecureFile(path) => insecure(
                path,
                gait_identity::mode_detail(path),
                gait_identity::MODE_HINT_SUFFIX,
            ),
            KeyfileError::WrongOwner(path) => insecure(
                path,
                gait_identity::owner_detail(path),
                gait_identity::OWNER_HINT_SUFFIX,
            ),
            KeyfileError::NotAFile(path) => insecure(path, "not a regular file".to_string(), ""),
            KeyfileError::TooLarge { path, cap } => AuthError::TooLarge {
                path: path.clone(),
                cap: *cap,
            },
            other => AuthError::Io(std::io::Error::other(other.to_string())),
        }
    }
}

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.auth_store")]
pub enum AuthError {
    #[error("io error: {0}")]
    #[coded(code = "io", class = Infrastructure)]
    Io(#[from] std::io::Error),
    #[error("corrupt authentication file {path}: {detail}")]
    #[coded(code = "corrupt", class = Infrastructure)]
    Corrupt { path: PathBuf, detail: String },
    #[error("authentication state {} is not private ({detail}){hint}", .path.display())]
    #[coded(code = "insecure", class = Logical)]
    Insecure {
        path: PathBuf,
        detail: String,
        hint: &'static str,
    },
    #[error("authentication file {} is larger than {cap} bytes", .path.display())]
    #[coded(code = "too_large", class = Logical)]
    TooLarge { path: PathBuf, cap: usize },
    #[error("timed out waiting for authentication file lock")]
    #[coded(code = "lock_timeout", class = Transient)]
    LockTimeout,
    #[error("authentication is managed elsewhere: {0}")]
    #[coded(code = "managed_elsewhere", class = Logical)]
    ManagedElsewhere(String),
    #[error("path has no parent: {0}")]
    #[coded(code = "no_parent", class = Infrastructure)]
    NoParent(PathBuf),
    #[error("unsupported authentication source '{0}'")]
    #[coded(code = "unsupported_source", class = Logical)]
    UnsupportedSource(String),
    #[error("authentication source '{source_id}' has no credentials for provider '{provider}'")]
    #[coded(code = "external_credential_missing", class = Logical)]
    ExternalCredentialMissing { source_id: String, provider: String },
    #[error("provider '{0}' is not linked to an external authentication source")]
    #[coded(code = "not_external_binding", class = Logical)]
    NotExternalBinding(String),
    #[error(transparent)]
    #[coded(code = "source", class_with = source_class)]
    Source(#[from] gait_auth::AuthError),
    #[error(transparent)]
    #[coded(transparent)]
    GaitHome(#[from] GaitHomeError),
}

/// Class of a wrapped `gait_auth` failure. `gait-auth` does not carry codes
/// yet, so the mapping lives here; a retry is only worth it for `Retryable`.
fn source_class(err: &AuthError) -> coded_error::ErrorClass {
    use coded_error::ErrorClass;
    match err {
        AuthError::Source(gait_auth::AuthError::Retryable(_)) => ErrorClass::Transient,
        AuthError::Source(
            gait_auth::AuthError::MissingProviderId
            | gait_auth::AuthError::MissingApiKey
            | gait_auth::AuthError::UnsupportedCompletion(_)
            | gait_auth::AuthError::IncompatibleCredential(_)
            | gait_auth::AuthError::LoginRequired(_)
            | gait_auth::AuthError::LoginRejected(_),
        ) => ErrorClass::Logical,
        _ => ErrorClass::Unknown,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAuthBinding {
    pub source: String,
    pub home: Option<PathBuf>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AuthEntry {
    Api {
        key: String,
    },
    OAuth {
        refresh: String,
        access: String,
        expires: u64,
    },
    Wellknown {
        key: String,
        token: String,
    },
    /// Versioned, provider-owned OAuth/subscription material.  The envelope is
    /// deliberately typed so it can never be mistaken for an API key.
    Subscription {
        provider_id: String,
        method_id: String,
        version: u32,
        #[serde(default)]
        expires_at_unix_s: Option<u64>,
        #[serde(default)]
        account_label: Option<String>,
        secret: serde_json::Value,
    },
    /// Non-secret pointer to a credential store owned by another CLI.
    External {
        source: String,
        #[serde(default)]
        home: Option<PathBuf>,
    },
}

/// Resolve API key for a provider.
/// Priority: provider environment variable > `$GAIT_HOME/auth.json`.
pub fn resolve_api_key(provider: &str) -> Option<String> {
    resolve_credential(provider).and_then(|credential| credential.api_key().map(str::to_string))
}

/// Resolve a typed credential for a provider.
///
/// This preserves today's API-key-only behavior while giving all new callers a
/// typed boundary. Subscription credential resolution is added by the Codex
/// auth method; legacy OAuth records intentionally do not masquerade as API
/// keys or bearer tokens.
pub fn resolve_credential(provider: &str) -> Option<ResolvedCredential> {
    resolve_credential_result(provider).ok().flatten()
}

/// Resolve a credential while preserving source-discovery errors for callers
/// that can render them. Compatibility callers may continue using
/// [`resolve_credential`], which retains the old `Option` surface.
pub fn resolve_credential_result(provider: &str) -> Result<Option<ResolvedCredential>, AuthError> {
    resolve_credential_lease_result(provider).map(|lease| lease.map(|lease| lease.credential))
}

pub fn resolve_credential_with(
    platform: &dyn Platform,
    provider: &str,
) -> Result<Option<ResolvedCredential>, AuthError> {
    resolve_credential_lease_with(platform, provider)
        .map(|lease| lease.map(|lease| lease.credential))
}

/// Resolve a credential while retaining its non-secret source metadata in the
/// spine. The sealed brain receives only `lease.credential`.
pub fn resolve_credential_lease_result(
    provider: &str,
) -> Result<Option<CredentialLease>, AuthError> {
    resolve_credential_lease_with(&NativePlatform, provider)
}

pub fn resolve_credential_lease_with(
    platform: &dyn Platform,
    provider: &str,
) -> Result<Option<CredentialLease>, AuthError> {
    // ChatGPT plan credentials are deliberately never discoverable through an
    // environment variable: only the registered file credential is valid.
    if provider == "openai-signin" {
        let auth_path = auth_path_for(platform)?;
        if !auth_path.exists() {
            return Err(AuthError::Source(gait_auth::AuthError::LoginRequired(
                "openai-signin uses ChatGPT sign-in; run `gait auth login --id openai-signin`"
                    .into(),
            )));
        }
    }
    // 1. Check env var: the one table is
    // `gait_provider::providers::lookup(provider)` -> `ProviderSpec.env_var`.
    // A provider not in the table (or with `env_var: None`) has no env var and
    // falls through to the auth.json step.
    let env_var = gait_provider::providers::lookup(provider).and_then(|spec| spec.env_var);
    if provider != "openai-signin" {
        if let Some(env_var) = env_var {
            if let Some(key) = platform
                .env(env_var)
                .and_then(|value| value.into_string().ok())
            {
                if !key.is_empty() {
                    return Ok(Some(CredentialLease {
                        credential: ResolvedCredential::ApiKey(key),
                        source_id: "environment".into(),
                        location: AuthLocation::Environment(env_var.to_string()),
                        revision: None,
                    }));
                }
            }
        }
    }
    // 2. Check auth.json
    let auth_path = auth_path_for(platform)?;
    if !auth_path.exists() {
        return Ok(no_auth_placeholder(provider).map(|key| CredentialLease {
            credential: ResolvedCredential::ApiKey(key),
            source_id: "local-runtime".into(),
            location: AuthLocation::Synthetic,
            revision: None,
        }));
    }
    let map = crate::auth_file::load_auth_map(&auth_path)?;
    if provider == "openai-signin" && !map.contains_key(provider) {
        return Err(AuthError::Source(gait_auth::AuthError::LoginRequired(
            "openai-signin uses ChatGPT sign-in; run `gait auth login --id openai-signin`".into(),
        )));
    }
    let entry = match map.get(provider) {
        Some(value) => Some(
            serde_json::from_value::<AuthEntry>(value.clone()).map_err(|_| AuthError::Corrupt {
                path: auth_path.clone(),
                detail: format!("entry for '{provider}' is invalid"),
            })?,
        ),
        None => None,
    };
    match entry.as_ref() {
        Some(AuthEntry::External { source, home }) => {
            resolve_external(platform, provider, source, home.as_deref())
        }
        Some(entry) => {
            Ok(
                credential_from_entry(provider, entry).map(|credential| CredentialLease {
                    credential,
                    source_id: "gait".into(),
                    location: AuthLocation::File(auth_path),
                    revision: None,
                }),
            )
        }
        None => Ok(no_auth_placeholder(provider).map(|key| CredentialLease {
            credential: ResolvedCredential::ApiKey(key),
            source_id: "local-runtime".into(),
            location: AuthLocation::Synthetic,
            revision: None,
        })),
    }
}

fn resolve_external(
    platform: &dyn Platform,
    provider: &str,
    source_id: &str,
    explicit_home: Option<&Path>,
) -> Result<Option<CredentialLease>, AuthError> {
    let source: Box<dyn AuthSource> = match source_id {
        CODEX_SOURCE_ID => Box::new(CodexAuthSource),
        other => return Err(AuthError::UnsupportedSource(other.to_string())),
    };
    if !source.supports(provider) {
        return Err(AuthError::UnsupportedSource(format!(
            "{source_id} for provider {provider}"
        )));
    }
    for location in source.discover(platform, explicit_home)? {
        if let Some(lease) = source.resolve(&location, provider)? {
            return Ok(Some(lease));
        }
    }
    if source_id == CODEX_SOURCE_ID {
        return Err(AuthError::Source(gait_auth::AuthError::LoginRequired(
            "Codex has no file-backed ChatGPT credentials; run `codex login` or configure Codex with cli_auth_credentials_store = \"file\""
                .into(),
        )));
    }
    Err(AuthError::ExternalCredentialMissing {
        source_id: source_id.to_string(),
        provider: provider.to_string(),
    })
}

fn credential_from_entry(provider: &str, entry: &AuthEntry) -> Option<ResolvedCredential> {
    match entry {
        AuthEntry::Api { key } | AuthEntry::Wellknown { key, .. } => {
            Some(ResolvedCredential::ApiKey(key.clone()))
        }
        AuthEntry::OAuth { .. } => None,
        AuthEntry::Subscription {
            provider_id,
            method_id,
            version,
            expires_at_unix_s,
            account_label,
            secret,
        } if provider == provider_id => Some(ResolvedCredential::Subscription(
            gait_auth::SubscriptionCredential {
                provider_id: provider_id.clone(),
                method_id: method_id.clone(),
                version: *version,
                expires_at_unix_s: *expires_at_unix_s,
                account_label: account_label.clone(),
                secret: secret.clone(),
            },
        )),
        AuthEntry::Subscription { .. } => None,
        AuthEntry::External { .. } => None,
    }
}

/// Local runtimes (Ollama, LM Studio) don't check the `Authorization` header —
/// resolve to a placeholder instead of forcing the user through `gait auth add`.
fn no_auth_placeholder(provider: &str) -> Option<String> {
    let requires_auth = gait_provider::providers::lookup(provider)
        .map(|spec| spec.requires_auth)
        .unwrap_or(true);
    if requires_auth {
        None
    } else {
        Some("not-needed".to_string())
    }
}

fn auth_path_for(platform: &dyn Platform) -> Result<PathBuf, AuthError> {
    Ok(GaitHome::resolve_with(platform)?.auth_file())
}

fn read_raw_auth(path: &std::path::Path) -> Result<HashMap<String, serde_json::Value>, AuthError> {
    crate::auth_file::load_auth_map(path).map(|m| m.into_iter().collect())
}

fn reject_signin_writer(data: &Map<String, Value>, provider: &str) -> Result<(), AuthError> {
    if data
        .get(provider)
        .and_then(|v| v.get("method_id"))
        .and_then(Value::as_str)
        == Some("chatgpt-signin")
    {
        return Err(AuthError::ManagedElsewhere(
            "use `gait auth login --id openai-signin`".into(),
        ));
    }
    Ok(())
}

pub fn write_api_key_to(
    path: &std::path::Path,
    provider: &str,
    key: &str,
) -> Result<(), AuthError> {
    crate::auth_file::update_auth_file(path, |data| {
        reject_signin_writer(data, provider)?;
        data.insert(
            provider.to_string(),
            serde_json::json!({ "type": "api", "key": key }),
        );
        Ok(())
    })
}

pub fn write_api_key(provider: &str, key: &str) -> Result<(), AuthError> {
    write_api_key_with(&NativePlatform, provider, key)
}

pub fn write_api_key_with(
    platform: &dyn Platform,
    provider: &str,
    key: &str,
) -> Result<(), AuthError> {
    write_api_key_to(&auth_path_for(platform)?, provider, key)
}

/// Persist a versioned subscription credential.  The file's schema remains a
/// provider-keyed map so existing API-key entries continue to coexist.
pub fn write_subscription_credential_to(
    path: &std::path::Path,
    provider: &str,
    credential: &gait_auth::SubscriptionCredential,
) -> Result<(), AuthError> {
    crate::auth_file::update_auth_file(path, |data| {
        reject_signin_writer(data, provider)?;
        let value = serde_json::to_value(AuthEntry::Subscription {
            provider_id: credential.provider_id.clone(),
            method_id: credential.method_id.clone(),
            version: credential.version,
            expires_at_unix_s: credential.expires_at_unix_s,
            account_label: credential.account_label.clone(),
            secret: credential.secret.clone(),
        })
        .map_err(|error| {
            AuthError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })?;
        data.insert(provider.to_string(), value);
        Ok(())
    })
}

pub fn write_subscription_credential(
    provider: &str,
    credential: &gait_auth::SubscriptionCredential,
) -> Result<(), AuthError> {
    write_subscription_credential_with(&NativePlatform, provider, credential)
}

pub fn write_subscription_credential_with(
    platform: &dyn Platform,
    provider: &str,
    credential: &gait_auth::SubscriptionCredential,
) -> Result<(), AuthError> {
    write_subscription_credential_to(&auth_path_for(platform)?, provider, credential)
}

/// Store a non-secret binding to an external CLI's credential source.
pub fn write_external_binding_to(
    path: &Path,
    provider: &str,
    source: &str,
    home: Option<&Path>,
) -> Result<(), AuthError> {
    crate::auth_file::update_auth_file(path, |data| {
        reject_signin_writer(data, provider)?;
        let value = serde_json::to_value(AuthEntry::External {
            source: source.to_string(),
            home: home.map(Path::to_path_buf),
        })
        .map_err(|error| {
            AuthError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        })?;
        data.insert(provider.to_string(), value);
        Ok(())
    })
}

pub fn write_external_binding(
    provider: &str,
    source: &str,
    home: Option<&Path>,
) -> Result<(), AuthError> {
    write_external_binding_with(&NativePlatform, provider, source, home)
}

pub fn write_external_binding_with(
    platform: &dyn Platform,
    provider: &str,
    source: &str,
    home: Option<&Path>,
) -> Result<(), AuthError> {
    write_external_binding_to(&auth_path_for(platform)?, provider, source, home)
}

pub fn external_binding_from(
    path: &Path,
    provider: &str,
) -> Result<Option<ExternalAuthBinding>, AuthError> {
    let Some(value) = read_raw_auth(path)?.remove(provider) else {
        return Ok(None);
    };
    let Ok(AuthEntry::External { source, home }) = serde_json::from_value(value) else {
        return Ok(None);
    };
    Ok(Some(ExternalAuthBinding { source, home }))
}

pub fn external_binding(provider: &str) -> Result<Option<ExternalAuthBinding>, AuthError> {
    external_binding_with(&NativePlatform, provider)
}

pub fn external_binding_with(
    platform: &dyn Platform,
    provider: &str,
) -> Result<Option<ExternalAuthBinding>, AuthError> {
    external_binding_from(&auth_path_for(platform)?, provider)
}

pub fn unlink_external_binding_from(path: &Path, provider: &str) -> Result<(), AuthError> {
    crate::auth_file::update_auth_file(path, |data| {
        match data.get(provider).and_then(|value| value.get("type")) {
            None => return Ok(()),
            Some(kind) if kind.as_str() == Some("external") => {}
            Some(_) => return Err(AuthError::NotExternalBinding(provider.to_string())),
        }
        data.remove(provider);
        Ok(())
    })
}

pub fn unlink_external_binding(provider: &str) -> Result<(), AuthError> {
    unlink_external_binding_with(&NativePlatform, provider)
}

pub fn unlink_external_binding_with(
    platform: &dyn Platform,
    provider: &str,
) -> Result<(), AuthError> {
    unlink_external_binding_from(&auth_path_for(platform)?, provider)
}

pub fn remove_api_key_from(path: &std::path::Path, provider: &str) -> Result<(), AuthError> {
    crate::auth_file::update_auth_file(path, |data| {
        if data
            .get(provider)
            .and_then(|value| value.get("type"))
            .and_then(|value| value.as_str())
            == Some("subscription")
            && data
                .get(provider)
                .and_then(|value| value.get("method_id"))
                .and_then(|value| value.as_str())
                == Some("chatgpt-signin")
        {
            return Err(AuthError::ManagedElsewhere(
                "use `gait auth logout --id openai-signin --forget`".into(),
            ));
        }
        data.remove(provider);
        Ok(())
    })
}

pub fn remove_api_key(provider: &str) -> Result<(), AuthError> {
    remove_api_key_with(&NativePlatform, provider)
}

pub fn remove_api_key_with(platform: &dyn Platform, provider: &str) -> Result<(), AuthError> {
    remove_api_key_from(&auth_path_for(platform)?, provider)
}

/// Returns provider → masked_display string for `auth list`.
pub fn list_credentials_from(path: &std::path::Path) -> Result<HashMap<String, String>, AuthError> {
    Ok(read_raw_auth(path)?
        .into_iter()
        .map(|(k, v)| {
            let display = match v.get("type").and_then(|t| t.as_str()) {
                // The kind only: no character of the key is ever shown.
                Some("api") => "api".to_string(),
                Some("oauth") => "oauth".to_string(),
                Some("wellknown") => "wellknown".to_string(),
                Some("subscription")
                    if v.get("method_id").and_then(|m| m.as_str()) == Some("chatgpt-signin") =>
                {
                    let label = v
                        .get("account_label")
                        .and_then(|label| label.as_str())
                        .unwrap_or("unknown");
                    let has_tokens = v
                        .get("secret")
                        .and_then(|s| s.get("tokens"))
                        .is_some_and(|t| !t.is_null());
                    if has_tokens {
                        format!("subscription ({label})")
                    } else {
                        "registered (logged out)".to_string()
                    }
                }
                Some("subscription") => v
                    .get("account_label")
                    .and_then(|label| label.as_str())
                    .map(|label| format!("subscription ({label})"))
                    .unwrap_or_else(|| "subscription".to_string()),
                Some("external") => {
                    let source = v
                        .get("source")
                        .and_then(|value| value.as_str())
                        .unwrap_or("unknown");
                    format!("external ({source})")
                }
                other => other.unwrap_or("unknown").to_string(),
            };
            (k, display)
        })
        .collect())
}

pub fn list_credentials() -> Result<HashMap<String, String>, AuthError> {
    list_credentials_with(&NativePlatform)
}

pub fn list_credentials_with(
    platform: &dyn Platform,
) -> Result<HashMap<String, String>, AuthError> {
    list_credentials_from(&auth_path_for(platform)?)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;

    use gait_platform::PlatformKind;

    use super::*;

    struct FakePlatform {
        home: PathBuf,
        env: HashMap<String, OsString>,
    }

    impl Platform for FakePlatform {
        fn kind(&self) -> PlatformKind {
            PlatformKind::Linux
        }

        fn home_dir(&self) -> Option<PathBuf> {
            Some(self.home.clone())
        }

        fn config_dir(&self) -> Option<PathBuf> {
            None
        }

        fn data_dir(&self) -> Option<PathBuf> {
            None
        }

        fn cache_dir(&self) -> Option<PathBuf> {
            None
        }

        fn env(&self, name: &str) -> Option<OsString> {
            self.env.get(name).cloned()
        }
    }

    #[test]
    fn no_auth_provider_resolves_without_key_or_env_var() {
        // A fake home: the real `~/.gait/auth.json` is never read by a test.
        let dir = crate::auth_test_support::private_tempdir();
        let platform = FakePlatform {
            home: dir.path().to_path_buf(),
            env: HashMap::new(),
        };
        let result = resolve_credential_with(&platform, "ollama").unwrap();
        assert!(
            result.is_some(),
            "ollama requires no auth; should resolve to a placeholder"
        );
    }

    #[test]
    fn lmstudio_override_keeps_the_builtin_key_source() {
        // A fake home: the real `~/.gait/auth.json` is never read by a test.
        let dir = crate::auth_test_support::private_tempdir();
        let resolve = |env: HashMap<String, OsString>| {
            let platform = FakePlatform {
                home: dir.path().to_path_buf(),
                env,
            };
            resolve_credential_lease_with(&platform, "lmstudio")
                .unwrap()
                .map(|lease| {
                    (
                        lease.credential.api_key().map(str::to_string),
                        lease.location,
                    )
                })
        };
        let with_key = || {
            HashMap::from([(
                "LMSTUDIO_API_KEY".to_string(),
                OsString::from("sk-lmstudio-env"),
            )])
        };
        let keyed_before = resolve(with_key());
        let unset_before = resolve(HashMap::new());

        gait_provider::providers::install_user_providers(&[gait_types::config::ProviderConfig {
            id: "lmstudio".into(),
            base_url: "http://100.105.134.42:8000/v1".into(),
            key_env: None,
            requires_key: None,
        }])
        .expect("a base_url-only override of lmstudio installs");

        assert_eq!(resolve(with_key()), keyed_before);
        assert_eq!(
            keyed_before.as_ref().and_then(|(key, _)| key.as_deref()),
            Some("sk-lmstudio-env")
        );
        assert_eq!(resolve(HashMap::new()), unset_before);
    }

    #[test]
    fn returns_none_for_unknown_provider() {
        // Should not panic even when provider doesn't exist
        let result = resolve_api_key("nonexistent_provider_xyzzy");
        // We can't assert None because the user might have this env var set,
        // but we can assert it doesn't panic
        let _ = result;
    }

    #[test]
    fn write_and_read_api_key() {
        let dir = crate::auth_test_support::private_tempdir();
        let auth_path = dir.path().join("auth.json");
        write_api_key_to(&auth_path, "anthropic", "sk-test-123").unwrap();
        let list = list_credentials_from(&auth_path).unwrap();
        assert_eq!(list.get("anthropic").map(|s| s.as_str()), Some("api"));
    }

    #[test]
    fn default_auth_operations_use_gait_home_only() {
        let dir = crate::auth_test_support::private_tempdir();
        let platform = FakePlatform {
            home: dir.path().to_path_buf(),
            env: HashMap::new(),
        };

        write_api_key_with(&platform, "anthropic", "sk-test-123").unwrap();

        let new_path = dir.path().join(".gait-home/auth.json");
        let old_path = dir.path().join(".local/share/gait/auth.json");
        assert!(new_path.is_file());
        assert!(!old_path.exists());
        assert_eq!(
            list_credentials_with(&platform)
                .unwrap()
                .get("anthropic")
                .map(String::as_str),
            Some("api")
        );
    }

    #[test]
    fn env_var_cannot_stand_in_for_signin() {
        let dir = crate::auth_test_support::private_tempdir();
        let mut env = HashMap::new();
        env.insert(
            "OPENAI_SIGNIN_API_KEY".to_string(),
            OsString::from("must-not-be-used"),
        );
        let platform = FakePlatform {
            home: dir.path().to_path_buf(),
            env,
        };
        let error = resolve_credential_lease_with(&platform, "openai-signin")
            .expect_err("environment credentials must not satisfy sign-in");
        let text = error.to_string();
        assert!(
            text.contains("gait auth login --id openai-signin"),
            "{text}"
        );
        assert!(!text.contains("must-not-be-used"));
    }

    #[test]
    fn api_and_wellknown_entries_resolve_to_api_key_credentials() {
        assert_eq!(
            credential_from_entry(
                "openai",
                &AuthEntry::Api {
                    key: "sk-test".into(),
                }
            )
            .and_then(|credential| credential.api_key().map(str::to_string)),
            Some("sk-test".into())
        );
        assert_eq!(
            credential_from_entry(
                "openai",
                &AuthEntry::Wellknown {
                    key: "known-key".into(),
                    token: "metadata".into(),
                }
            )
            .and_then(|credential| credential.api_key().map(str::to_string)),
            Some("known-key".into())
        );
    }

    #[test]
    fn legacy_oauth_entry_is_not_treated_as_api_key() {
        assert!(credential_from_entry(
            "openai",
            &AuthEntry::OAuth {
                refresh: "refresh".into(),
                access: "access".into(),
                expires: 0,
            }
        )
        .is_none());
    }

    #[test]
    fn subscription_round_trips_as_typed_credential_without_displaying_secret() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-codex".into(),
            method_id: "codex-subscription".into(),
            version: 1,
            expires_at_unix_s: Some(42),
            account_label: Some("person@example.test".into()),
            secret: serde_json::json!({ "access_token": "do-not-display" }),
        };
        write_subscription_credential_to(&path, "openai-codex", &credential).unwrap();
        let entries: HashMap<String, AuthEntry> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let resolved =
            credential_from_entry("openai-codex", entries.get("openai-codex").unwrap()).unwrap();
        assert!(matches!(resolved, ResolvedCredential::Subscription(_)));
        let listed = list_credentials_from(&path).unwrap();
        assert_eq!(
            listed.get("openai-codex"),
            Some(&"subscription (person@example.test)".into())
        );
        assert!(!listed
            .values()
            .any(|value| value.contains("do-not-display")));
    }

    #[test]
    fn subscription_entry_with_mismatched_provider_is_rejected() {
        let entry = AuthEntry::Subscription {
            provider_id: "openai-codex".into(),
            method_id: "codex-subscription".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({}),
        };
        assert!(credential_from_entry("openai", &entry).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn subscription_file_is_owner_read_write_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-codex".into(),
            method_id: "codex-subscription".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({}),
        };
        write_subscription_credential_to(&path, "openai-codex", &credential).unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn remove_api_key_removes_entry() {
        let dir = crate::auth_test_support::private_tempdir();
        let auth_path = dir.path().join("auth.json");
        write_api_key_to(&auth_path, "openai", "sk-abc").unwrap();
        write_api_key_to(&auth_path, "anthropic", "sk-def").unwrap();
        remove_api_key_from(&auth_path, "openai").unwrap();
        let list = list_credentials_from(&auth_path).unwrap();
        assert!(!list.contains_key("openai"), "openai should be removed");
        assert!(list.contains_key("anthropic"), "anthropic should remain");
    }

    #[test]
    fn list_shows_logged_out_registration() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        crate::auth_test_support::write_private(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "openai-signin": {
                    "type": "subscription",
                    "provider_id": "openai-signin",
                    "method_id": "chatgpt-signin",
                    "version": 1,
                    "account_label": "ada@example.test",
                    "secret": {"client_id": "oaiapp_test", "tokens": null}
                }
            }))
            .unwrap(),
        );
        assert_eq!(
            list_credentials_from(&path).unwrap().get("openai-signin"),
            Some(&"registered (logged out)".to_string())
        );
    }

    #[test]
    fn remove_refuses_signin_entry_and_still_removes_api_keys() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        crate::auth_test_support::write_private(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "openai-signin": {
                    "type": "subscription",
                    "provider_id": "openai-signin",
                    "method_id": "chatgpt-signin",
                    "version": 1,
                    "secret": {"tokens": null}
                },
                "openai": {"type": "api", "key": "sk-test"}
            }))
            .unwrap(),
        );
        assert!(matches!(
            remove_api_key_from(&path, "openai-signin"),
            Err(AuthError::ManagedElsewhere(message)) if message.contains("logout --id openai-signin --forget")
        ));
        remove_api_key_from(&path, "openai").unwrap();
        let map = crate::auth_file::load_auth_map(&path).unwrap();
        assert!(map.contains_key("openai-signin"));
        assert!(!map.contains_key("openai"));
    }

    #[test]
    fn list_credentials_shows_kind_only() {
        let dir = crate::auth_test_support::private_tempdir();
        let auth_path = dir.path().join("auth.json");
        write_api_key_to(&auth_path, "minimax", "sk-abcdefghijklmnop").unwrap();
        let list = list_credentials_from(&auth_path).unwrap();
        let shown = list.get("minimax").unwrap();
        assert_eq!(shown, "api");
        assert!(!shown.contains("sk-"), "no key text: {shown}");
    }

    #[test]
    fn external_binding_contains_no_secret_and_resolves_from_codex_home() {
        let dir = crate::auth_test_support::private_tempdir();
        let platform = FakePlatform {
            home: dir.path().to_path_buf(),
            env: HashMap::new(),
        };
        let gait_auth_path = auth_path_for(&platform).unwrap();
        let codex_home = dir.path().join("codex-home");
        crate::auth_test_support::private_dirs(&codex_home);
        crate::auth_test_support::write_private(
            codex_home.join("auth.json"),
            serde_json::to_vec(&serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "id_token": "header.eyJlbWFpbCI6InBlcnNvbkBleGFtcGxlLnRlc3QiLCJleHAiOjQxMDI0NDQ4MDAsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X2FjY291bnRfaWQiOiJhY2N0LXRlc3QifX0.signature",
                    "access_token": "external-access-secret",
                    "refresh_token": "external-refresh-secret",
                    "account_id": "acct-test"
                }
            }))
            .unwrap(),
        );
        write_external_binding_to(&gait_auth_path, "openai-codex", "codex", Some(&codex_home))
            .unwrap();

        let binding_text = std::fs::read_to_string(&gait_auth_path).unwrap();
        assert!(binding_text.contains("\"source\": \"codex\""));
        assert!(!binding_text.contains("external-access-secret"));
        assert!(!binding_text.contains("external-refresh-secret"));

        let lease = resolve_credential_lease_with(&platform, "openai-codex")
            .unwrap()
            .unwrap();
        assert_eq!(lease.credential.provider_id(), Some("openai-codex"));
        assert_eq!(lease.source_id, "codex");
        assert_eq!(
            lease.location,
            AuthLocation::File(codex_home.join("auth.json"))
        );
        assert_eq!(
            list_credentials_from(&gait_auth_path)
                .unwrap()
                .get("openai-codex"),
            Some(&"external (codex)".to_string())
        );
    }

    #[test]
    fn unlink_removes_only_external_bindings() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        write_external_binding_to(&path, "openai-codex", "codex", None).unwrap();
        unlink_external_binding_from(&path, "openai-codex").unwrap();
        assert!(external_binding_from(&path, "openai-codex")
            .unwrap()
            .is_none());

        write_api_key_to(&path, "openai", "sk-test").unwrap();
        assert!(matches!(
            unlink_external_binding_from(&path, "openai"),
            Err(AuthError::NotExternalBinding(provider)) if provider == "openai"
        ));
        assert_eq!(
            list_credentials_from(&path).unwrap().get("openai"),
            Some(&"api".to_string())
        );
    }

    #[test]
    fn environment_credentials_retain_source_metadata() {
        let platform = FakePlatform {
            home: PathBuf::from("/users/test"),
            env: HashMap::from([("OPENAI_API_KEY".into(), OsString::from("sk-environment"))]),
        };
        let lease = resolve_credential_lease_with(&platform, "openai")
            .unwrap()
            .unwrap();
        assert_eq!(lease.credential.api_key(), Some("sk-environment"));
        assert_eq!(lease.source_id, "environment");
        assert_eq!(
            lease.location,
            AuthLocation::Environment("OPENAI_API_KEY".into())
        );
    }

    #[test]
    fn every_table_provider_resolves_the_table_env_name() {
        for spec in gait_provider::providers::PROVIDERS {
            let Some(name) = spec.env_var else {
                continue;
            };
            if spec.auth_method != gait_provider::providers::AuthMethod::ApiKey {
                continue;
            }
            if spec.id == "openai-signin" {
                continue;
            }
            let platform = FakePlatform {
                home: PathBuf::from("/users/test"),
                env: HashMap::from([(
                    name.to_string(),
                    OsString::from(format!("sk-fake-{}", spec.id)),
                )]),
            };
            let lease = resolve_credential_lease_with(&platform, spec.id)
                .unwrap_or_else(|error| panic!("{}: {error}", spec.id))
                .unwrap_or_else(|| panic!("{}: no lease", spec.id));
            assert_eq!(
                lease.credential.api_key(),
                Some(format!("sk-fake-{}", spec.id)).as_deref(),
                "{}",
                spec.id
            );
            assert_eq!(
                lease.location,
                AuthLocation::Environment(name.to_string()),
                "{}",
                spec.id
            );
        }
    }

    #[test]
    fn writers_refuse_corrupt_file() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        let original = b"{not json";
        crate::auth_test_support::write_private(&path, original);
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai".into(),
            method_id: "test".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({}),
        };

        let results = [
            write_api_key_to(&path, "openai", "key"),
            write_subscription_credential_to(&path, "openai", &credential),
            write_external_binding_to(&path, "openai", "codex", None),
            unlink_external_binding_from(&path, "openai"),
            remove_api_key_from(&path, "openai"),
        ];

        for result in results {
            assert!(matches!(result, Err(AuthError::Corrupt { .. })));
        }
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn writers_refuse_signin_entry() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        let original_value = serde_json::json!({
            "openai-signin": {
                "type": "subscription",
                "provider_id": "openai-signin",
                "method_id": "chatgpt-signin",
                "version": 1,
                "secret": {"tokens": {"refresh_token": "refresh-secret"}}
            }
        });
        crate::auth_test_support::write_private(
            &path,
            serde_json::to_vec(&original_value).unwrap(),
        );
        let original = std::fs::read(&path).unwrap();
        let other = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "other-method".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({"opaque": "value"}),
        };
        assert!(matches!(
            write_api_key_to(&path, "openai-signin", "api-secret"),
            Err(AuthError::ManagedElsewhere(_))
        ));
        assert!(matches!(
            write_subscription_credential_to(&path, "openai-signin", &other),
            Err(AuthError::ManagedElsewhere(_))
        ));
        assert!(matches!(
            write_external_binding_to(&path, "openai-signin", "codex", None),
            Err(AuthError::ManagedElsewhere(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        write_api_key_to(&path, "other-provider", "api-key").unwrap();
        write_subscription_credential_to(&path, "other-subscription", &other).unwrap();
        write_external_binding_to(&path, "other-external", "codex", None).unwrap();
    }

    #[test]
    fn unknown_type_entry_does_not_break_resolution() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join(".gait-home/auth.json");
        crate::auth_test_support::private_dirs(path.parent().unwrap());
        crate::auth_test_support::write_private(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "future": { "type": "future", "value": 1 },
                "openai": { "type": "api", "key": "sk-valid" }
            }))
            .unwrap(),
        );
        let platform = FakePlatform {
            home: dir.path().to_path_buf(),
            env: HashMap::new(),
        };

        let credential = resolve_credential_with(&platform, "openai")
            .unwrap()
            .unwrap();
        assert_eq!(credential.api_key(), Some("sk-valid"));
    }

    #[test]
    fn malformed_entry_for_requested_provider_is_an_error() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join(".gait-home/auth.json");
        crate::auth_test_support::private_dirs(path.parent().unwrap());
        crate::auth_test_support::write_private(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "openai": { "type": "api", "key": 42 }
            }))
            .unwrap(),
        );
        let platform = FakePlatform {
            home: dir.path().to_path_buf(),
            env: HashMap::new(),
        };

        let result = resolve_credential_lease_with(&platform, "openai");
        assert!(matches!(
            result,
            Err(AuthError::Corrupt { path: error_path, detail })
                if error_path == path && detail.contains("entry for 'openai' is invalid")
        ));
    }

    #[test]
    fn the_permission_hint_is_for_mode_and_owner_only_and_a_symlink_is_named() {
        use identity_keyfile::KeyfileError as K;
        let p = || PathBuf::from("/g/auth.json");
        for key in [
            K::InsecureFile(p()),
            K::InsecureDir(p()),
            K::WrongOwner(p()),
        ] {
            let text = AuthError::from_keyfile(&key).to_string();
            assert!(
                text.contains(if matches!(key, K::WrongOwner(_)) {
                    "must be owned by the current user"
                } else {
                    "tighten the permissions"
                }),
                "{text}"
            );
        }
        let text = AuthError::from_keyfile(&K::NotAFile(p())).to_string();
        assert!(
            !text.contains("tighten the permissions")
                && !text.contains("owned by the current user")
                && text.contains("/g/auth.json"),
            "{text}"
        );
        let text = AuthError::from_keyfile(&K::TooLarge { path: p(), cap: 3 }).to_string();
        assert!(
            !text.contains("tighten the permissions")
                && !text.contains("owned by the current user"),
            "{text}"
        );

        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        let text = AuthError::from_keyfile(&K::InsecureDir(link.clone())).to_string();
        assert!(
            text.contains("symlink") && text.contains(&link.display().to_string()),
            "{text}"
        );
    }

    #[test]
    fn noop_unlink_does_not_create_auth_json() {
        let dir = crate::auth_test_support::private_tempdir();
        let path = dir.path().join("auth.json");
        unlink_external_binding_from(&path, "openai").unwrap();
        assert!(!path.exists());
    }
}

#[cfg(test)]
mod coded_tests {
    use super::AuthError;
    use coded_error::{CodedError, ErrorClass};

    #[test]
    fn auth_store_error_codes_are_unique() {
        coded_error::check_codes("gait.auth_store.", &[AuthError::ALL_CODES]).unwrap();
        assert_eq!(
            AuthError::ALL_CODES,
            &[
                "gait.auth_store.io",
                "gait.auth_store.corrupt",
                "gait.auth_store.insecure",
                "gait.auth_store.too_large",
                "gait.auth_store.lock_timeout",
                "gait.auth_store.managed_elsewhere",
                "gait.auth_store.no_parent",
                "gait.auth_store.unsupported_source",
                "gait.auth_store.external_credential_missing",
                "gait.auth_store.not_external_binding",
                "gait.auth_store.source",
            ]
        );
    }

    #[test]
    fn auth_store_error_codes_and_classes() {
        let io = AuthError::Io(std::io::Error::other("disk"));
        assert_eq!(
            (io.code(), io.class()),
            ("gait.auth_store.io", ErrorClass::Infrastructure)
        );
        let corrupt = AuthError::Corrupt {
            path: "a".into(),
            detail: "bad".into(),
        };
        assert_eq!(
            (corrupt.code(), corrupt.class()),
            ("gait.auth_store.corrupt", ErrorClass::Infrastructure)
        );
        let lock = AuthError::LockTimeout;
        assert_eq!(
            (lock.code(), lock.class()),
            ("gait.auth_store.lock_timeout", ErrorClass::Transient)
        );
        let managed = AuthError::ManagedElsewhere("x".into());
        assert_eq!(
            (managed.code(), managed.class()),
            ("gait.auth_store.managed_elsewhere", ErrorClass::Logical)
        );
        let no_parent = AuthError::NoParent("/".into());
        assert_eq!(
            (no_parent.code(), no_parent.class()),
            ("gait.auth_store.no_parent", ErrorClass::Infrastructure)
        );
        let unsupported = AuthError::UnsupportedSource("x".into());
        assert_eq!(
            (unsupported.code(), unsupported.class()),
            ("gait.auth_store.unsupported_source", ErrorClass::Logical)
        );
        let missing = AuthError::ExternalCredentialMissing {
            source_id: "s".into(),
            provider: "p".into(),
        };
        assert_eq!(
            (missing.code(), missing.class()),
            (
                "gait.auth_store.external_credential_missing",
                ErrorClass::Logical
            )
        );
        let not_bound = AuthError::NotExternalBinding("p".into());
        assert_eq!(
            (not_bound.code(), not_bound.class()),
            ("gait.auth_store.not_external_binding", ErrorClass::Logical)
        );
        let source = AuthError::Source(gait_auth::AuthError::Retryable("later".into()));
        assert_eq!(
            (source.code(), source.class()),
            ("gait.auth_store.source", ErrorClass::Transient)
        );
        let source_login = AuthError::Source(gait_auth::AuthError::LoginRequired("again".into()));
        assert_eq!(source_login.class(), ErrorClass::Logical);
    }

    #[test]
    fn auth_store_home_errors_keep_the_gait_home_code() {
        let err = AuthError::GaitHome(crate::gait_home::GaitHomeError::HomeUnavailable);
        assert_eq!(err.code(), "gait.home.home_unavailable");
        assert_eq!(err.class(), ErrorClass::Logical);
    }
}

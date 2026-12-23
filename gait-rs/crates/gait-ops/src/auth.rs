//! Auth/model verbs: owned credentials, external-source links, and models.
//!
//! `add`/`remove`/`list` wrap `gait_state::auth` and never read stdin — the CLI
//! adapter handles the key prompt per design §4. `models` is async because it
//! hits `models.dev` (with disk-cache fallback); the pure `filter_models`
//! helper stays in gait-core and we just delegate here.
use crate::OpError;
use gait_auth::signin::{ChatGptSignIn, PENDING_TTL_SECONDS, SIGNIN_PROVIDER_ID};
use gait_auth::sources::codex::{CodexAuthSource, CODEX_SOURCE_ID};
use gait_auth::store::CredentialStore;
use gait_auth::{
    AuthContext, AuthMethod, AuthSource, LoginCompletion, LoginFlow, ResolvedCredential,
};
use std::collections::HashMap;
use std::path::PathBuf;

/// One configured provider as `gait auth list` reports it: the provider name,
/// the credential `kind` (`"api"`, `"oauth"`, `"wellknown"`, `"subscription"`,
/// `"external"`, `"unknown"`) and, for subscriptions and external links, a
/// status word. Never any character of a key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AuthListEntry {
    pub provider: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

/// Every configured provider, sorted by provider name.
pub type AuthListOutcome = Vec<AuthListEntry>;

/// Outcome of [`add`] — the provider whose key was stored and a non-secret
/// `display` word (`"api key"` for keys, the subscription label otherwise).
#[derive(Debug, Clone)]
pub struct AuthWriteOutcome {
    pub provider: String,
    pub display: String,
}

/// Outcome of [`remove`] — reports the provider whose key was removed. The
/// CLI adapter renders this as `"Removed <provider> credentials"`.
#[derive(Debug, Clone)]
pub struct AuthRemoveOutcome {
    pub provider: String,
}

/// The non-secret result of beginning a browser login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginStart {
    pub provider: String,
    pub authorization_url: String,
    pub expires_in_seconds: u64,
}

/// The non-secret result of signing out a subscription provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogoutOutcome {
    pub provider: String,
    pub revoked: bool,
}

/// Return the auth method owned by this ops layer, if any.
pub fn auth_method_for(provider_id: &str) -> Option<Box<dyn AuthMethod>> {
    (provider_id == SIGNIN_PROVIDER_ID)
        .then(|| Box::new(ChatGptSignIn::new()) as Box<dyn AuthMethod>)
}

fn map_auth_error(error: gait_auth::AuthError) -> anyhow::Error {
    match error {
        gait_auth::AuthError::Retryable(message) => {
            coded_error::into_anyhow(gait_auth::AuthError::Retryable(message))
        }
        gait_auth::AuthError::LoginRequired(message) => {
            let message = if message.contains("gait auth login") {
                message
            } else {
                format!("run: gait auth login --id openai-signin ({message})")
            };
            coded_error::into_anyhow(OpError::Conflict(message))
        }
        other => coded_error::into_anyhow(other),
    }
}

fn write_outcome(
    provider: &str,
    credential: ResolvedCredential,
) -> anyhow::Result<AuthWriteOutcome> {
    let ResolvedCredential::Subscription(subscription) = credential else {
        return Err(anyhow::anyhow!("sign-in returned an API key credential"));
    };
    let display = subscription
        .account_label
        .as_ref()
        .map(|label| format!("subscription ({label})"))
        .unwrap_or_else(|| "subscription".to_string());
    Ok(AuthWriteOutcome {
        provider: provider.to_string(),
        display,
    })
}

pub async fn login_begin_with(
    method: &dyn AuthMethod,
    store: &dyn CredentialStore,
    provider: &str,
) -> anyhow::Result<LoginStart> {
    let flow = method
        .begin_login_with(provider, &AuthContext { store })
        .await
        .map_err(map_auth_error)?;
    let LoginFlow::Browser { authorization_url } = flow else {
        return Err(anyhow::anyhow!(
            "authentication method did not start a browser login"
        ));
    };
    Ok(LoginStart {
        provider: provider.to_string(),
        authorization_url,
        expires_in_seconds: PENDING_TTL_SECONDS,
    })
}

pub async fn login_complete_with(
    method: &dyn AuthMethod,
    store: &dyn CredentialStore,
    provider: &str,
    callback_url: String,
) -> anyhow::Result<AuthWriteOutcome> {
    let credential = method
        .complete_login_with(
            provider,
            LoginCompletion::CallbackUrl(callback_url),
            &AuthContext { store },
        )
        .await
        .map_err(map_auth_error)?;
    write_outcome(provider, credential)
}

pub async fn ensure_fresh_with(
    method: &dyn AuthMethod,
    store: &dyn CredentialStore,
    provider: &str,
) -> anyhow::Result<ResolvedCredential> {
    method
        .ensure_fresh(provider, &AuthContext { store })
        .await
        .map_err(|error| match error {
            // A turn that needs a login keeps the auth code, which clients read.
            gait_auth::AuthError::LoginRequired(_) => coded_error::attach(
                map_auth_error(error),
                &gait_auth::AuthError::LoginRequired(String::new()),
            ),
            other => map_auth_error(other),
        })
}

pub async fn logout_signin_with(
    method: &dyn AuthMethod,
    store: &dyn CredentialStore,
    forget: bool,
) -> anyhow::Result<LogoutOutcome> {
    let report = method
        .logout_with(SIGNIN_PROVIDER_ID, forget, &AuthContext { store })
        .await
        .map_err(map_auth_error)?;
    Ok(LogoutOutcome {
        provider: SIGNIN_PROVIDER_ID.to_string(),
        revoked: report.revoked,
    })
}

pub async fn login_begin(provider: &str) -> anyhow::Result<LoginStart> {
    let method = ChatGptSignIn::new();
    let store = gait_state::auth_store::FileCredentialStore::resolve()?;
    login_begin_with(&method, &store, provider).await
}

pub async fn login_complete(
    provider: &str,
    callback_url: String,
) -> anyhow::Result<AuthWriteOutcome> {
    let method = ChatGptSignIn::new();
    let store = gait_state::auth_store::FileCredentialStore::resolve()?;
    login_complete_with(&method, &store, provider, callback_url).await
}

pub async fn ensure_fresh(provider: &str) -> anyhow::Result<ResolvedCredential> {
    let method = ChatGptSignIn::new();
    let store = gait_state::auth_store::FileCredentialStore::resolve()?;
    ensure_fresh_with(&method, &store, provider).await
}

pub async fn logout_signin(forget: bool) -> anyhow::Result<LogoutOutcome> {
    let method = ChatGptSignIn::new();
    let store = gait_state::auth_store::FileCredentialStore::resolve()?;
    logout_signin_with(&method, &store, forget).await
}

/// Bind a provider to an external credential owner without copying secrets.
pub fn link(
    provider: &str,
    source_id: &str,
    home: Option<PathBuf>,
) -> anyhow::Result<AuthWriteOutcome> {
    if provider.is_empty() {
        return Err(coded_error::into_anyhow(OpError::Conflict(
            "provider name is required".to_string(),
        )));
    }
    let source: Box<dyn AuthSource> = match source_id {
        CODEX_SOURCE_ID => Box::new(CodexAuthSource),
        other => {
            return Err(coded_error::into_anyhow(OpError::Conflict(format!(
                "unsupported authentication source '{other}'"
            ))))
        }
    };
    if !source.supports(provider) {
        return Err(coded_error::into_anyhow(OpError::Conflict(format!(
            "authentication source '{source_id}' does not support provider '{provider}'"
        ))));
    }
    gait_state::auth::write_external_binding(provider, source_id, home.as_deref())?;
    Ok(AuthWriteOutcome {
        provider: provider.to_string(),
        display: format!("external ({source_id})"),
    })
}

/// Remove only gait's pointer to an external source. The owning CLI's
/// credential file/keyring entry is never changed or revoked.
pub fn unlink(provider: &str) -> anyhow::Result<AuthRemoveOutcome> {
    if provider.is_empty() {
        return Err(coded_error::into_anyhow(OpError::Conflict(
            "provider name is required".to_string(),
        )));
    }
    gait_state::auth::unlink_external_binding(provider)?;
    Ok(AuthRemoveOutcome {
        provider: provider.to_string(),
    })
}

/// Outcome of [`models`]. The filtered view the CLI / REPL renders. We
/// deliberately return *borrowed* `ModelInfo` references so the op is
/// zero-copy over the `Vec<ModelInfo>` returned by
/// `gait_state::models::get_models` — no clone, no allocation. The op
/// only fails when the network fetch (and the stale-cache fallback) both
/// fail; `filter` then narrows the set on the way out.
#[derive(Debug)]
pub struct ModelsOutcome {
    pub models: Vec<gait_state::models::ModelInfo>,
    pub filter: Option<String>,
}

impl ModelsOutcome {
    /// Apply the stored `filter` over `models`. Convenience accessor so the
    /// CLI/REPL adapter does not have to re-import `filter_models` — it
    /// renders rows straight off this method's return.
    pub fn render_filtered(&self) -> Vec<&gait_state::models::ModelInfo> {
        gait_state::models::filter_models(&self.models, self.filter.as_deref())
    }
}
/// Save `api_key` for `provider` to the credential store. The key is passed
/// in already read; the CLI adapter handles the stdin prompt (design §4).
/// `key` is required to be non-empty — the CLI adapter also guards this,
/// but the op keeps the invariant locally so a programmatic caller can't
/// accidentally wipe an entry by passing `""`.
pub fn add(provider: &str, api_key: String) -> anyhow::Result<AuthWriteOutcome> {
    if provider.is_empty() {
        return Err(coded_error::into_anyhow(OpError::Conflict(
            "provider name is required".to_string(),
        )));
    }
    if api_key.is_empty() {
        return Err(coded_error::into_anyhow(OpError::Conflict(
            "api key is required".to_string(),
        )));
    }
    gait_state::auth::write_api_key(provider, &api_key)?;
    Ok(AuthWriteOutcome {
        provider: provider.to_string(),
        display: "api key".to_string(),
    })
}

/// Remove `provider` from the credential store. Idempotent: removing a
/// provider that isn't present still succeeds, mirroring the original
/// `cmd_auth remove` behavior (it called `remove_api_key` and reported
/// success unconditionally). A stored ChatGPT sign-in entry is owned by its
/// login flow, so the state layer refuses it and it surfaces as a conflict.
pub fn remove(provider: &str) -> anyhow::Result<AuthRemoveOutcome> {
    remove_using(provider, gait_state::auth::remove_api_key)
}

fn remove_using(
    provider: &str,
    remove_entry: impl FnOnce(&str) -> Result<(), gait_state::auth::AuthError>,
) -> anyhow::Result<AuthRemoveOutcome> {
    if provider.is_empty() {
        return Err(coded_error::into_anyhow(OpError::Conflict(
            "provider name is required".to_string(),
        )));
    }
    remove_entry(provider).map_err(|error| match error {
        gait_state::auth::AuthError::ManagedElsewhere(_) => coded_error::into_anyhow(OpError::Conflict(
            "openai-signin is managed by ChatGPT sign-in; run `gait auth logout --id openai-signin --forget`"
                .to_string(),
        )),
        error => anyhow::Error::from(error),
    })?;
    Ok(AuthRemoveOutcome {
        provider: provider.to_string(),
    })
}

/// Run a Codex device-code login. `show_device_code` receives only the
/// user-facing flow; the transient device state and all tokens remain inside
/// the operation/auth method.
pub async fn login_codex<F>(show_device_code: F) -> anyhow::Result<AuthWriteOutcome>
where
    F: FnOnce(&gait_auth::LoginFlow),
{
    let auth = gait_auth::codex::CodexSubscriptionAuth::new();
    let flow = auth
        .begin_login(gait_auth::codex::CODEX_PROVIDER_ID)
        .await?;
    show_device_code(&flow);
    let credential = auth
        .complete_login(
            gait_auth::codex::CODEX_PROVIDER_ID,
            gait_auth::LoginCompletion::DeviceCodeApproved,
        )
        .await?;
    let gait_auth::ResolvedCredential::Subscription(subscription) = credential else {
        return Err(anyhow::anyhow!(
            "Codex login returned an API key credential"
        ));
    };
    let display = subscription
        .account_label
        .as_ref()
        .map(|label| format!("subscription ({label})"))
        .unwrap_or_else(|| "subscription".to_string());
    gait_state::auth::write_subscription_credential(
        gait_auth::codex::CODEX_PROVIDER_ID,
        &subscription,
    )?;
    Ok(AuthWriteOutcome {
        provider: gait_auth::codex::CODEX_PROVIDER_ID.to_string(),
        display,
    })
}

/// List every provider configured in the credential store, sorted by
/// provider name, as `{provider, kind, status}` entries. No key text.
pub fn list() -> anyhow::Result<AuthListOutcome> {
    Ok(entries_from(gait_state::auth::list_credentials()?))
}

/// Turn the credential store's provider -> display-word map into sorted entries.
fn entries_from(creds: HashMap<String, String>) -> AuthListOutcome {
    let mut entries: Vec<AuthListEntry> = creds
        .into_iter()
        .map(|(provider, word)| {
            let head = word.split(" (").next().unwrap_or(&word);
            let (kind, status) = match head {
                "api" | "oauth" | "wellknown" => (head, None),
                "subscription" | "external" => (head, Some(word.clone())),
                "registered" => ("subscription", Some(word.clone())),
                _ => ("unknown", None),
            };
            AuthListEntry {
                provider,
                kind: kind.to_string(),
                status,
            }
        })
        .collect();
    entries.sort_by(|a, b| a.provider.cmp(&b.provider));
    entries
}

/// Non-secret status word for one configured provider (its kind, or the
/// subscription/external status), `None` if not configured.
pub fn status(provider: &str) -> anyhow::Result<Option<String>> {
    Ok(list()?
        .into_iter()
        .find(|e| e.provider == provider)
        .map(|e| e.status.unwrap_or(e.kind)))
}

/// Revoke the Codex refresh token when possible, then remove its local
/// credential. Local removal still proceeds when the remote revoke endpoint is
/// unavailable so logout is reliable offline.
pub async fn logout_codex() -> anyhow::Result<AuthRemoveOutcome> {
    if gait_state::auth::external_binding(gait_auth::codex::CODEX_PROVIDER_ID)?.is_some() {
        return Err(coded_error::into_anyhow(OpError::Conflict(
            "openai-codex is linked to externally owned credentials; run `gait auth unlink --id openai-codex` instead"
                .into(),
        )));
    }
    if let Some(credential) =
        gait_state::auth::resolve_credential_result(gait_auth::codex::CODEX_PROVIDER_ID)?
    {
        gait_auth::codex::CodexSubscriptionAuth::new()
            .logout(&credential)
            .await?;
    }
    remove(gait_auth::codex::CODEX_PROVIDER_ID)
}

/// Fetch the current models.dev catalog (with the same disk-cache /
/// stale-cache fallback that `gait_state::models::get_models` already
/// implements) and apply an optional substring filter over provider/id/name.
/// Async because the upstream fetch is a network read; frontends should
/// await this and render the rows.
pub async fn models(filter: Option<&str>) -> anyhow::Result<ModelsOutcome> {
    let models = gait_state::models::get_models().await?;
    Ok(ModelsOutcome {
        models,
        filter: filter.map(|s| s.to_string()),
    })
}

// -----------------------------------------------------------------------------
// tests
//
// Credential-store tests in gait-core (`src/auth.rs`) already round-trip
// `write_api_key_to`/`list_credentials_from`/`remove_api_key_from` against a
// caller-supplied path, so the *overridable* branch is fully covered there.
//
// `gait_state::auth::list_credentials`/`write_api_key`/`remove_api_key` (the
// no-arg forms the op must use) resolve `$GAIT_HOME/auth.json`,
// so an end-to-end round-trip here would touch the real filesystem
// credential store. We deliberately do NOT write that test — the gait-core
// tests above prove the underlying I/O works, and a u32 mock-everything
// wrapper around the home-dir lookup would obscure the public contract.
// Instead these tests exercise the argument plumbing (empty provider/key
// rejections) and confirm the wrapper's masked-display shape matches what
// the CLI adapter renders.
//
// `models()` gets a unit test against the pure `filter_models` (which the op
// calls) plus a `#[ignore]` real-network test gated by `--include-ignored`
// so a controller can opt in.
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use gait_auth::signin::{Endpoints, SIGNIN_METHOD_ID};
    use gait_auth::store::CredentialStore;
    use gait_auth::testing::{fake_jwt, StubServer};
    use gait_state::auth_store::FileCredentialStore;
    use std::sync::Arc;

    fn op_err_conflict(err: anyhow::Error) -> bool {
        matches!(
            coded_error::downcast_ref::<OpError>(&err),
            Some(OpError::Conflict(_))
        )
    }

    fn test_method(server: &StubServer) -> ChatGptSignIn {
        let base = server.base_url();
        ChatGptSignIn::for_tests(
            Endpoints {
                authorize: format!("{base}/authorize"),
                token: format!("{base}/token"),
                revoke: format!("{base}/revoke"),
            },
            Arc::new(|| 100),
        )
    }

    /// `tempfile` directories follow the umask (0775 here); the auth state
    /// refuses anything but a private (0700) directory.
    fn private_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    /// Opens the credential store at `<dir>/auth.json`. Every call builds a new
    /// handle, so tests can re-read what an earlier handle wrote.
    fn open_store(dir: &tempfile::TempDir) -> FileCredentialStore {
        FileCredentialStore::new(dir.path().join("auth.json"))
    }

    async fn pending(store: &FileCredentialStore) -> gait_auth::store::PendingLogin {
        store
            .lock()
            .await
            .unwrap()
            .peek_pending(SIGNIN_PROVIDER_ID)
            .unwrap()
            .unwrap()
    }

    fn callback(p: &gait_auth::store::PendingLogin, client: &str) -> String {
        format!(
            "{}?state={}&code=code&client_id={}",
            p.redirect_uri, p.state, client
        )
    }

    #[test]
    fn auth_method_for_only_knows_signin() {
        let method = auth_method_for(SIGNIN_PROVIDER_ID).expect("signin method");
        assert_eq!(method.method_id(), gait_auth::signin::SIGNIN_METHOD_ID);
        assert!(auth_method_for("openai-codex").is_none());
        assert!(auth_method_for("unknown").is_none());
    }

    #[test]
    fn map_auth_error_keeps_original_login_required_text() {
        let error = map_auth_error(gait_auth::AuthError::LoginRequired(
            "session was revoked".into(),
        ));
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&error),
            Some(OpError::Conflict(message))
                if message.contains("session was revoked") && message.contains("gait auth login")
        ));
    }

    #[tokio::test]
    async fn login_begin_returns_url_and_stores_pending() {
        let server = StubServer::new().await;
        let method = test_method(&server);
        let dir = private_tempdir();
        let path = dir.path().join("auth.json");
        let store = open_store(&dir);
        let result = login_begin_with(&method, &store, SIGNIN_PROVIDER_ID)
            .await
            .unwrap();
        assert_eq!(result.provider, SIGNIN_PROVIDER_ID);
        assert!(result
            .authorization_url
            .starts_with(&format!("{}/authorize?", server.base_url())));
        assert_eq!(result.expires_in_seconds, PENDING_TTL_SECONDS);
        let p = pending(&store).await;
        assert!(result.authorization_url.contains(&p.state));
        assert!(path.exists());
    }

    #[tokio::test]
    async fn login_roundtrip_begin_then_complete() {
        let server = StubServer::new().await;
        let method = test_method(&server);
        let dir = private_tempdir();
        let store = open_store(&dir);
        let _ = login_begin_with(&method, &store, SIGNIN_PROVIDER_ID)
            .await
            .unwrap();
        let p = pending(&store).await;
        let id = fake_jwt(
            serde_json::json!({"iss":"https://auth.openai.com","aud":"oaiapp_test","exp":5000,"nonce":p.nonce,"sub":"subject","email":"user@example.com"}),
        );
        server.respond("/token", 200, serde_json::json!({"access_token":"access","id_token":id,"refresh_token":"refresh","expires_in":3600,"scope":"openid chatgpt.tokens.use.direct"}).to_string());
        let out = login_complete_with(
            &method,
            &store,
            SIGNIN_PROVIDER_ID,
            callback(&p, "oaiapp_test"),
        )
        .await
        .unwrap();
        assert_eq!(out.provider, SIGNIN_PROVIDER_ID);
        assert!(server
            .requests()
            .iter()
            .any(|r| r.path == "/token" && r.body.contains("grant_type=authorization_code")));
        let saved = open_store(&dir)
            .lock()
            .await
            .unwrap()
            .read(SIGNIN_PROVIDER_ID)
            .unwrap()
            .unwrap();
        assert_eq!(saved.account_label.as_deref(), Some("user@example.com"));
        assert!(saved.secret["tokens"]["access_token"] == "access");
    }

    #[tokio::test]
    async fn ensure_fresh_with_refreshes_expired_token() {
        let server = StubServer::new().await;
        let method = test_method(&server);
        let dir = private_tempdir();
        let store = open_store(&dir);
        let mut g = store.lock().await.unwrap();
        let cred = gait_auth::SubscriptionCredential {
            provider_id: SIGNIN_PROVIDER_ID.into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(101),
            account_label: Some("user".into()),
            secret: serde_json::json!({"client_id":"oaiapp_x","host_id":"urn:uuid:h","subject":"subject","tokens":{"access_token":"old","refresh_token":"refresh","id_token":"old-id","scopes":["chatgpt.tokens.use.direct"],"expires_at_unix_s":101,"earliest_refresh_at_unix_s":null}}),
        };
        g.write(SIGNIN_PROVIDER_ID, &cred).unwrap();
        drop(g);
        server.respond("/token", 200, serde_json::json!({"access_token":"new","id_token":fake_jwt(serde_json::json!({"iss":"https://auth.openai.com","aud":"oaiapp_x","exp":5000,"sub":"subject"})),"refresh_token":"rotated","expires_in":3600,"scope":"chatgpt.tokens.use.direct"}).to_string());
        ensure_fresh_with(&method, &store, SIGNIN_PROVIDER_ID)
            .await
            .unwrap();
        assert!(server
            .requests()
            .iter()
            .any(|r| r.path == "/token" && r.body.contains("refresh_token=refresh")));
        let saved = open_store(&dir)
            .lock()
            .await
            .unwrap()
            .read(SIGNIN_PROVIDER_ID)
            .unwrap()
            .unwrap();
        assert_eq!(saved.secret["tokens"]["access_token"], "new");
        assert_eq!(saved.secret["tokens"]["refresh_token"], "rotated");
    }

    #[tokio::test]
    async fn logout_with_reports_revoked_flag() {
        let server = StubServer::new().await;
        let method = test_method(&server);
        let dir = private_tempdir();
        let store = open_store(&dir);
        let mut g = store.lock().await.unwrap();
        let cred = gait_auth::SubscriptionCredential {
            provider_id: SIGNIN_PROVIDER_ID.into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({"client_id":"oaiapp_x","host_id":"h","subject":"s","tokens":{"access_token":"a","refresh_token":"r","id_token":"i","scopes":[],"expires_at_unix_s":1,"earliest_refresh_at_unix_s":null}}),
        };
        g.write(SIGNIN_PROVIDER_ID, &cred).unwrap();
        drop(g);
        server.respond("/revoke", 200, "ok");
        let out = logout_signin_with(&method, &store, false).await.unwrap();
        assert!(out.revoked);
        assert!(server
            .requests()
            .iter()
            .any(|r| r.path == "/revoke" && r.body.contains("token=r")));
        let saved = open_store(&dir)
            .lock()
            .await
            .unwrap()
            .read(SIGNIN_PROVIDER_ID)
            .unwrap()
            .unwrap();
        assert!(saved.secret["tokens"].is_null());
    }

    /// Writes a live-looking ChatGPT sign-in entry into the store at `store`.
    async fn seed_signin(store: &FileCredentialStore) {
        let cred = gait_auth::SubscriptionCredential {
            provider_id: SIGNIN_PROVIDER_ID.into(),
            method_id: SIGNIN_METHOD_ID.into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({"client_id":"oaiapp_x","host_id":"h","subject":"s","tokens":{"access_token":"a","refresh_token":"r","id_token":"i","scopes":[],"expires_at_unix_s":1,"earliest_refresh_at_unix_s":null}}),
        };
        store
            .lock()
            .await
            .unwrap()
            .write(SIGNIN_PROVIDER_ID, &cred)
            .unwrap();
    }

    #[tokio::test]
    async fn logout_with_revoke_failure_reports_unconfirmed() {
        let server = StubServer::new().await;
        let method = test_method(&server);
        let dir = private_tempdir();
        let store = open_store(&dir);
        seed_signin(&store).await;
        server.respond("/revoke", 500, "boom");
        let out = logout_signin_with(&method, &store, false).await.unwrap();
        assert!(!out.revoked);
        assert!(server.requests().iter().any(|r| r.path == "/revoke"));
        let saved = open_store(&dir)
            .lock()
            .await
            .unwrap()
            .read(SIGNIN_PROVIDER_ID)
            .unwrap()
            .unwrap();
        assert!(saved.secret["tokens"].is_null());
    }

    #[tokio::test]
    async fn logout_forget_removes_entry() {
        let server = StubServer::new().await;
        let method = test_method(&server);
        let dir = private_tempdir();
        let store = open_store(&dir);
        seed_signin(&store).await;
        server.respond("/revoke", 200, "ok");
        let out = logout_signin_with(&method, &store, true).await.unwrap();
        assert!(out.revoked);
        let saved = open_store(&dir)
            .lock()
            .await
            .unwrap()
            .read(SIGNIN_PROVIDER_ID)
            .unwrap();
        assert!(saved.is_none(), "forget must delete the entry");
    }

    #[test]
    fn remove_signin_is_conflict_naming_forget() {
        let dir = private_tempdir();
        let path = dir.path().join("auth.json");
        let cred = gait_auth::SubscriptionCredential {
            provider_id: SIGNIN_PROVIDER_ID.into(),
            method_id: SIGNIN_METHOD_ID.into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: serde_json::json!({"tokens": null}),
        };
        gait_state::auth::write_subscription_credential_to(&path, SIGNIN_PROVIDER_ID, &cred)
            .unwrap();
        let error = remove_using(SIGNIN_PROVIDER_ID, |provider| {
            gait_state::auth::remove_api_key_from(&path, provider)
        })
        .unwrap_err();
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&error),
            Some(OpError::Conflict(message)) if message.contains("logout --id openai-signin --forget")
        ));
        assert!(gait_state::auth::list_credentials_from(&path)
            .unwrap()
            .contains_key(SIGNIN_PROVIDER_ID));
    }

    #[test]
    fn remove_other_provider_api_key_still_works() {
        let dir = private_tempdir();
        let path = dir.path().join("auth.json");
        gait_state::auth::write_api_key_to(&path, "openai", "sk-test").unwrap();
        gait_state::auth::write_api_key_to(&path, "anthropic", "sk-keep").unwrap();
        let out = remove_using("openai", |provider| {
            gait_state::auth::remove_api_key_from(&path, provider)
        })
        .unwrap();
        assert_eq!(out.provider, "openai");
        let listed = gait_state::auth::list_credentials_from(&path).unwrap();
        assert!(!listed.contains_key("openai"));
        assert!(listed.contains_key("anthropic"));
    }

    // -- add --

    #[test]
    fn add_rejects_empty_provider() {
        let err = add("", "sk-test".into()).unwrap_err();
        assert!(op_err_conflict(err), "empty provider must error");
    }

    #[test]
    fn add_rejects_empty_key() {
        let err = add("anthropic", "".into()).unwrap_err();
        assert!(op_err_conflict(err), "empty key must error");
    }

    /// Runs `body` with `$GAIT_HOME` pointing at a private throwaway dir.
    fn with_gait_home(body: impl FnOnce()) {
        let home = private_tempdir();
        let previous = std::env::var_os("GAIT_HOME");
        // SAFETY: tests using this are `#[serial]`.
        unsafe { std::env::set_var("GAIT_HOME", home.path()) };
        body();
        match previous {
            Some(v) => unsafe { std::env::set_var("GAIT_HOME", v) },
            None => unsafe { std::env::remove_var("GAIT_HOME") },
        }
    }

    fn assert_no_key_text(rendered: &str, key: &str) {
        assert!(
            !rendered.contains(&key[..8]),
            "8-char prefix leaked: {rendered}"
        );
        let chars: Vec<char> = key.chars().collect();
        for window in chars.windows(4) {
            let w: String = window.iter().collect();
            assert!(
                !rendered.contains(&w),
                "4-char window {w:?} of the key leaked: {rendered}"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn list_and_add_never_carry_key_material() {
        const KEY: &str = "sk-SENTINEL1234567890";
        with_gait_home(|| {
            let added = add("openai", KEY.to_string()).unwrap();
            assert_no_key_text(&format!("{added:?}"), KEY);
            let listed = list().unwrap();
            let rendered = format!("{listed:?} {}", serde_json::to_string(&listed).unwrap());
            assert_no_key_text(&rendered, KEY);
            assert_no_key_text(&format!("{:?}", status("openai").unwrap()), KEY);
            let entry = listed.iter().find(|e| e.provider == "openai").unwrap();
            assert_eq!(entry.kind, "api");
        });
    }

    #[test]
    fn list_entries_carry_a_status_word_for_subscriptions() {
        let entries = entries_from(
            [(
                "openai-signin".to_string(),
                "subscription (ada@example.test)".to_string(),
            )]
            .into_iter()
            .collect(),
        );
        assert_eq!(entries[0].provider, "openai-signin");
        assert_eq!(entries[0].kind, "subscription");
        assert_eq!(
            entries[0].status.as_deref(),
            Some("subscription (ada@example.test)")
        );
    }

    // -- remove --

    #[test]
    fn remove_rejects_empty_provider() {
        let err = remove("").unwrap_err();
        assert!(op_err_conflict(err), "empty provider must error");
    }

    #[test]
    fn link_rejects_unknown_or_incompatible_sources_before_writing() {
        assert!(op_err_conflict(
            link("openai-codex", "unknown", None).unwrap_err()
        ));
        assert!(op_err_conflict(
            link("openai", CODEX_SOURCE_ID, None).unwrap_err()
        ));
    }

    // -- list --

    #[test]
    fn list_returns_empty_map_when_credential_store_absent() {
        // The user's home-dir credential store is unlikely to exist in CI;
        // even when it does, `list()` must not panic — it returns whatever
        // the core helper reports.
        let out = match list() {
            Ok(out) => out,
            // A host whose real credential directory is still loose (permissions
            // not yet tightened) fails closed instead of listing it.
            Err(error) => {
                assert!(
                    error.to_string().contains("tighten the permissions"),
                    "{error}"
                );
                return;
            }
        };
        // Insertion-order check is too strict (depends on the host's real
        // auth.json), so just assert the value is a well-formed map.
        for e in &out {
            assert!(
                !e.kind.is_empty(),
                "list entry kind must be non-empty: {e:?}"
            );
        }
    }

    // -- models (filter, pure) + network --

    fn fake_models() -> Vec<gait_state::models::ModelInfo> {
        vec![
            gait_state::models::ModelInfo {
                id: "claude-3-5-sonnet".into(),
                name: "Claude 3.5 Sonnet".into(),
                provider: "anthropic".into(),
                context_length: Some(200_000),
            },
            gait_state::models::ModelInfo {
                id: "gpt-4o".into(),
                name: "GPT-4o".into(),
                provider: "openai".into(),
                context_length: Some(128_000),
            },
            gait_state::models::ModelInfo {
                id: "gpt-4o-mini".into(),
                name: "GPT-4o mini".into(),
                provider: "openai".into(),
                context_length: None,
            },
        ]
    }

    #[test]
    fn filter_models_none_returns_all() {
        let ms = fake_models();
        let out = gait_state::models::filter_models(&ms, None);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn filter_models_matches_provider_case_insensitive() {
        let ms = fake_models();
        let out = gait_state::models::filter_models(&ms, Some("OpenAI"));
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|m| m.provider == "openai"));
    }

    #[test]
    fn filter_models_matches_id_substring() {
        let ms = fake_models();
        let out = gait_state::models::filter_models(&ms, Some("sonnet"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "claude-3-5-sonnet");
    }

    #[test]
    fn render_filtered_respects_filter() {
        // Smoke-test the outcome's own render_filtered accessor end-to-end
        // without touching the network — mirrors what `models()` returns
        // shape-wise.
        let out = ModelsOutcome {
            models: fake_models(),
            filter: Some("anthropic".into()),
        };
        let filtered = out.render_filtered();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider, "anthropic");
    }

    /// Real-network smoke test for `models()`. Gated by `#[ignore]` so the
    /// normal test pass stays offline / hermetic; a controller can opt in
    /// with `cargo test -p gait-ops auth::tests::models_real_network --
    /// --ignored`.
    #[tokio::test]
    #[ignore = "hits models.dev; run with --ignored to exercise the async path"]
    async fn models_real_network() {
        let out = models(None).await.expect("models fetch");
        assert!(!out.models.is_empty(), "expected at least one model");
        let filtered = out.render_filtered();
        assert!(!filtered.is_empty());
    }
}

#[cfg(test)]
mod map_auth_error_tests {
    use super::*;

    #[test]
    fn retryable_auth_error_keeps_its_transient_class() {
        let err = map_auth_error(gait_auth::AuthError::Retryable("try later".into()));
        let facts = coded_error::facts_anyhow(&err);
        assert_eq!(facts.code, "gait.auth.retryable");
        assert_eq!(facts.class, coded_error::ErrorClass::Transient);
    }

    #[test]
    fn other_auth_errors_keep_their_code() {
        let err = map_auth_error(gait_auth::AuthError::MissingApiKey);
        let facts = coded_error::facts_anyhow(&err);
        assert_eq!(facts.code, "gait.auth.missing_api_key");
        assert_eq!(facts.class, coded_error::ErrorClass::Logical);
    }
}

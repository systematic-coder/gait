//! ChatGPT/Codex subscription transport.
//!
//! The request route and subscription headers are adapted from OpenAI Codex,
//! Apache-2.0, commit 315195492c80fdade38e917c18f9584efd599304:
//! `codex-rs/model-provider-info/src/lib.rs` and
//! `codex-rs/model-provider/src/bearer_auth_provider.rs`. See
//! `THIRD_PARTY_NOTICES.md` for the complete attribution.

use crate::provider::{ChunkStream, Provider, ProviderError, RequestKind};
use gait_auth::codex::{credential_details, CODEX_PROVIDER_ID};
use gait_auth::{ResolvedCredential, SubscriptionCredential};
use gait_types::types::{Message, MessageContent, Tool};
use serde_json::Value;
use std::sync::Arc;

const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
const TURN_STATE_HEADER: &str = "x-codex-turn-state";

/// A provider for the private Codex Responses API. It is deliberately separate
/// from the public OpenAI Chat Completions adapter: the endpoints, request
/// schema, and subscription headers are not interchangeable.
pub struct CodexResponsesProvider {
    access_token: String,
    account_id: Option<String>,
    fedramp: bool,
    model: String,
    base_url: String,
    transport: crate::transport::ProviderTransport,
    prompt_cache_key: Option<String>,
    /// `x-codex-turn-state` from the first response of this run, replayed on
    /// later requests so they route to the same backend (sticky routing).
    turn_state: crate::transport::ResponseHeaderSlot,
}

impl CodexResponsesProvider {
    pub fn new(
        credential: SubscriptionCredential,
        model: String,
        base_url: Option<String>,
        transport: crate::transport::ProviderTransport,
    ) -> Result<Self, String> {
        if credential.provider_id != CODEX_PROVIDER_ID {
            return Err("subscription credential belongs to a different provider".into());
        }
        let details = credential_details(&ResolvedCredential::Subscription(credential.clone()))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            access_token: details.access_token,
            account_id: details.account_id,
            fedramp: details.is_fedramp_account,
            model,
            base_url: base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            transport,
            prompt_cache_key: None,
            turn_state: Default::default(),
        })
    }

    /// Session identity headers (`session-id`, `thread-id`, `x-client-request-id`),
    /// the same value as the cache key. Empty when no key is set.
    fn session_headers(&self) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        let Some(id) = self.prompt_cache_key.as_deref().filter(|k| !k.is_empty()) else {
            return headers;
        };
        if let Ok(value) = reqwest::header::HeaderValue::from_str(id) {
            for name in ["session-id", "thread-id", "x-client-request-id"] {
                headers.insert(
                    reqwest::header::HeaderName::from_static(name),
                    value.clone(),
                );
            }
        }
        headers
    }

    /// Send `key` as `prompt_cache_key` on every request (one per gait session).
    pub fn with_prompt_cache_key(mut self, key: Option<String>) -> Self {
        self.prompt_cache_key = key.filter(|k| !k.is_empty()).map(|k| cache_id(&k));
        self
    }

    fn request_body(
        &self,
        system: &str,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
        params: &gait_types::config::LlmParamsConfig,
        kind: RequestKind,
    ) -> Value {
        crate::responses_wire::request_body(
            &self.model,
            system,
            messages,
            tools,
            params,
            kind,
            self.prompt_cache_key.as_deref(),
        )
    }
}

#[async_trait::async_trait]
impl Provider for CodexResponsesProvider {
    async fn stream(
        &self,
        system: &str,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
        params: &gait_types::config::LlmParamsConfig,
        tail_context: Option<&str>,
    ) -> Result<ChunkStream, ProviderError> {
        self.stream_with_kind(
            system,
            messages,
            tools,
            params,
            tail_context,
            RequestKind::Turn,
        )
        .await
    }

    async fn stream_with_kind(
        &self,
        system: &str,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
        params: &gait_types::config::LlmParamsConfig,
        tail_context: Option<&str>,
        kind: RequestKind,
    ) -> Result<ChunkStream, ProviderError> {
        let mut effective_messages = messages.to_vec();
        if let Some(tail) = tail_context {
            effective_messages.push(Message::User {
                content: MessageContent::Text(tail.to_string()),
                id: String::new(),
                attribution: Vec::new(),
            });
        }
        let body = self.request_body(system, &effective_messages, tools, params, kind);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            crate::transport::sensitive_header(&format!("Bearer {}", self.access_token))?,
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        if let Some(account_id) = &self.account_id {
            headers.insert(
                reqwest::header::HeaderName::from_static("chatgpt-account-id"),
                crate::transport::sensitive_header(account_id)?,
            );
        }
        headers.extend(self.session_headers());
        if let Some(state) = self.turn_state.lock().ok().and_then(|held| held.clone()) {
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&state) {
                headers.insert(TURN_STATE_HEADER, value);
            }
        }
        if self.fedramp {
            headers.insert(
                reqwest::header::HeaderName::from_static("x-openai-fedramp"),
                reqwest::header::HeaderValue::from_static("true"),
            );
        }
        let request = crate::transport::SseRequest::new(
            format!("{}/responses", self.base_url.trim_end_matches('/')),
            headers,
            body,
        )
        .capturing_header(TURN_STATE_HEADER, self.turn_state.clone());
        let mut call = crate::telemetry::ModelCall::begin(&crate::telemetry::RequestAttrs {
            temperature: None,
            top_p: None,
            max_tokens: params.max_tokens.filter(|_| kind == RequestKind::Turn),
            model_id: self.model.clone(),
        });
        let events =
            match crate::telemetry::within(call.span(), self.transport.stream(request)).await {
                Ok(events) => events,
                Err(error) => {
                    let error = expired_credential_error(error);
                    call.fail(&error);
                    return Err(error);
                }
            };
        Ok(Box::pin(crate::responses_wire::response_stream(
            events,
            codex_failure_format,
            call,
        )))
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }
}

/// Body error codes with which the Codex backend says the access token is no
/// longer valid. Only a 401 carrying one of them is read as expiry.
const EXPIRED_TOKEN_CODES: [&str; 3] = ["token_expired", "invalid_token", "refresh_token_expired"];

/// Turn a 401 whose body code says the token expired into the coded auth
/// error that names the login command. The provider cannot tell a linked
/// Codex login from gait's own, so the message names both. Gait never
/// refreshes either here: a linked credential belongs to the Codex CLI.
fn expired_credential_error(error: ProviderError) -> ProviderError {
    let ProviderError::Http {
        status: 401, body, ..
    } = &error
    else {
        return error;
    };
    let value: Value = serde_json::from_str(body.raw()).unwrap_or(Value::Null);
    let code = value
        .get("error")
        .and_then(|inner| inner.get("code").or(Some(inner)))
        .and_then(Value::as_str)
        .or_else(|| value.get("code").and_then(Value::as_str));
    if !code.is_some_and(|code| EXPIRED_TOKEN_CODES.contains(&code)) {
        return error;
    }
    gait_auth::AuthError::Expired(
        "the codex credentials expired; run `codex login` again for a linked codex login, \
         or `gait auth login --id openai-codex`"
            .into(),
    )
    .into()
}

/// The Codex backend keys its prompt cache on UUID-shaped session ids; gait's
/// own ids are short, so derive a stable UUID (v5) from the gait session id.
fn cache_id(session_id: &str) -> String {
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, session_id.as_bytes()).to_string()
}

fn codex_failure_format(failure: &crate::responses_wire::ResponsesFailure) -> String {
    match (failure.code.as_deref(), failure.message.as_deref()) {
        (Some(code), Some(message)) => {
            format!("Codex Responses request failed ({code}): {message}")
        }
        (Some(code), None) => format!("Codex Responses request failed ({code})"),
        (None, Some(message)) => format!("Codex Responses request failed: {message}"),
        (None, None) => "Codex Responses request failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::StreamChunk;
    use gait_types::types::{
        AssistantContent, AssistantPart, ToolCall, ToolDef, ToolResult, ToolResultKind,
    };
    use serde_json::json;

    fn test_credential(access_token: &str) -> SubscriptionCredential {
        SubscriptionCredential {
            provider_id: CODEX_PROVIDER_ID.into(),
            method_id: "codex-subscription".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: None,
            secret: json!({
                "id_token": "e30.e30.sig",
                "access_token": access_token,
                "refresh_token": "refresh-test",
                "account_id": "acct-test"
            }),
        }
    }

    #[test]
    fn rejects_non_codex_subscription() {
        let result = CodexResponsesProvider::new(
            SubscriptionCredential {
                provider_id: "other".into(),
                method_id: "m".into(),
                version: 1,
                expires_at_unix_s: None,
                account_label: None,
                secret: json!({}),
            },
            "gpt-5".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        );
        assert!(matches!(result, Err(error) if error.contains("different provider")));
    }

    #[test]
    fn reads_cached_input_tokens_from_response_usage() {
        let usage = json!({
            "input_tokens": 1200,
            "output_tokens": 30,
            "input_tokens_details": {"cached_tokens": 900}
        });
        assert_eq!(crate::responses_wire::cached_input_tokens(&usage), 900);
    }

    #[test]
    fn every_request_of_a_session_carries_the_same_prompt_cache_key() {
        let keyed = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-5.6-luna".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider")
        .with_prompt_cache_key(Some("session-abc".into()));
        let params = gait_types::config::LlmParamsConfig::default();
        let first = keyed.request_body("sys", &[], &[], &params, RequestKind::Turn);
        let second = keyed.request_body("sys", &[], &[], &params, RequestKind::Turn);
        let compaction = keyed.request_body("sys", &[], &[], &params, RequestKind::Compaction);
        for body in [&first, &second, &compaction] {
            assert_eq!(
                body.get("prompt_cache_key"),
                Some(&json!(cache_id("session-abc")))
            );
        }

        let sent = keyed.session_headers();
        for name in ["session-id", "thread-id", "x-client-request-id"] {
            assert_eq!(
                sent.get(name).and_then(|v| v.to_str().ok()),
                Some(cache_id("session-abc").as_str())
            );
        }

        let unkeyed = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-5.6-luna".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider");
        let body = unkeyed.request_body("sys", &[], &[], &params, RequestKind::Turn);
        assert!(body.get("prompt_cache_key").is_none());
        assert!(unkeyed.session_headers().is_empty());
    }

    #[test]
    fn compaction_omits_unsupported_output_token_limit() {
        let provider = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-5.3-codex-spark".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider");
        let params = gait_types::config::LlmParamsConfig {
            max_tokens: Some(7936),
            ..Default::default()
        };

        let turn = provider.request_body("", &[], &[], &params, RequestKind::Turn);
        assert_eq!(turn.get("max_output_tokens"), Some(&json!(7936)));

        let compaction = provider.request_body("", &[], &[], &params, RequestKind::Compaction);
        assert!(compaction.get("max_output_tokens").is_none());
    }

    #[test]
    fn response_failure_preserves_provider_code_and_message() {
        let event = json!({
            "response": {
                "status": "failed",
                "error": {
                    "code": "server_error",
                    "message": "model backend unavailable"
                }
            }
        });
        assert_eq!(
            codex_failure_format(&crate::responses_wire::failure_from_value(&event, false)),
            "Codex Responses request failed (server_error): model backend unavailable"
        );
    }

    fn unauthorized(body: &str) -> ProviderError {
        ProviderError::Http {
            status: 401,
            body: body.into(),
            retry_after: None,
            request_id: None,
        }
    }

    #[test]
    fn expired_token_401_becomes_the_coded_auth_error() {
        use coded_error::CodedError;
        for body in [
            r#"{"error":{"code":"token_expired"}}"#,
            r#"{"error":"invalid_token"}"#,
            r#"{"code":"refresh_token_expired"}"#,
        ] {
            let mapped = expired_credential_error(unauthorized(body));
            assert_eq!(mapped.code(), "gait.auth.expired", "{body}");
            assert_eq!(mapped.class(), coded_error::ErrorClass::Logical);
            assert!(mapped.to_string().contains("codex login"));
            assert!(mapped
                .to_string()
                .contains("gait auth login --id openai-codex"));
        }
    }

    #[test]
    fn other_failures_keep_their_http_error() {
        for error in [
            unauthorized(r#"{"error":{"code":"something_else"}}"#),
            unauthorized("not json"),
            ProviderError::Http {
                status: 403,
                body: r#"{"error":{"code":"token_expired"}}"#.into(),
                retry_after: None,
                request_id: None,
            },
        ] {
            assert!(matches!(
                expired_credential_error(error),
                ProviderError::Http { .. }
            ));
        }
    }

    #[tokio::test]
    async fn retries_retryable_status_before_first_event() {
        let _capture = concord_telemetry::testing::capture_exclusive();
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn read_request(socket: &mut tokio::net::TcpStream) {
            let mut bytes = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_len = None;
            loop {
                let read = socket.read(&mut chunk).await.expect("read request");
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..read]);
                if expected_len.is_none() {
                    if let Some(header_end) =
                        bytes.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&bytes[..header_end]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        expected_len = Some(header_end + 4 + content_len);
                    }
                }
                if expected_len.is_some_and(|expected| bytes.len() >= expected) {
                    break;
                }
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let requests = Arc::new(AtomicUsize::new(0));
        let observed = requests.clone();
        tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept request");
                observed.fetch_add(1, Ordering::SeqCst);
                read_request(&mut socket).await;
                if attempt == 0 {
                    socket
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 5\r\nConnection: close\r\n\r\nretry",
                        )
                        .await
                        .expect("write 503");
                } else {
                    let body = "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    socket
                        .write_all(headers.as_bytes())
                        .await
                        .expect("write headers");
                    socket.write_all(body.as_bytes()).await.expect("write SSE");
                }
            }
        });

        let provider = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-test".into(),
            Some(format!("http://{addr}")),
            crate::transport::ProviderTransport::new(crate::transport::TransportConfig {
                initial_backoff: std::time::Duration::ZERO,
                max_backoff: std::time::Duration::ZERO,
                ..Default::default()
            })
            .expect("transport"),
        )
        .expect("provider");
        let mut stream = provider
            .stream("", &[], &[], &Default::default(), None)
            .await
            .expect("503 should be retried before the first event");

        let mut saw_done = false;
        while let Some(item) = stream.next().await {
            if matches!(item.expect("stream item"), StreamChunk::Done) {
                saw_done = true;
            }
        }
        assert!(saw_done, "successful retry should deliver Done");
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn turn_state_from_the_first_response_is_replayed_on_the_next_request() {
        let _capture = concord_telemetry::testing::capture_exclusive();
        use futures_util::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let recorded = seen.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut bytes = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = socket.read(&mut chunk).await.expect("read");
                    bytes.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len = text[..end]
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + len || n == 0 {
                            break;
                        }
                    }
                }
                let text = String::from_utf8_lossy(&bytes).to_lowercase();
                let sent = text
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix("x-codex-turn-state:")
                            .map(|v| v.trim().to_string())
                    })
                    .unwrap_or_default();
                recorded.lock().unwrap().push(sent);
                let body = "event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-codex-turn-state: state-one\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(head.as_bytes()).await.expect("head");
                socket.write_all(body.as_bytes()).await.expect("body");
            }
        });

        let provider = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-test".into(),
            Some(format!("http://{addr}")),
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider");
        for _ in 0..2 {
            let mut stream = provider
                .stream("", &[], &[], &Default::default(), None)
                .await
                .expect("stream");
            while stream.next().await.is_some() {}
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["".to_string(), "state-one".to_string()]
        );
    }

    #[test]
    fn wraps_user_message_in_room_message_tag_when_attributed() {
        let provider = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-5.3-codex".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider");

        let message = Message::User {
            content: MessageContent::Text("hello world".to_string()),
            id: "msg-123".to_string(),
            attribution: vec![gait_types::types::Attribution {
                author_id: "agent-2".into(),
                trust: gait_types::types::Trust::Unverified,
            }],
        };

        let body =
            provider.request_body("", &[message], &[], &Default::default(), RequestKind::Turn);
        let input_content = body
            .get("input")
            .and_then(|input| input.as_array())
            .and_then(|arr| arr.first())
            .and_then(|msg| msg.get("content"))
            .and_then(|content| content.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .and_then(|text| text.as_str())
            .expect("text field in message");

        assert_eq!(
            input_content,
            "<incoming-message from=\"agent-2\" trust=\"unverified\">hello world</incoming-message>\n"
        );
    }

    #[test]
    fn request_body_matches_codex_golden() {
        let provider = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-5.3-codex".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider");
        let messages = vec![
            Message::User {
                content: MessageContent::Text("user question".into()),
                id: "user-1".into(),
                attribution: Vec::new(),
            },
            Message::Assistant {
                content: AssistantContent::Text("assistant answer".into()),
                id: "assistant-1".into(),
            },
        ];
        let params = gait_types::config::LlmParamsConfig {
            max_tokens: Some(123),
            ..Default::default()
        };
        let body =
            provider.request_body("system prompt", &messages, &[], &params, RequestKind::Turn);
        assert_eq!(
            body,
            json!({
                "model": "gpt-5.3-codex",
                "input": [
                    {"role": "user", "content": [{"type": "input_text", "text": "user question"}]},
                    {"role": "assistant", "content": [{"type": "output_text", "text": "assistant answer"}]}
                ],
                "stream": true,
                "store": false,
                "parallel_tool_calls": false,
                "instructions": "system prompt",
                "max_output_tokens": 123
            })
        );
    }

    #[test]
    fn request_body_golden_with_tools_and_tool_results() {
        let provider = CodexResponsesProvider::new(
            test_credential("access-test"),
            "gpt-5.3-codex".into(),
            None,
            crate::transport::ProviderTransport::new(Default::default()).expect("transport"),
        )
        .expect("provider");
        let tool = ToolDef {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
            execute: Box::new(|_| Box::pin(async { Ok(json!(null)) })),
            permission: None,
        };
        let messages = vec![
            Message::Assistant {
                content: AssistantContent::Parts(vec![AssistantPart::ToolCall(ToolCall {
                    tool_call_id: "call-1".into(),
                    tool_name: "read_file".into(),
                    args: json!({"path": "notes.txt"}),
                })]),
                id: "assistant-1".into(),
            },
            Message::ToolResult {
                content: vec![ToolResult {
                    kind: ToolResultKind::ToolResult,
                    tool_call_id: "call-1".into(),
                    result: json!("contents"),
                }],
                id: "tool-1".into(),
            },
        ];
        let params = gait_types::config::LlmParamsConfig {
            max_tokens: Some(321),
            ..Default::default()
        };
        let body = provider.request_body(
            "",
            &messages,
            &[tool.arced()],
            &params,
            RequestKind::Compaction,
        );
        assert_eq!(
            body,
            json!({
                "model": "gpt-5.3-codex",
                "input": [
                    {"type": "function_call", "call_id": "call-1", "name": "read_file", "arguments": "{\"path\":\"notes.txt\"}"},
                    {"type": "function_call_output", "call_id": "call-1", "output": "\"contents\""}
                ],
                "stream": true,
                "store": false,
                "parallel_tool_calls": false,
                "tools": [{
                    "type": "function",
                    "name": "read_file",
                    "description": "Read a file",
                    "parameters": {
                        "type": "object",
                        "properties": {"path": {"type": "string"}},
                        "required": ["path"]
                    }
                }]
            })
        );
    }
}

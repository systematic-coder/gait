//! The chat request an OpenAI-wire provider other than `openai` itself (a
//! user provider pointing at a local fake server) sends carries the
//! `llm_params.openai` fields and the universal ones, and omits them when
//! unset.
use gait_provider::factory::load_provider_with_credential_and_params;
use gait_provider::providers::install_user_providers;
use gait_types::config::ProviderConfig;
use gait_types::config::{LlmParamsConfig, OpenAILlmParamsConfig};
use gait_types::types::{Message, MessageContent, Rec, Tool, ToolDef, ToolError, ToolPermission};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves one request, returns the request head (lowercased) and the POST body.
async fn capture_one_request(listener: TcpListener) -> (String, String) {
    let (mut sock, _) = listener.accept().await.unwrap();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let body_start = loop {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the headers ended");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..body_start]).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map(|v| v.trim().parse().unwrap())
        .expect("content-length");
    while buf.len() < body_start + len {
        let n = sock.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before the body ended");
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8(buf[body_start..body_start + len].to_vec()).unwrap();
    let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{sse}",
        sse.len()
    );
    let _ = sock.write_all(resp.as_bytes()).await;
    (head, body)
}

async fn request(params: LlmParamsConfig) -> (String, serde_json::Value) {
    request_with_tools(params, &[]).await
}

async fn request_with_tools(
    params: LlmParamsConfig,
    tools: &[Arc<dyn Tool>],
) -> (String, serde_json::Value) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let fake = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let id = format!("fake-{fake}");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    install_user_providers(&[ProviderConfig {
        id: id.clone(),
        base_url: format!("http://{addr}/v1"),
        key_env: None,
        requires_key: Some(false),
    }])
    .expect("fake provider installs");
    let server = tokio::spawn(capture_one_request(listener));
    let provider =
        load_provider_with_credential_and_params(&format!("{id}/some-model"), None, &params)
            .expect("fake provider loads without a key");
    let msgs = vec![Message::User {
        content: MessageContent::Text("hello".into()),
        id: "m1".into(),
        attribution: Vec::new(),
    }];
    let _ = provider.stream("sys", &msgs, tools, &params, None).await;
    let (head, body) = tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .expect("fake server got a request")
        .unwrap();
    (head, serde_json::from_str(&body).unwrap())
}

async fn request_body(params: LlmParamsConfig) -> serde_json::Value {
    request(params).await.1
}

#[tokio::test]
async fn a_chat_request_carries_openai_params_and_omits_them_when_unset() {
    let set = LlmParamsConfig {
        max_tokens: Some(512),
        temperature: Some(0.5),
        openai: Some(OpenAILlmParamsConfig {
            reasoning_effort: Some("low".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (head, body) = request(set).await;
    // Every provider request names the client (OpenCode Go asks for this).
    let expected = format!("user-agent: gait/{}", env!("CARGO_PKG_VERSION"));
    assert!(head.lines().any(|l| l == expected), "head: {head}");
    assert_eq!(body["reasoning_effort"], "low", "body: {body}");
    assert_eq!(body["max_completion_tokens"], 512, "body: {body}");
    assert_eq!(body["temperature"].as_f64().unwrap(), 0.5, "body: {body}");

    let body = request_body(LlmParamsConfig::default()).await;
    for key in ["reasoning_effort", "max_completion_tokens", "temperature"] {
        assert!(body.get(key).is_none(), "{key} must be absent: {body}");
    }
}

/// A tool whose schema is checked by its owner, so it is never sent strict.
struct OptedOut(ToolDef);

#[async_trait::async_trait]
impl Tool for OptedOut {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn description(&self) -> &str {
        self.0.description()
    }
    fn parameters(&self) -> &Value {
        self.0.parameters()
    }
    fn allows_strict_schema(&self) -> bool {
        false
    }
    async fn execute(&self, args: Value, rec: &dyn Rec) -> Result<Value, ToolError> {
        self.0.execute(args, rec).await
    }
    fn permission(&self, args: &Value) -> ToolPermission {
        self.0.permission(args)
    }
}

/// An open object: strict rewriting would close it (`additionalProperties`).
fn open_tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "Open schema.".into(),
        parameters: json!({"type": "object", "properties": {"word": {"type": "string"}}}),
        execute: Box::new(|_| Box::pin(async { Ok(json!({})) })),
        permission: None,
    }
}

#[tokio::test]
async fn a_tool_that_opts_out_is_sent_without_strict_and_with_its_own_schema() {
    let params = LlmParamsConfig {
        openai: Some(OpenAILlmParamsConfig {
            strict_tools: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(OptedOut(open_tool("opted_out"))),
        Arc::new(open_tool("control")),
    ];
    let body = request_with_tools(params, &tools).await.1;
    let opted_out = &body["tools"][0]["function"];
    assert!(opted_out.get("strict").is_none(), "opted out: {opted_out}");
    assert_eq!(
        opted_out["parameters"],
        open_tool("x").parameters,
        "schema unchanged"
    );
    // The control proves strict is on for the same request, so the absence above means the opt-out.
    let control = &body["tools"][1]["function"];
    assert_eq!(control["strict"], true, "control: {control}");
}

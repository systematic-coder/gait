//! Which fields the Anthropic Messages request body carries for each model id.
//! Each case calls `stream` against a local fake server and reads the JSON the
//! server received.

use crate::sse_transport_conformance::{patient_config, Script, ScriptedServer};
use futures_util::StreamExt;
use gait_provider::anthropic::AnthropicProvider;
use gait_provider::provider::Provider;
use gait_provider::transport::ProviderTransport;
use gait_types::config::{AnthropicLlmParamsConfig, AnthropicThinkingConfig, LlmParamsConfig};
use gait_types::types::{Message, MessageContent, Rec, Tool, ToolDef, ToolError, ToolPermission};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const TOOL_NAME: &str = "lookup";

fn lookup_tool() -> Arc<dyn Tool> {
    Arc::new(ToolDef {
        name: TOOL_NAME.into(),
        description: "Look up a word.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"word": {"type": "string"}},
            "required": ["word"],
            "additionalProperties": false
        }),
        execute: Box::new(|_| Box::pin(async { Ok(json!({})) })),
        permission: None,
    })
}

/// The request body the server receives for one `stream` call with one tool.
async fn sent_body(model: &str, params: &LlmParamsConfig) -> Value {
    sent_body_with(model, params, &[lookup_tool()]).await
}

async fn sent_body_with(model: &str, params: &LlmParamsConfig, tools: &[Arc<dyn Tool>]) -> Value {
    let server = ScriptedServer::start(vec![Script::Sse {
        body: "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".into(),
        hold_open: Duration::ZERO,
    }])
    .await;
    let provider = AnthropicProvider::new(
        "fake-key".into(),
        model.into(),
        Some(server.base_url.clone()),
        true,
        ProviderTransport::new(patient_config()).expect("transport"),
    );
    let messages = [Message::User {
        content: MessageContent::Text("look up a word".into()),
        id: "u1".into(),
        attribution: Vec::new(),
    }];
    let mut stream = provider
        .stream("system prompt", &messages, tools, params, None)
        .await
        .expect("fake server accepts the request");
    while let Some(chunk) = stream.next().await {
        chunk.expect("fake stream chunk");
    }

    let requests = server.captured_requests();
    assert_eq!(requests.len(), 1, "one request per stream call");
    let (_, body) = requests[0]
        .split_once("\r\n\r\n")
        .expect("request has a header end");
    let body: Value = serde_json::from_str(body).expect("request body is JSON");
    assert_eq!(body["model"], model);
    assert_eq!(
        body["tools"][0]["name"],
        tools[0].name(),
        "the tool was sent"
    );
    body
}

fn anthropic_params(anthropic: AnthropicLlmParamsConfig) -> LlmParamsConfig {
    LlmParamsConfig {
        anthropic: Some(anthropic),
        ..Default::default()
    }
}

fn thinking_params(kind: Option<&str>, budget_tokens: Option<u32>) -> LlmParamsConfig {
    anthropic_params(AnthropicLlmParamsConfig {
        thinking: Some(AnthropicThinkingConfig {
            kind: kind.map(str::to_string),
            budget_tokens,
            display: None,
        }),
        ..Default::default()
    })
}

fn assert_none_wrong(wrong: Vec<String>) {
    assert!(
        wrong.is_empty(),
        "wrong request bodies:\n{}",
        wrong.join("\n")
    );
}

#[tokio::test]
async fn models_that_reject_forced_tool_use_get_no_tool_choice() {
    let mut wrong = Vec::new();
    for model in [
        "claude-sonnet-5-5",
        "claude-sonnet-5",
        "claude-opus-5-5",
        "claude-fable-5-2",
        "claude-fable-5-1",
        "claude-mythos-5-2",
    ] {
        let body = sent_body(model, &LlmParamsConfig::default()).await;
        if let Some(tool_choice) = body.get("tool_choice") {
            wrong.push(format!("{model}: tool_choice = {tool_choice}"));
        }
    }
    assert_none_wrong(wrong);
}

#[tokio::test]
async fn models_that_accept_forced_tool_use_still_get_tool_choice_any() {
    for model in ["claude-haiku-5-5", "claude-sonnet-4-5"] {
        let body = sent_body(model, &LlmParamsConfig::default()).await;
        assert_eq!(body["tool_choice"], json!({"type": "any"}), "{model}");
    }
}

#[tokio::test]
async fn configured_sampling_params_and_thinking_budget_are_not_sent_to_5_models() {
    let params = LlmParamsConfig {
        temperature: Some(0.5),
        top_p: Some(0.5),
        ..anthropic_params(AnthropicLlmParamsConfig {
            top_k: Some(5),
            thinking: Some(AnthropicThinkingConfig {
                kind: None,
                budget_tokens: Some(2048),
                display: None,
            }),
            ..Default::default()
        })
    };
    let mut wrong = Vec::new();
    for model in ["claude-sonnet-5-5", "claude-sonnet-5", "claude-opus-5-5"] {
        let body = sent_body(model, &params).await;
        for field in [
            "/temperature",
            "/top_p",
            "/top_k",
            "/thinking/budget_tokens",
        ] {
            if let Some(value) = body.pointer(field) {
                wrong.push(format!("{model}: {field} = {value}"));
            }
        }
    }
    assert_none_wrong(wrong);
}

#[tokio::test]
async fn disabled_or_enabled_thinking_is_not_sent_to_5_5_models() {
    let mut wrong = Vec::new();
    for model in ["claude-sonnet-5-5", "claude-opus-5-5"] {
        for (kind, budget_tokens) in [("disabled", None), ("enabled", Some(2048))] {
            let body = sent_body(model, &thinking_params(Some(kind), budget_tokens)).await;
            if let Some(thinking) = body.get("thinking") {
                wrong.push(format!("{model} configured {kind}: thinking = {thinking}"));
            }
        }
    }
    assert_none_wrong(wrong);
}

#[tokio::test]
async fn adaptive_or_unset_thinking_is_sent_without_budget_to_5_5_models() {
    let mut wrong = Vec::new();
    for model in ["claude-sonnet-5-5", "claude-opus-5-5"] {
        for kind in [Some("adaptive"), None] {
            let body = sent_body(model, &thinking_params(kind, Some(2048))).await;
            if body.get("thinking") != Some(&json!({"type": "adaptive"})) {
                wrong.push(format!(
                    "{model} configured {kind:?}: thinking = {:?}",
                    body.get("thinking")
                ));
            }
        }
    }
    assert_none_wrong(wrong);
}

#[tokio::test]
async fn sonnet_5_still_sends_disabled_thinking() {
    let body = sent_body("claude-sonnet-5", &thinking_params(Some("disabled"), None)).await;
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
}

#[tokio::test]
async fn sonnet_4_5_still_sends_temperature() {
    let params = LlmParamsConfig {
        temperature: Some(0.5),
        ..Default::default()
    };
    let body = sent_body("claude-sonnet-4-5", &params).await;
    assert_eq!(body["temperature"], json!(0.5));
}

#[tokio::test]
async fn sonnet_5_5_still_sends_configured_effort() {
    let params = anthropic_params(AnthropicLlmParamsConfig {
        effort: Some("low".into()),
        ..Default::default()
    });
    let body = sent_body("claude-sonnet-5-5", &params).await;
    assert_eq!(body["output_config"], json!({"effort": "low"}));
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

/// A closed object, which Anthropic strict accepts: with the opt-out check
/// removed this tool would be sent `strict:true`, so the test can fail.
fn closed_tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "Closed schema.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"word": {"type": "string"}},
            "required": ["word"],
            "additionalProperties": false
        }),
        execute: Box::new(|_| Box::pin(async { Ok(json!({})) })),
        permission: None,
    }
}

#[tokio::test]
async fn a_tool_that_opts_out_is_sent_without_strict_and_with_its_own_schema() {
    let params = anthropic_params(AnthropicLlmParamsConfig {
        strict_tools: Some(true),
        ..Default::default()
    });
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(OptedOut(closed_tool("opted_out"))),
        Arc::new(closed_tool("control")),
    ];
    let body = sent_body_with("claude-sonnet-4-5", &params, &tools).await;
    let opted_out = &body["tools"][0];
    assert!(opted_out.get("strict").is_none(), "opted out: {opted_out}");
    assert_eq!(
        opted_out["input_schema"],
        closed_tool("x").parameters,
        "schema unchanged"
    );
    // The control proves strict is on for the same request, so the absence above means the opt-out.
    let control = &body["tools"][1];
    assert_eq!(control["strict"], true, "control: {control}");
}

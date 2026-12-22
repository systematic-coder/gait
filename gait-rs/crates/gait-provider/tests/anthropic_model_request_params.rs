//! The Anthropic Messages request body carries what the profile declares, and
//! the model id changes none of it.
//! Each case calls `stream` against a local fake server and reads the JSON the
//! server received.

use crate::sse_transport_conformance::{patient_config, Script, ScriptedServer};
use futures_util::StreamExt;
use gait_provider::anthropic::AnthropicProvider;
use gait_provider::provider::Provider;
use gait_provider::transport::ProviderTransport;
use gait_types::config::{
    AnthropicLlmParamsConfig, AnthropicThinkingConfig, AnthropicToolChoice, LlmParamsConfig,
};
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

const MODEL_IDS: [&str; 9] = [
    "claude-sonnet-5-5",
    "claude-sonnet-5-6",
    "claude-opus-5-6",
    "claude-sonnet-5",
    "claude-fable-5-2",
    "claude-mythos-5-2",
    "claude-haiku-5-5",
    "claude-sonnet-4-5",
    "claude-opus-4-7",
];

/// The body with the model id removed, so bodies for different ids compare.
fn without_model(mut body: Value) -> Value {
    body.as_object_mut().expect("object body").remove("model");
    body
}

#[tokio::test]
async fn the_model_id_never_changes_what_is_sent() {
    let params = LlmParamsConfig {
        temperature: Some(0.5),
        top_p: Some(0.75),
        ..anthropic_params(AnthropicLlmParamsConfig {
            top_k: Some(5),
            effort: Some("low".into()),
            thinking: Some(AnthropicThinkingConfig {
                kind: Some("disabled".into()),
                budget_tokens: Some(2048),
                display: None,
            }),
            ..Default::default()
        })
    };
    let first = without_model(sent_body(MODEL_IDS[0], &params).await);
    for model in &MODEL_IDS[1..] {
        let body = without_model(sent_body(model, &params).await);
        assert_eq!(body, first, "{model} differs from {}", MODEL_IDS[0]);
    }
}

#[tokio::test]
async fn declared_sampling_and_thinking_are_sent_as_declared() {
    let params = LlmParamsConfig {
        temperature: Some(0.5),
        top_p: Some(0.75),
        ..anthropic_params(AnthropicLlmParamsConfig {
            top_k: Some(5),
            thinking: Some(AnthropicThinkingConfig {
                kind: Some("enabled".into()),
                budget_tokens: Some(2048),
                display: None,
            }),
            ..Default::default()
        })
    };
    let body = sent_body("claude-sonnet-5-6", &params).await;
    assert_eq!(body["temperature"], json!(0.5));
    assert_eq!(body["top_p"], json!(0.75));
    assert_eq!(body["top_k"], json!(5));
    assert_eq!(
        body["thinking"],
        json!({"type": "enabled", "budget_tokens": 2048})
    );
}

#[tokio::test]
async fn undeclared_params_are_not_sent_and_thinking_defaults_to_adaptive() {
    let body = sent_body("claude-opus-5-6", &LlmParamsConfig::default()).await;
    for field in ["temperature", "top_p", "top_k", "thinking", "output_config"] {
        assert!(body.get(field).is_none(), "{field} = {:?}", body.get(field));
    }
    let body = sent_body("claude-opus-5-6", &thinking_params(None, None)).await;
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
}

#[tokio::test]
async fn tool_choice_is_any_unless_the_profile_declares_auto() {
    for model in MODEL_IDS {
        let body = sent_body(model, &LlmParamsConfig::default()).await;
        assert_eq!(body["tool_choice"], json!({"type": "any"}), "{model}");
        let auto = anthropic_params(AnthropicLlmParamsConfig {
            tool_choice: Some(AnthropicToolChoice::Auto),
            ..Default::default()
        });
        let body = sent_body(model, &auto).await;
        assert!(body.get("tool_choice").is_none(), "{model}: {body}");
        let any = anthropic_params(AnthropicLlmParamsConfig {
            tool_choice: Some(AnthropicToolChoice::Any),
            ..Default::default()
        });
        let body = sent_body(model, &any).await;
        assert_eq!(body["tool_choice"], json!({"type": "any"}), "{model}");
    }
}

#[tokio::test]
async fn enabled_thinking_sends_no_tool_choice() {
    let body = sent_body(
        "claude-sonnet-4-5",
        &thinking_params(Some("enabled"), Some(2048)),
    )
    .await;
    assert!(body.get("tool_choice").is_none());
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

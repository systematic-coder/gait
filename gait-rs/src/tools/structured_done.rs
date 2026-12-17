use crate::types::{ExecutionSignal, Tool, ToolPermission};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// The canonical name of the turn-completion tool. Referenced by the harness
/// prompt template so the two never drift.
pub const DONE_TOOL_NAME: &str = "structured_done";

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
struct OutputParams {
    /// What the user reads. Markdown OK, multi-paragraph OK. Required, non-empty.
    #[schemars(length(min = 1))]
    message: String,
    /// Structured JSON result — readable by workflow nodes ($node.output.field) or parent agents
    result: Option<Value>,
}

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
struct OutputParamsWithResult {
    /// What the user reads. Markdown OK, multi-paragraph OK. Required, non-empty.
    #[schemars(length(min = 1))]
    message: String,
    /// Structured JSON result that MUST conform to the caller-declared schema.
    result: Value,
}

/// The tool's parameters with `result` typed as the caller's schema, so a model
/// is told the type it must send. With `result` untyped, some models (DeepSeek)
/// send an object as a JSON-encoded string, and the retry repeats the string.
/// `$schema`, `$id` and `title` describe the schema document, not the property,
/// so they are dropped; `$defs`/`definitions` move to the root so `#/$defs/..`
/// references in the nested schema still resolve.
fn parameters_with_result_schema(schema: &Value) -> Value {
    let mut parameters = crate::tools::make_schema::<OutputParamsWithResult>();
    let mut result = schema.clone();
    let mut defs = serde_json::Map::new();
    if let Some(object) = result.as_object_mut() {
        for key in ["$schema", "$id", "title"] {
            object.remove(key);
        }
        for key in ["$defs", "definitions"] {
            if let Some(found) = object.remove(key) {
                defs.insert(key.to_string(), found);
            }
        }
    }
    if let Some(root) = parameters.as_object_mut() {
        root.extend(defs);
        if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
            properties.insert("result".to_string(), result);
        }
    }
    parameters
}

pub struct StructuredDoneTool {
    parameters: Value,
    result_schema: Option<Value>,
}

impl Default for StructuredDoneTool {
    fn default() -> Self {
        Self::new()
    }
}

impl StructuredDoneTool {
    pub fn new() -> Self {
        let parameters = crate::tools::make_schema::<OutputParams>();
        Self {
            parameters,
            result_schema: None,
        }
    }

    pub fn with_schema(schema: Value) -> Self {
        let parameters = parameters_with_result_schema(&schema);
        Self {
            parameters,
            result_schema: Some(schema),
        }
    }
}

#[async_trait::async_trait]
impl Tool for StructuredDoneTool {
    fn name(&self) -> &str {
        "structured_done"
    }
    fn description(&self) -> &str {
        if self.result_schema.is_some() {
            "Return structured output. The result must match the caller's <result-schema>; invalid results are returned for retry."
        } else {
            "Return structured output when a workflow or parent agent needs specific fields. For plain-text completion, respond normally."
        }
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }

    /// With a caller schema, `result` is that schema as written: gait validates it
    /// itself, so a provider must not close or loosen it.
    fn allows_strict_schema(&self) -> bool {
        self.result_schema.is_none()
    }

    fn permission(&self, _args: &serde_json::Value) -> ToolPermission {
        ToolPermission::Passthrough
    }
    fn execution_signal(&self) -> ExecutionSignal {
        ExecutionSignal::FinishTurn
    }

    async fn execute(
        &self,
        _args: Value,
        _rec: &dyn crate::types::Rec,
    ) -> Result<Value, crate::tools::ToolError> {
        Ok(Value::String("recorded".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn execute_returns_recorded() {
        let tool = StructuredDoneTool::new();
        let result = tool
            .execute(
                serde_json::json!({
                    "message": "added health endpoint"
                }),
                &crate::Recorder::detached(),
            )
            .await
            .unwrap();
        assert_eq!(result, Value::String("recorded".into()));
    }

    #[tokio::test]
    async fn execute_with_result_still_returns_recorded() {
        let tool = StructuredDoneTool::new();
        let result = tool
            .execute(
                serde_json::json!({
                    "message": "done",
                    "result": { "files_changed": ["a.rs"] }
                }),
                &crate::Recorder::detached(),
            )
            .await
            .unwrap();
        assert_eq!(result, Value::String("recorded".into()));
    }

    #[test]
    fn name_is_structured_done() {
        let tool = StructuredDoneTool::new();
        assert_eq!(tool.name(), "structured_done");
    }

    #[test]
    fn parameters_schema_has_summary_field() {
        let tool = StructuredDoneTool::new();
        let schema = tool.parameters();
        let props = schema["properties"].as_object().unwrap();
        assert!(
            props.contains_key("message"),
            "schema missing summary field"
        );
    }

    #[test]
    fn output_permission_is_passthrough() {
        let tool = StructuredDoneTool::new();
        assert_eq!(
            tool.permission(&serde_json::json!({})),
            crate::types::ToolPermission::Passthrough
        );
    }

    #[test]
    fn output_execution_signal_finishes_turn() {
        let tool = StructuredDoneTool::new();
        assert_eq!(
            tool.execution_signal(),
            crate::types::ExecutionSignal::FinishTurn
        );
    }

    #[test]
    fn message_schema_requires_non_empty() {
        let tool = StructuredDoneTool::new();
        let schema = tool.parameters();
        let msg = &schema["properties"]["message"];
        assert_eq!(
            msg["minLength"].as_u64(),
            Some(1),
            "message field must have minLength:1 in schema, got: {schema}"
        );
    }

    #[test]
    fn result_is_typed_as_the_callers_schema() {
        let caller = serde_json::json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "title": "findings",
            "type": "object",
            "properties": { "clean": { "type": "boolean" } },
            "required": ["clean"]
        });
        let tool = StructuredDoneTool::with_schema(caller);
        let result = &tool.parameters()["properties"]["result"];
        assert_eq!(result["type"], "object");
        assert_eq!(result["properties"]["clean"]["type"], "boolean");
        assert!(result.get("$schema").is_none() && result.get("title").is_none());
        assert_eq!(tool.parameters()["required"], serde_json::json!(["message", "result"]));
    }

    #[test]
    fn caller_definitions_move_to_the_root_so_references_resolve() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": { "item": { "$ref": "#/$defs/item" } },
            "$defs": { "item": { "type": "string" } }
        });
        let tool = StructuredDoneTool::with_schema(caller);
        let parameters = tool.parameters();
        assert_eq!(parameters["$defs"]["item"]["type"], "string");
        assert!(parameters["properties"]["result"].get("$defs").is_none());
        assert_eq!(
            parameters["properties"]["result"]["properties"]["item"]["$ref"],
            "#/$defs/item"
        );
    }

    #[test]
    fn without_a_caller_schema_result_stays_untyped() {
        let tool = StructuredDoneTool::new();
        assert!(tool.parameters()["properties"]["result"].get("type").is_none());
    }

    #[test]
    fn a_caller_schema_is_never_rewritten_for_strict_tool_calls() {
        let open_object = serde_json::json!({ "type": "object" });
        assert!(!StructuredDoneTool::with_schema(open_object).allows_strict_schema());
        assert!(StructuredDoneTool::new().allows_strict_schema());
    }
}

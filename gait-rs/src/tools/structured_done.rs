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
fn parameters_with_result_schema(schema: &Value) -> anyhow::Result<Value> {
    nest_result_schema(
        crate::tools::make_schema::<OutputParamsWithResult>(),
        schema,
    )
}

/// Nest `schema` as `properties.result` of `parameters`. `$schema`, `$id` and
/// `title` describe the schema document, not the property, so they are dropped;
/// `$defs`/`definitions` move to the root so `#/$defs/..` references still
/// resolve. A reference to the schema's own root (`#`, `#/properties/..`) would
/// now resolve against the tool's parameters, and a definitions key the tool
/// already has would be overwritten, so both are refused.
fn nest_result_schema(mut parameters: Value, schema: &Value) -> anyhow::Result<Value> {
    if let Some(reference) = root_reference(schema) {
        anyhow::bail!(
            "the result schema has the reference \"{reference}\", which points into the schema itself; \
             structured_done nests the schema under `result`, so only `#/$defs/..` and \
             `#/definitions/..` references are supported"
        );
    }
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
        if let Some(key) = defs.keys().find(|key| root.contains_key(*key)) {
            anyhow::bail!(
                "the result schema has `{key}`, which structured_done's own parameters already use"
            );
        }
        root.extend(defs);
        if let Some(properties) = root.get_mut("properties").and_then(Value::as_object_mut) {
            properties.insert("result".to_string(), result);
        }
    }
    Ok(parameters)
}

/// Keywords whose value is one subschema, a list of them, or a map of them.
const SUBSCHEMA: [&str; 12] = [
    "items",
    "additionalProperties",
    "additionalItems",
    "contains",
    "propertyNames",
    "not",
    "if",
    "then",
    "else",
    "unevaluatedItems",
    "unevaluatedProperties",
    "contentSchema",
];
const SUBSCHEMA_LIST: [&str; 4] = ["allOf", "anyOf", "oneOf", "prefixItems"];
const SUBSCHEMA_MAP: [&str; 6] = [
    "properties",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "$defs",
    "definitions",
];

/// The first reference in `schema` that points into the schema's own root. Only
/// schema positions are walked: `default`, `enum`, `examples` and `const` hold
/// data, and a property *named* `$ref` is a property.
fn root_reference(schema: &Value) -> Option<String> {
    let id = schema
        .get("$id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    find_root_reference(schema, id)
}

fn find_root_reference(schema: &Value, id: Option<&str>) -> Option<String> {
    let object = schema.as_object()?;
    for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
        if let Some(Value::String(reference)) = object.get(keyword) {
            if is_root_reference(reference, id) {
                return Some(reference.clone());
            }
        }
    }
    for keyword in SUBSCHEMA {
        if let Some(found) = object.get(keyword).and_then(|v| match v {
            Value::Array(list) => list.iter().find_map(|s| find_root_reference(s, id)),
            other => find_root_reference(other, id),
        }) {
            return Some(found);
        }
    }
    for keyword in SUBSCHEMA_LIST {
        if let Some(Value::Array(list)) = object.get(keyword) {
            if let Some(found) = list.iter().find_map(|s| find_root_reference(s, id)) {
                return Some(found);
            }
        }
    }
    for keyword in SUBSCHEMA_MAP {
        if let Some(Value::Object(map)) = object.get(keyword) {
            if let Some(found) = map.values().find_map(|s| find_root_reference(s, id)) {
                return Some(found);
            }
        }
    }
    None
}

/// A reference that would resolve against the tool's root once nested: `#`,
/// `#/<pointer>` outside `$defs`/`definitions` (compared percent-decoded), or one
/// relative to the schema's own `$id`, which nesting drops. `#anchor` names
/// still resolve after nesting and external references are not ours.
fn is_root_reference(reference: &str, id: Option<&str>) -> bool {
    if id.is_some_and(|id| reference.starts_with(id)) {
        return true;
    }
    if reference == "#" {
        return true;
    }
    let Some(pointer) = reference.strip_prefix("#/") else {
        return false;
    };
    let first = pointer.split('/').next().unwrap_or("");
    !matches!(percent_decode(first).as_str(), "$defs" | "definitions")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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

    /// Refuses a schema that cannot be nested under `result` (see `nest_result_schema`).
    pub fn with_schema(schema: Value) -> anyhow::Result<Self> {
        let parameters = parameters_with_result_schema(&schema)?;
        Ok(Self {
            parameters,
            result_schema: Some(schema),
        })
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
        let tool = StructuredDoneTool::with_schema(caller).unwrap();
        let result = &tool.parameters()["properties"]["result"];
        assert_eq!(result["type"], "object");
        assert_eq!(result["properties"]["clean"]["type"], "boolean");
        assert!(result.get("$schema").is_none() && result.get("title").is_none());
        assert_eq!(
            tool.parameters()["required"],
            serde_json::json!(["message", "result"])
        );
    }

    #[test]
    fn caller_definitions_move_to_the_root_so_references_resolve() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": { "item": { "$ref": "#/$defs/item" } },
            "$defs": { "item": { "type": "string" } }
        });
        let tool = StructuredDoneTool::with_schema(caller).unwrap();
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
        assert!(tool.parameters()["properties"]["result"]
            .get("type")
            .is_none());
    }

    #[test]
    fn a_caller_schema_is_never_rewritten_for_strict_tool_calls() {
        let open_object = serde_json::json!({ "type": "object" });
        assert!(!StructuredDoneTool::with_schema(open_object)
            .unwrap()
            .allows_strict_schema());
        assert!(StructuredDoneTool::new().allows_strict_schema());
    }

    #[test]
    fn a_reference_to_the_schema_root_is_refused() {
        for reference in ["#", "#/properties/item", "#/items"] {
            let caller = serde_json::json!({
                "type": "object",
                "properties": { "next": { "$ref": reference } }
            });
            let error = StructuredDoneTool::with_schema(caller)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(reference), "{error}");
        }
    }

    #[test]
    fn a_reference_nested_deep_in_the_schema_is_refused() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": { "list": { "type": "array", "items": { "anyOf": [{ "$ref": "#" }] } } }
        });
        assert!(StructuredDoneTool::with_schema(caller).is_err());
    }

    #[test]
    fn references_into_definitions_are_still_accepted() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": { "a": { "$ref": "#/$defs/a" }, "b": { "$ref": "#/definitions/b" } },
            "$defs": { "a": { "type": "string" } },
            "definitions": { "b": { "type": "string" } }
        });
        assert!(StructuredDoneTool::with_schema(caller).is_ok());
    }

    #[test]
    fn a_property_named_ref_is_not_a_reference() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": { "$ref": { "type": "string" } }
        });
        assert!(StructuredDoneTool::with_schema(caller).is_ok());
    }

    #[test]
    fn a_definitions_key_the_tool_already_has_is_not_overwritten() {
        let tool_own =
            serde_json::json!({ "properties": {}, "$defs": { "own": { "type": "string" } } });
        let caller =
            serde_json::json!({ "type": "object", "$defs": { "x": { "type": "string" } } });
        let error = super::nest_result_schema(tool_own, &caller)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("$defs"), "{error}");
    }

    #[test]
    fn dynamic_and_recursive_references_to_the_root_are_refused() {
        for keyword in ["$dynamicRef", "$recursiveRef"] {
            let caller = serde_json::json!({
                "type": "object",
                "properties": { "next": { keyword: "#" } }
            });
            assert!(
                StructuredDoneTool::with_schema(caller).is_err(),
                "{keyword}"
            );
        }
    }

    #[test]
    fn a_reference_relative_to_the_schemas_own_id_is_refused() {
        let caller = serde_json::json!({
            "$id": "https://example.test/result.json",
            "type": "object",
            "properties": { "a": { "type": "string" }, "b": { "$ref": "https://example.test/result.json#/properties/a" } }
        });
        assert!(StructuredDoneTool::with_schema(caller).is_err());
    }

    #[test]
    fn data_keywords_are_not_walked_for_references() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": {
                "a": { "default": { "$ref": "#" }, "enum": [{ "$ref": "#" }], "examples": [{ "$ref": "#" }], "const": { "$ref": "#" } }
            }
        });
        assert!(StructuredDoneTool::with_schema(caller).is_ok());
    }

    #[test]
    fn an_encoded_definitions_pointer_and_an_anchor_are_accepted() {
        let caller = serde_json::json!({
            "type": "object",
            "properties": { "a": { "$ref": "#/%24defs/a" }, "b": { "$ref": "#named" } },
            "$defs": { "a": { "type": "string" } }
        });
        assert!(StructuredDoneTool::with_schema(caller).is_ok());
    }

    #[test]
    fn a_reference_inside_a_combinator_or_definition_is_found() {
        let in_all_of = serde_json::json!({ "allOf": [{ "$ref": "#/properties/x" }] });
        assert!(StructuredDoneTool::with_schema(in_all_of).is_err());
        let in_defs = serde_json::json!({ "$defs": { "a": { "$ref": "#" } } });
        assert!(StructuredDoneTool::with_schema(in_defs).is_err());
    }
}

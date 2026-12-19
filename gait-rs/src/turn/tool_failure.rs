//! Who asked for a tool call, and how its failure is marked on the Feedback.

use crate::proto::gait::sandbox::v1::Feedback;
use crate::types::{OutputPresentation, ToolError};

/// A tool's outcome as `caller` receives it from an in-process run: the model's own
/// call reads a `ToolError::Failed` as the result it carries.
pub(crate) fn for_caller(
    outcome: Result<serde_json::Value, ToolError>,
    caller: OutputPresentation,
) -> Result<serde_json::Value, ToolError> {
    match (outcome, caller) {
        (Err(ToolError::Failed { model, .. }), OutputPresentation::ModelPreview) => Ok(model),
        (outcome, _) => outcome,
    }
}

/// The caller an Impulse names. Absent or unknown means the model's own call.
pub(crate) fn caller_of(wire: i32) -> OutputPresentation {
    match gait_proto::gait::sandbox::v1::OutputPresentation::try_from(wire) {
        Ok(gait_proto::gait::sandbox::v1::OutputPresentation::CodemodeFull) => {
            OutputPresentation::CodemodeFull
        }
        _ => OutputPresentation::ModelPreview,
    }
}

/// `Feedback.is_error` of a failed call: a code-mode script must get the failure
/// as an error; the model's own call gets the error text as its result.
pub(crate) fn failed_flag(caller: OutputPresentation) -> Option<bool> {
    (caller == OutputPresentation::CodemodeFull).then_some(true)
}

/// First characters of the result string of a Feedback whose tool hand was
/// killed by a signal before it finished.
pub(crate) const KILLED_PREFIX: &str = "tool stopped by signal";

/// Whether a Feedback carries the killed-by-signal mark. No `is_error`
/// requirement: the model-preview caller sees the message as its result with
/// `failed_flag` unset. After archiving, the killed message rides in the
/// `output` note of a Struct, so that field is recognized too.
pub(crate) fn is_killed_feedback(f: &Feedback) -> bool {
    match f.result.as_ref().and_then(|value| value.kind.as_ref()) {
        Some(pbjson_types::value::Kind::StringValue(text)) => text.starts_with(KILLED_PREFIX),
        Some(pbjson_types::value::Kind::StructValue(s)) => s
            .fields
            .get("output")
            .and_then(|value| value.kind.as_ref())
            .and_then(|kind| match kind {
                pbjson_types::value::Kind::StringValue(text) => {
                    Some(text.starts_with(KILLED_PREFIX))
                }
                _ => None,
            })
            .unwrap_or(false),
        _ => false,
    }
}

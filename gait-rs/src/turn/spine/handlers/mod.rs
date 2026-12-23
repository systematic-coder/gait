//! Shared context + feedback builders consumed by both spine signal handlers.

pub mod agent;
mod detached;
pub mod output;
pub mod send_message;
pub mod tool;

pub(super) const STOPPING_MESSAGE: &str = "the run is stopping; the tool was not run";

use crate::proto::gait::sandbox::v1::Feedback;
use crate::types::OutputPresentation;

/// Arguments for `spawn_agent`, deserialized from the Impulse Struct.
pub(super) struct SpawnAgentArgs {
    pub task: String,
    /// Explicit named inference for the child process.
    pub inference: Option<String>,
    /// Per-spawn result schema written to `sessions/<id>/result_schema.json`
    /// so the child CLI can enforce it via `ProfileInputs.result_schema`.
    pub schema: Option<serde_json::Value>,
    /// Future: prepend files as context (reserved).
    #[allow(dead_code)]
    pub context_files: Option<Vec<String>>,
    pub detached: bool,
}
/// Context the spine carries for the entire turn (assembled once near the top
/// of `relay_brain_turn`, after the cascade group is established, and cloned
/// into spawned tasks as needed).
#[derive(Clone)]
pub(crate) struct TurnCtx {
    pub gait_dir: std::path::PathBuf,
    pub codebase: std::path::PathBuf,
    pub session_id: String,
    pub repos: crate::git::Repos,
    pub exe: std::path::PathBuf,
    pub group: std::sync::Arc<dyn crate::process::Containment>,
    pub sandbox_on: bool,
    /// This spine runs with `--allow-intree`, so the children it launches get
    /// the flag; never set from config or by the model.
    pub allow_intree: bool,
    pub diag: crate::turn::DiagnosticSink,
    /// The agent's identity for signing direct events (`spawn_agent`). Read once
    /// at the spine entry; `None` means spawn fails hard.
    pub identity: Option<std::sync::Arc<gait_identity::IdentityContext>>,
}

/// Build a `Feedback` carrying a JSON value result.
pub(super) fn feedback_result(value: serde_json::Value) -> Feedback {
    // Convert serde_json::Value → pbjson_types::Value via serde_json round-trip.
    // This correctly handles objects/arrays as proto Struct/ListValue rather than
    // stringifying them, so the brain receives a structured proto Value.
    let proto_value: pbjson_types::Value =
        serde_json::from_value(value).unwrap_or(pbjson_types::Value {
            kind: Some(pbjson_types::value::Kind::NullValue(0)),
        });
    Feedback {
        result: Some(proto_value),
        events: vec![],
        denied: None,
        process: None,
        final_content: None,
        whitelist_match_items: vec![],
        sandbox_denied: None,
        is_error: None,
    }
}

/// Every failed spine answer is built here, so the caller decides the mark.
pub fn error_feedback(msg: &str, caller: OutputPresentation) -> Feedback {
    Feedback {
        result: Some(pbjson_types::Value {
            kind: Some(pbjson_types::value::Kind::StringValue(msg.to_string())),
        }),
        events: vec![],
        denied: None,
        process: None,
        final_content: None,
        whitelist_match_items: vec![],
        sandbox_denied: None,
        is_error: crate::turn::tool_failure::failed_flag(caller),
    }
}

/// Send a `Feedback` back to the brain over the Nerve.
pub(super) async fn reply_feedback(
    writer: std::sync::Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>,
    corr_id: u64,
    feedback: Feedback,
) {
    use crate::proto::gait::sandbox::v1::{signal, Signal};
    let resp = Signal {
        corr_id,
        body: Some(signal::Body::Feedback(feedback)),
    };
    let mut w = writer.lock().await;
    crate::turn::nerve::write_signal(&mut *w, &resp).await.ok();
}

#[cfg(test)]
pub(super) fn test_ctx(
    ws: &std::path::Path,
    session_id: &str,
    identity: Option<std::sync::Arc<gait_identity::IdentityContext>>,
) -> TurnCtx {
    TurnCtx {
        gait_dir: ws.to_path_buf(),
        codebase: ws.to_path_buf(),
        session_id: session_id.to_string(),
        repos: crate::git::Repos::production(),
        exe: std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("gait")),
        group: crate::process::establish(None),
        sandbox_on: false,
        allow_intree: false,
        diag: crate::turn::DiagnosticSink::new(ws, session_id),
        identity,
    }
}

#[cfg(test)]
mod tests {
    use super::error_feedback;
    use crate::types::OutputPresentation;

    #[test]
    fn hand_response_error_arm_becomes_error_feedback() {
        use gait_proto::gait::sandbox::v1::{hand_response, HandError, HandResponse};
        use prost::Message as _;
        let bytes = HandResponse {
            outcome: Some(hand_response::Outcome::Error(HandError {
                message: "nope".into(),
            })),
        }
        .encode_to_vec();
        // mirror the spine's decode mapping
        let fb = match HandResponse::decode(bytes.as_slice()) {
            Ok(HandResponse {
                outcome: Some(hand_response::Outcome::Error(e)),
            }) => error_feedback(
                &format!("hand error: {}", e.message),
                OutputPresentation::ModelPreview,
            ),
            _ => panic!("expected error arm"),
        };
        let s = fb.result.and_then(|v| match v.kind {
            Some(pbjson_types::value::Kind::StringValue(s)) => Some(s),
            _ => None,
        });
        assert_eq!(s.as_deref(), Some("hand error: nope"));
    }

    #[test]
    fn only_a_code_mode_caller_gets_a_failure_marked() {
        assert_eq!(
            error_feedback("x", OutputPresentation::CodemodeFull).is_error,
            Some(true)
        );
        assert_eq!(
            error_feedback("x", OutputPresentation::ModelPreview).is_error,
            None
        );
    }
}

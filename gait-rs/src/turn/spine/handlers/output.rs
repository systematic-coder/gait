//! The single production finalization boundary for successful tool output.
//!
//! Hands may stream raw bytes into a spine-allocated path, but they never build
//! model previews. In-process tools send their raw value over `ArchiveOutput`.
//! Both paths arrive here, where the spine preserves the complete result and
//! applies the one shared model-facing bound.

use crate::proto::gait::sandbox::v1::{ArchiveOutput, Feedback};

use super::{error_feedback, feedback_result};

fn error_with_feedback(
    mut feedback: Feedback,
    message: &str,
    caller: crate::types::OutputPresentation,
) -> Feedback {
    let error = error_feedback(message, caller);
    feedback.result = error.result;
    feedback.is_error = error.is_error;
    feedback.final_content = None;
    feedback
}

/// Finalize a successful tool result while preserving all Feedback sidebands.
/// `capture` is supplied for a hand invocation; `None` allocates a
/// fresh session-scoped full output for an in-process result. `presentation`
/// selects which finalizer runs — see `crate::types::OutputPresentation`:
/// `ModelPreview` (today's human-facing truncated bound) for every ordinary
/// caller, or `CodemodeFull` for a Code Mode capability dispatch, which needs
/// the real, complete value materialized here (spine-side, where disk access
/// is real) rather than a marker the sealed brain could never read back.
pub(in crate::turn::spine) fn finalize_feedback(
    mut feedback: Feedback,
    gait_dir: &std::path::Path,
    session_id: &str,
    tool_name: &str,
    capture: Option<crate::tools::OutputCapture>,
    presentation: crate::types::OutputPresentation,
    caller: crate::types::OutputPresentation,
) -> Feedback {
    let original = feedback
        .result
        .as_ref()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or(serde_json::Value::Null);
    match presentation {
        crate::types::OutputPresentation::ModelPreview => {
            let finalized = match capture {
                Some(capture) => crate::tools::archive_and_prepare_model_value(original, capture),
                None => crate::tools::ensure_archived_model_value(
                    original, gait_dir, session_id, tool_name,
                ),
            };
            match finalized {
                Ok((model_value, _full_output)) => {
                    feedback.result = feedback_result(model_value).result;
                    feedback
                }
                Err(error) => error_with_feedback(
                    feedback,
                    &format!("failed to archive tool output: {error}"),
                    caller,
                ),
            }
        }
        crate::types::OutputPresentation::CodemodeFull => {
            if feedback.is_error == Some(true) {
                return feedback;
            }
            let capture = match capture {
                Some(capture) => capture,
                None => {
                    match crate::tools::prepare_tool_output_path(gait_dir, session_id, tool_name)
                        .and_then(crate::tools::OutputCapture::create)
                    {
                        Ok(capture) => capture,
                        Err(error) => {
                            return error_with_feedback(
                                feedback,
                                &format!("failed to prepare tool output: {error}"),
                                caller,
                            );
                        }
                    }
                }
            };
            match crate::tools::archive_and_prepare_full_value(
                original,
                capture,
                crate::tools::code_mode_max_output_bytes(),
            ) {
                Ok(full_value) => {
                    feedback.result = feedback_result(full_value).result;
                    feedback
                }
                Err(error) => error_with_feedback(feedback, &error.to_string(), caller),
            }
        }
    }
}

/// Adapt an in-process brain result to the same finalizer used for hand
/// results. The spine allocates the full output because no hand path exists.
pub(in crate::turn::spine) fn archive_output_feedback(
    request: ArchiveOutput,
    gait_dir: &std::path::Path,
    session_id: &str,
) -> Feedback {
    let feedback = Feedback {
        result: request.result,
        ..Default::default()
    };
    finalize_feedback(
        feedback,
        gait_dir,
        session_id,
        &request.tool,
        None,
        crate::types::OutputPresentation::ModelPreview,
        crate::types::OutputPresentation::ModelPreview,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_text(feedback: Feedback) -> String {
        let model: serde_json::Value = serde_json::to_value(feedback.result.unwrap()).unwrap();
        model.as_str().unwrap().to_string()
    }

    #[test]
    fn in_process_result_keeps_full_value_and_bounds_model_value() {
        let gait_dir = tempfile::tempdir().unwrap();
        let raw = "line\n".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        let request = ArchiveOutput {
            tool: "load".into(),
            result: Some(serde_json::from_value(serde_json::Value::String(raw.clone())).unwrap()),
        };

        let model = result_text(archive_output_feedback(
            request,
            gait_dir.path(),
            "s-archive",
        ));
        assert!(model.contains("Tool output truncated by Gait"));
        assert!(model.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        let full_output = crate::tools::full_output_from_text(&model, gait_dir.path(), "s-archive")
            .expect("spine should return a valid full-output reference");
        assert_eq!(std::fs::read_to_string(full_output.path).unwrap(), raw);
    }

    #[test]
    fn a_faked_marker_does_not_defeat_the_bound() {
        let gait_dir = tempfile::tempdir().unwrap();
        let session_id = "s-faked-marker";
        let faked_path =
            crate::tools::prepare_tool_output_path(gait_dir.path(), session_id, "prepared")
                .unwrap();
        std::fs::write(&faked_path, "small real file").unwrap();
        let marker = format!(
            "[full output: {} ({} bytes)]",
            faked_path.display(),
            std::fs::metadata(&faked_path).unwrap().len()
        );
        let raw = format!(
            "HEAD {} TAIL\n\n{}",
            "x".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES * 3),
            marker
        );
        let request = ArchiveOutput {
            tool: "load".into(),
            result: Some(serde_json::from_value(serde_json::Value::String(raw.clone())).unwrap()),
        };

        let model = result_text(archive_output_feedback(
            request,
            gait_dir.path(),
            session_id,
        ));
        assert!(model.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        assert!(model.contains("HEAD"));
        assert!(model.contains("TAIL"));
        let full_output = crate::tools::full_output_from_text(&model, gait_dir.path(), session_id)
            .expect("oversized output should have a new full-output reference");
        assert_ne!(full_output.path, faked_path);
        assert_eq!(std::fs::read_to_string(full_output.path).unwrap(), raw);
    }

    #[test]
    fn a_prepared_preview_within_the_limit_passes_through() {
        let gait_dir = tempfile::tempdir().unwrap();
        let session_id = "s-prepared-preview";
        let prepared_path =
            crate::tools::prepare_tool_output_path(gait_dir.path(), session_id, "prepared")
                .unwrap();
        std::fs::write(&prepared_path, "small real file").unwrap();
        let marker = format!(
            "[full output: {} ({} bytes)]",
            prepared_path.display(),
            std::fs::metadata(&prepared_path).unwrap().len()
        );
        let short = format!("short text\n\n{marker}");
        let request = ArchiveOutput {
            tool: "load".into(),
            result: Some(serde_json::from_value(serde_json::Value::String(short.clone())).unwrap()),
        };
        assert_eq!(
            result_text(archive_output_feedback(
                request,
                gait_dir.path(),
                session_id
            )),
            short
        );

        let padding = crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES - marker.len() - 2;
        let exact = format!("{}\n\n{marker}", "x".repeat(padding));
        assert_eq!(exact.len(), crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        let request = ArchiveOutput {
            tool: "load".into(),
            result: Some(serde_json::from_value(serde_json::Value::String(exact.clone())).unwrap()),
        };
        assert_eq!(
            result_text(archive_output_feedback(
                request,
                gait_dir.path(),
                session_id
            )),
            exact
        );
    }

    #[test]
    fn hand_result_uses_preallocated_stream_file_and_preserves_sidebands() {
        let gait_dir = tempfile::tempdir().unwrap();
        let path = crate::session::live::outputs_dir(gait_dir.path(), "s-hand")
            .join("tools/a1b2c3d4/shell.txt");
        let raw = "line\n".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let capture = crate::tools::OutputCapture::create(path.clone()).unwrap();
        std::fs::write(&path, &raw).unwrap();
        let denied = crate::proto::gait::log::v1::SandboxUnlockItem {
            id: "denial".into(),
            config_key: None,
            config_value: None,
            ..Default::default()
        };
        let feedback = Feedback {
            result: Some(
                serde_json::from_value(serde_json::json!({
                    "output": "[cwd: /tmp]",
                    "exit_code": 0
                }))
                .unwrap(),
            ),
            denied: Some(denied.clone()),
            ..Default::default()
        };

        let finalized = finalize_feedback(
            feedback,
            gait_dir.path(),
            "s-hand",
            "shell",
            Some(capture),
            crate::types::OutputPresentation::ModelPreview,
            crate::types::OutputPresentation::ModelPreview,
        );
        assert_eq!(finalized.denied, Some(denied));
        let model: serde_json::Value = serde_json::to_value(finalized.result.unwrap()).unwrap();
        let output = model["output"].as_str().unwrap();
        assert!(output.contains("Tool output truncated by Gait"));
        assert!(output.contains("[cwd: /tmp]"));
        assert!(output.contains(&path.display().to_string()));
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
    }

    #[test]
    fn spine_routed_structured_result_is_archived_before_reply() {
        let gait_dir = tempfile::tempdir().unwrap();
        let original = serde_json::json!({
            "session_id": "schild",
            "status": "done"
        });
        let feedback = feedback_result(original.clone());

        let finalized = finalize_feedback(
            feedback,
            gait_dir.path(),
            "s-parent",
            "spawn_agent",
            None,
            crate::types::OutputPresentation::ModelPreview,
            crate::types::OutputPresentation::ModelPreview,
        );
        let model: serde_json::Value = serde_json::to_value(finalized.result.unwrap()).unwrap();
        let full_output =
            crate::tools::full_output_ref_from_value(&model, gait_dir.path(), "s-parent")
                .expect("special spine-routed output must return a valid full-output reference");
        let archived: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(full_output.path).unwrap()).unwrap();
        assert_eq!(archived, original);
    }

    #[test]
    fn codemode_full_presentation_returns_the_real_value_not_a_truncated_preview() {
        let gait_dir = tempfile::tempdir().unwrap();
        let raw = "line\n".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        let feedback = feedback_result(serde_json::Value::String(raw.clone()));

        let finalized = finalize_feedback(
            feedback,
            gait_dir.path(),
            "s-codemode",
            "read",
            None,
            crate::types::OutputPresentation::CodemodeFull,
            crate::types::OutputPresentation::CodemodeFull,
        );

        assert!(!finalized.is_error.unwrap_or(false));
        let value: serde_json::Value = serde_json::to_value(finalized.result.unwrap()).unwrap();
        assert_eq!(
            value,
            serde_json::Value::String(raw),
            "Code Mode must get the real, complete value -- never the human-facing \
             truncated preview or a marker it can't dereference"
        );
    }

    #[test]
    fn codemode_full_presentation_round_trips_a_structured_value() {
        // exit_code deliberately not a bare integer: Feedback.result is a
        // google.protobuf.Value, which represents every number as a double --
        // the same as JS itself (no int/float distinction), so 0 vs 0.0 is
        // never observable by the actual Code Mode consumer. Use a string
        // field here so the round-trip assertion isn't testing that
        // wire-type detail instead of the archive/reconstruction behavior.
        let gait_dir = tempfile::tempdir().unwrap();
        let original = serde_json::json!({"output": "hi", "exit_code": "0"});
        let feedback = feedback_result(original.clone());

        let finalized = finalize_feedback(
            feedback,
            gait_dir.path(),
            "s-codemode",
            "shell",
            None,
            crate::types::OutputPresentation::CodemodeFull,
            crate::types::OutputPresentation::CodemodeFull,
        );

        let value: serde_json::Value = serde_json::to_value(finalized.result.unwrap()).unwrap();
        assert_eq!(value, original);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_finalize_keeps_what_the_hand_reported() {
        for (presentation, expected_is_error) in [
            (crate::types::OutputPresentation::ModelPreview, None),
            (crate::types::OutputPresentation::CodemodeFull, Some(true)),
        ] {
            let gait_dir = tempfile::tempdir().unwrap();
            let path =
                crate::tools::prepare_tool_output_path(gait_dir.path(), "s-detached", "shell")
                    .unwrap();
            let capture = crate::tools::OutputCapture::create(path).unwrap();
            std::fs::remove_file(capture.path()).unwrap();
            let original = "the original result";
            let process = crate::proto::gait::sandbox::v1::ProcessRecordProto {
                name: "background-shell".into(),
                pid: 1234,
                pgid: 1234,
                started_at: 987654,
                cmd: "sleep 10".into(),
                cwd: "/tmp/work".into(),
                log_path: "/tmp/work/process.log".into(),
                session: "s-detached".into(),
            };
            let events = vec![Default::default()];
            let denied = crate::proto::gait::log::v1::SandboxUnlockItem {
                id: "denied".into(),
                config_key: None,
                config_value: None,
                ..Default::default()
            };
            let sandbox_denied = crate::proto::gait::log::v1::SandboxDenied {
                ..Default::default()
            };
            let whitelist_match_items =
                vec![crate::proto::gait::log::v1::SandboxWhitelistMatchItem {
                    tool_name: "shell".into(),
                    dimension: "network".into(),
                    pattern: "example.test".into(),
                    resource: "example.test".into(),
                }];
            let final_content = Some("final content".into());
            let feedback = Feedback {
                result: Some(
                    serde_json::from_value(serde_json::Value::String(original.into())).unwrap(),
                ),
                process: Some(process.clone()),
                events: events.clone(),
                denied: Some(denied.clone()),
                sandbox_denied: Some(sandbox_denied.clone()),
                whitelist_match_items: whitelist_match_items.clone(),
                final_content: final_content.clone(),
                ..Default::default()
            };

            let finalized = finalize_feedback(
                feedback,
                gait_dir.path(),
                "s-detached",
                "shell",
                Some(capture),
                presentation,
                presentation,
            );

            assert_eq!(finalized.is_error, expected_is_error);
            assert_eq!(finalized.process, Some(process));
            assert_eq!(finalized.events, events);
            assert_eq!(finalized.denied, Some(denied));
            assert_eq!(finalized.sandbox_denied, Some(sandbox_denied));
            assert_eq!(finalized.whitelist_match_items, whitelist_match_items);
            assert_eq!(finalized.final_content, None);
            let result = serde_json::to_value(finalized.result.unwrap()).unwrap();
            assert_ne!(result, serde_json::Value::String(original.into()));
        }
    }

    // References `gait_codemode::Limits` directly to prove the finalizer
    // bounds against the *real* Code Mode budget, not a test-only stand-in —
    // meaningless (and unlinked) without the `code-mode` feature.
    #[cfg(feature = "code-mode")]
    #[test]
    fn codemode_full_presentation_errors_unambiguously_when_over_budget() {
        // Genuinely exceed the real Code Mode output budget (not a fake
        // injected one) -- this proves the finalizer bounds against the same
        // limit production code uses, not a test-only stand-in.
        let gait_dir = tempfile::tempdir().unwrap();
        let oversized = "x".repeat(gait_codemode::Limits::default().max_output_bytes + 1);
        let feedback = feedback_result(serde_json::Value::String(oversized));

        let finalized = finalize_feedback(
            feedback,
            gait_dir.path(),
            "s-codemode",
            "read",
            None,
            crate::types::OutputPresentation::CodemodeFull,
            crate::types::OutputPresentation::CodemodeFull,
        );

        assert_eq!(
            finalized.is_error,
            Some(true),
            "an oversized archive must be an unambiguous error, not a value \
             indistinguishable from a successful capability result"
        );
    }
}

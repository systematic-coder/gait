//! The Synapse seam — the motor pathway from a decided tool call to a hand.
//! `InProcessSynapse` runs tools in-process (tests, non-spine paths).
//! `RelaySynapse` fires through the spine over the Nerve (production, Phase 3).
//! Both implement the same `Synapse` trait so the call site in `exec.rs` is
//! unchanged except which impl is constructed.
#![allow(dead_code)] // planned seam: ScopeRequest.access used in Phase 2+ (spine scope enforcement)

/// A short, single-line label for the heartbeat: `"<tool>: <cmd snippet>"`, or
/// just the tool name when there's no `cmd`. Truncated to 60 chars (+ ellipsis).
pub(crate) fn tool_label(name: &str, args: &serde_json::Value) -> String {
    match args.get("cmd").and_then(|v| v.as_str()) {
        Some(cmd) => {
            let one_line = cmd.split('\n').next().unwrap_or(cmd).trim();
            let snippet: String = one_line.chars().take(60).collect();
            let ellipsis = if one_line.chars().count() > 60 {
                "…"
            } else {
                ""
            };
            format!("{name}: {snippet}{ellipsis}")
        }
        None => name.to_string(),
    }
}

use crate::proto::gait::log::v1::Event;
use crate::proto::gait::log::v1::SandboxDenied;
use crate::proto::gait::log::v1::SandboxUnlockItem;
use crate::proto::gait::log::v1::SandboxWhitelistMatchItem;
use crate::proto::Recorder;
use crate::tools::ToolError;
use crate::types::{Tool, ToolAccess};

/// What the brain requests for a tool call. Phase 1 carries only the access
/// dimensions; Phase 2 adds resolved paths + network targets bounded by the spine.
#[derive(Debug, Clone, Default)]
pub struct ScopeRequest {
    pub access: ToolAccess,
    /// How the caller wants a successful result finalized — see
    /// `crate::types::OutputPresentation`. Declared by the caller (an outer
    /// `ToolCall` vs. a Code Mode capability dispatch), not by the tool.
    pub output_presentation: crate::types::OutputPresentation,
}

/// The motor pathway from a decided tool call to a hand: run the tool and return
/// `{result, events, denied, whitelist_match_items}`. The inner `result` is the
/// tool's own outcome and the outer error is a transport or protocol failure, so a
/// failed relayed call keeps its records. A `ToolError::Failed` from
/// `InProcessSynapse` is also kept as the inner result for script callers;
/// other tool failures remain outer errors. Implementations differ
/// by WHERE the tool runs (in-process, or relayed through the spine to a hand).
/// Returns `Vec<Event>` (not `Vec<event::Body>`) — Event is serde-derivable via
/// pbjson, so Phase 2a can pipe the events over the wire directly.
///
/// The third element (`Option<SandboxUnlockItem>`) is `Some` when the hand detected a
/// kernel-level permission denial (EACCES / EPERM) while executing a `shell`
/// command under Seatbelt. The turn loop inspects this in supervised mode and
/// calls `pause_for_unlock`; in auto mode it is ignored and the tool failure
/// result propagates normally (Phase 2c Task 6).
// the must_use comes from the async_trait expansion
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait Synapse: Send + Sync {
    async fn fire(
        &self,
        tool: &dyn Tool,
        args: serde_json::Value,
        scope: ScopeRequest,
    ) -> Result<
        (
            Result<serde_json::Value, ToolError>,
            Vec<Event>,
            Option<SandboxUnlockItem>,
            Vec<SandboxWhitelistMatchItem>,
            Option<SandboxDenied>,
        ),
        ToolError,
    >;
}

/// Phase 1 impl: run the tool in-process against a buffering recorder so emitted
/// events are returned (not written live) — establishing the exact contract the
/// subprocess/relay impls will satisfy. Behavior-identical once the caller records
/// the returned events.
pub struct InProcessSynapse;

#[async_trait::async_trait]
impl Synapse for InProcessSynapse {
    async fn fire(
        &self,
        tool: &dyn Tool,
        args: serde_json::Value,
        scope: ScopeRequest,
    ) -> Result<
        (
            Result<serde_json::Value, ToolError>,
            Vec<Event>,
            Option<SandboxUnlockItem>,
            Vec<SandboxWhitelistMatchItem>,
            Option<SandboxDenied>,
        ),
        ToolError,
    > {
        let buf = Recorder::buffering();
        let outcome = tool.execute(args, &buf).await;
        let result = match (outcome, scope.output_presentation) {
            (
                Err(failed @ ToolError::Failed { .. }),
                crate::types::OutputPresentation::CodemodeFull,
            ) => Err(failed),
            (outcome, caller) => Ok(crate::turn::tool_failure::for_caller(outcome, caller)?),
        };
        Ok((result, buf.take_buffer(), None, vec![], None))
    }
}

// ── RelaySynapse ──────────────────────────────────────────────────────────────

/// Phase 3 impl: send an `Impulse` Signal to the spine via the Nerve and await
/// the matching `Feedback` Signal by `corr_id`. The spine bounds the scope,
/// spawns the sealed hand, and returns `{result, events, denied}`.
///
/// Selected in `exec.rs` when the brain has a relay handle. When there is no
/// relay (tests, direct `cargo test`), `InProcessSynapse` is used instead.
pub struct RelaySynapse {
    pub writer: crate::turn::nerve::NerveWriter,
}

impl RelaySynapse {
    /// Send an in-process tool result to the spine for full archival and shared
    /// model-facing bounding. This keeps the sealed brain free of disk access.
    pub async fn archive_output(
        &self,
        tool_name: &str,
        result: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        let result = serde_json::from_value(result).map_err(|error| {
            ToolError::Internal(anyhow::anyhow!("archive result conversion: {error}"))
        })?;
        let corr_id = self.writer.alloc_corr_id();
        let signal = gait_proto::gait::sandbox::v1::Signal {
            corr_id,
            body: Some(gait_proto::gait::sandbox::v1::signal::Body::ArchiveOutput(
                gait_proto::gait::sandbox::v1::ArchiveOutput {
                    tool: tool_name.to_string(),
                    result: Some(result),
                },
            )),
        };
        let rx = self
            .writer
            .send_and_register(&signal)
            .await
            .map_err(|error| ToolError::Internal(anyhow::anyhow!("nerve send: {error}")))?;
        let response = rx
            .await
            .map_err(|_| ToolError::Internal(anyhow::anyhow!("nerve: spine dropped reply")))?;
        let feedback = match response.body {
            Some(gait_proto::gait::sandbox::v1::signal::Body::Feedback(feedback)) => feedback,
            other => {
                return Err(ToolError::Internal(anyhow::anyhow!(
                    "nerve: expected archive Feedback, got {other:?}"
                )))
            }
        };
        Ok(feedback
            .result
            .as_ref()
            .and_then(|value| serde_json::to_value(value).ok())
            .unwrap_or(serde_json::Value::Null))
    }
}

#[async_trait::async_trait]
impl Synapse for RelaySynapse {
    async fn fire(
        &self,
        tool: &dyn Tool,
        args: serde_json::Value,
        scope: ScopeRequest,
    ) -> Result<
        (
            Result<serde_json::Value, ToolError>,
            Vec<Event>,
            Option<SandboxUnlockItem>,
            Vec<SandboxWhitelistMatchItem>,
            Option<SandboxDenied>,
        ),
        ToolError,
    > {
        if tool.name() == crate::tools::command::COMMAND_TOOL
            || tool.name() == crate::tools::command::HOOK_TOOL
        {
            return Err(ToolError::Execute(format!(
                "{} is a name gait reserves",
                tool.name()
            )));
        }
        crate::diagnostic::set_phase_labeled(
            crate::diagnostic::Phase::AwaitFeedback,
            Some(tool_label(tool.name(), &args)),
        );

        // Convert args to proto Struct for the Impulse.
        let args_struct: pbjson_types::Struct = serde_json::from_value(args).unwrap_or_default();

        let corr_id = self.writer.alloc_corr_id();
        let signal = gait_proto::gait::sandbox::v1::Signal {
            corr_id,
            body: Some(gait_proto::gait::sandbox::v1::signal::Body::Impulse(
                gait_proto::gait::sandbox::v1::Impulse {
                    tool: tool.name().to_string(),
                    args: Some(args_struct),
                    requested: None, // spine re-derives scope via bound_request
                    prefetch: None,  // no delegation from this code path
                    shell_whitelist_patterns: vec![], // spine re-derives via sandbox_cfg
                    output_capture_mode: match tool.output_capture_mode() {
                        crate::types::OutputCaptureMode::Returned => {
                            gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32
                        }
                        crate::types::OutputCaptureMode::Spool => {
                            gait_proto::gait::sandbox::v1::OutputCaptureMode::Spool as i32
                        }
                    },
                    output_presentation: match scope.output_presentation {
                        crate::types::OutputPresentation::ModelPreview => {
                            gait_proto::gait::sandbox::v1::OutputPresentation::ModelPreview as i32
                        }
                        crate::types::OutputPresentation::CodemodeFull => {
                            gait_proto::gait::sandbox::v1::OutputPresentation::CodemodeFull as i32
                        }
                    },
                },
            )),
        };

        let rx = self
            .writer
            .send_and_register(&signal)
            .await
            .map_err(|e| ToolError::Internal(anyhow::anyhow!("nerve send: {e}")))?;

        let response = rx
            .await
            .map_err(|_| ToolError::Internal(anyhow::anyhow!("nerve: spine dropped reply")))?;

        let feedback = match response.body {
            Some(gait_proto::gait::sandbox::v1::signal::Body::Feedback(f)) => f,
            other => {
                return Err(ToolError::Internal(anyhow::anyhow!(
                    "nerve: expected Feedback, got {other:?}"
                )));
            }
        };

        let result_json = feedback
            .result
            .as_ref()
            .and_then(|v| serde_json::to_value(v).ok())
            .unwrap_or(serde_json::Value::Null);

        // The spine and hand set it for every failed code-mode call (see
        // turn/tool_failure.rs).
        let result = if feedback.is_error.unwrap_or(false) {
            let message = result_json
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| result_json.to_string());
            Err(ToolError::Execute(message))
        } else {
            Ok(result_json)
        };

        Ok((
            result,
            feedback.events,
            feedback.denied,
            feedback.whitelist_match_items,
            feedback.sandbox_denied,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Tool, ToolAccess};

    struct EchoTool;
    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> &serde_json::Value {
            static P: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            P.get_or_init(|| serde_json::json!({"type":"object"}))
        }
        async fn execute(
            &self,
            args: serde_json::Value,
            rec: &dyn crate::types::Rec,
        ) -> Result<serde_json::Value, crate::tools::ToolError> {
            rec.record(crate::proto::events::cwd("/seen")).ok();
            Ok(args)
        }
        fn access(&self) -> ToolAccess {
            ToolAccess {
                reads: true,
                ..Default::default()
            }
        }
    }

    struct FailedTool;
    #[async_trait::async_trait]
    impl Tool for FailedTool {
        fn name(&self) -> &str {
            "failed"
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> &serde_json::Value {
            static P: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            P.get_or_init(|| serde_json::json!({"type":"object"}))
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
            rec: &dyn crate::types::Rec,
        ) -> Result<serde_json::Value, crate::tools::ToolError> {
            rec.record(crate::proto::events::cwd("/failed-tool"))
                .map_err(crate::tools::ToolError::Internal)?;
            Err(crate::tools::ToolError::Failed {
                model: serde_json::json!({"output":"seen","exit_code":1}),
                error: "boom".into(),
            })
        }
    }

    #[tokio::test]
    async fn in_process_synapse_presents_failed_outcomes_to_each_caller() {
        let syn = InProcessSynapse;
        let (model_result, model_events, ..) = syn
            .fire(
                &FailedTool,
                serde_json::json!({}),
                ScopeRequest {
                    output_presentation: crate::types::OutputPresentation::ModelPreview,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            model_result.unwrap(),
            serde_json::json!({"output":"seen","exit_code":1})
        );
        assert_eq!(model_events.len(), 1);

        let (script_result, script_events, ..) = syn
            .fire(
                &FailedTool,
                serde_json::json!({}),
                ScopeRequest {
                    output_presentation: crate::types::OutputPresentation::CodemodeFull,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(script_events.len(), 1);
        match script_result {
            Err(crate::tools::ToolError::Failed { error, model }) => {
                assert_eq!(error, "boom");
                assert_eq!(model, serde_json::json!({"output":"seen","exit_code":1}));
            }
            other => panic!("expected inner failed outcome, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn in_process_synapse_returns_result_and_buffered_events() {
        let syn = InProcessSynapse;
        let (result, events, denied, whitelist_items, _sandbox_denied) = syn
            .fire(
                &EchoTool,
                serde_json::json!({"k":"v"}),
                ScopeRequest {
                    access: EchoTool.access(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(result.unwrap(), serde_json::json!({"k":"v"}));
        assert_eq!(
            events.len(),
            1,
            "the tool's cwd event is captured, not written live"
        );
        assert!(
            events[0].body.is_some(),
            "buffered event must carry its body"
        );
        assert!(denied.is_none(), "in-process synapse never signals denial");
        assert!(
            whitelist_items.is_empty(),
            "in-process synapse is unsandboxed — whitelist matching never applies"
        );
    }

    /// RelaySynapse: a fake spine reads the Impulse from the Nerve and echoes back
    /// a canned Feedback. Verifies the brain-side demux returns the right result.
    #[tokio::test]
    async fn relay_synapse_fake_spine_returns_feedback() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        // Fake spine task: read one Impulse and echo a canned Feedback.
        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let Some(signal::Body::Impulse(impulse)) = sig.body.as_ref() else {
                panic!("expected Impulse request");
            };
            assert_eq!(
                impulse.output_capture_mode,
                gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
                "the tool's typed output capability must cross the nerve"
            );
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(
                            "relay-ok".to_string(),
                        )),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let syn = RelaySynapse { writer };
        let (result, events, denied, whitelist_items, _sandbox_denied) = syn
            .fire(
                &EchoTool,
                serde_json::json!({"k": "v"}),
                ScopeRequest {
                    access: EchoTool.access(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(result.unwrap().as_str().unwrap_or(""), "relay-ok");
        assert!(events.is_empty());
        assert!(denied.is_none());
        assert!(whitelist_items.is_empty());
    }

    /// RelaySynapse must surface a Feedback with `is_error: Some(true)` as a
    /// real `Err`, not a successful capability value that happens to be an
    /// error string -- otherwise a Code Mode caller can't distinguish "the
    /// archive was too big" from "the tool returned that text as its result."
    #[tokio::test]
    async fn relay_synapse_surfaces_is_error_feedback_as_a_real_err() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(
                            "archived output (5000000 bytes) exceeds the Code Mode output limit"
                                .to_string(),
                        )),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: Some(true),
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let syn = RelaySynapse { writer };
        let err = syn
            .fire(
                &EchoTool,
                serde_json::json!({"k": "v"}),
                ScopeRequest {
                    access: EchoTool.access(),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .0
            .unwrap_err();

        assert!(matches!(err, ToolError::Execute(_)), "got {err:?}");
        assert!(err
            .to_string()
            .contains("exceeds the Code Mode output limit"));
    }

    /// The caller's requested presentation must cross the Nerve on the
    /// Impulse, the same way the tool's own output_capture_mode already does.
    #[tokio::test]
    async fn relay_synapse_sends_the_requested_output_presentation() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let Some(signal::Body::Impulse(impulse)) = sig.body.as_ref() else {
                panic!("expected Impulse request");
            };
            assert_eq!(
                impulse.output_presentation,
                gait_proto::gait::sandbox::v1::OutputPresentation::CodemodeFull as i32,
                "the caller's requested presentation must cross the nerve"
            );
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue("ok".to_string())),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let syn = RelaySynapse { writer };
        let (result, ..) = syn
            .fire(
                &EchoTool,
                serde_json::json!({"k": "v"}),
                ScopeRequest {
                    access: EchoTool.access(),
                    output_presentation: crate::types::OutputPresentation::CodemodeFull,
                },
            )
            .await
            .unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn relay_archive_output_round_trips_bounded_full_output_result() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let signal::Body::ArchiveOutput(request) = sig.body.unwrap() else {
                panic!("expected ArchiveOutput request");
            };
            assert_eq!(request.tool, "load");
            let original: serde_json::Value =
                serde_json::to_value(request.result.unwrap()).unwrap();
            assert_eq!(original, serde_json::json!({"large": "value"}));

            let bounded = "preview\n\n[full output: /tmp/output.txt (17 bytes)]";
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(bounded.into())),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let result = RelaySynapse { writer }
            .archive_output("load", serde_json::json!({"large": "value"}))
            .await
            .unwrap();
        assert_eq!(
            result.as_str(),
            Some("preview\n\n[full output: /tmp/output.txt (17 bytes)]")
        );
    }

    /// The brain never relays the reserved `__command` name: the spine scopes
    /// that name like `shell`, so a model that calls it directly must be refused.
    #[tokio::test]
    async fn relay_synapse_refuses_the_reserved_command_name() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        struct CommandNamed;
        #[async_trait::async_trait]
        impl Tool for CommandNamed {
            fn name(&self) -> &str {
                crate::tools::command::COMMAND_TOOL
            }
            fn description(&self) -> &str {
                ""
            }
            fn parameters(&self) -> &serde_json::Value {
                static P: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
                P.get_or_init(|| serde_json::json!({"type":"object"}))
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _rec: &dyn crate::types::Rec,
            ) -> Result<serde_json::Value, crate::tools::ToolError> {
                unreachable!("a refused name must never reach the hand")
            }
        }

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        // A fake spine that answers, so a relayed call returns instead of hanging.
        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let Ok(sig) = nerve::read_signal(&mut r).await else {
                return;
            };
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue("ok".to_string())),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let syn = RelaySynapse { writer };
        let err = syn
            .fire(
                &CommandNamed,
                serde_json::json!({"cmd": "echo a", "cwd": "codebase", "env": {}}),
                ScopeRequest::default(),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, ToolError::Execute(_)), "got {err:?}");
        assert!(err.to_string().contains("__command"), "got {err:?}");
    }

    /// The brain never relays the reserved `__hook` name either: hooks are the
    /// hand's own business, so a model that calls the name directly is refused.
    #[tokio::test]
    async fn relay_synapse_refuses_the_reserved_hook_name() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        struct HookNamed;
        #[async_trait::async_trait]
        impl Tool for HookNamed {
            fn name(&self) -> &str {
                crate::tools::command::HOOK_TOOL
            }
            fn description(&self) -> &str {
                ""
            }
            fn parameters(&self) -> &serde_json::Value {
                static P: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
                P.get_or_init(|| serde_json::json!({"type":"object"}))
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _rec: &dyn crate::types::Rec,
            ) -> Result<serde_json::Value, crate::tools::ToolError> {
                unreachable!("a refused name must never reach the hand")
            }
        }

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let Ok(sig) = nerve::read_signal(&mut r).await else {
                return;
            };
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue("ok".to_string())),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let syn = RelaySynapse { writer };
        let err = syn
            .fire(
                &HookNamed,
                serde_json::json!({"cmd": "echo a", "cwd": "codebase", "env": {}}),
                ScopeRequest::default(),
            )
            .await
            .unwrap_err();

        assert!(matches!(err, ToolError::Execute(_)), "got {err:?}");
        assert!(err.to_string().contains("__hook"), "got {err:?}");
    }

    #[test]
    fn tool_label_includes_cmd_snippet() {
        let args = serde_json::json!({"cmd": "flutter pub get", "reason": "x"});
        assert_eq!(tool_label("shell", &args), "shell: flutter pub get");
    }

    #[test]
    fn tool_label_truncates_long_single_line() {
        let long = format!("echo {}", "a".repeat(100));
        let args = serde_json::json!({"cmd": long});
        let l = tool_label("shell", &args);
        assert!(l.starts_with("shell: echo "), "got: {l}");
        assert!(l.ends_with('…'), "should be truncated: {l}");
        // "shell: " (7) + 60 chars + "…"
        assert_eq!(l.chars().count(), 7 + 60 + 1, "got: {l}");
    }

    #[test]
    fn tool_label_uses_first_line_only() {
        let args = serde_json::json!({"cmd": "set -e\nflutter pub get"});
        assert_eq!(tool_label("shell", &args), "shell: set -e");
    }

    #[test]
    fn tool_label_without_cmd_is_tool_name() {
        let args = serde_json::json!({"path": "foo.rs"});
        assert_eq!(tool_label("read", &args), "read");
    }
}

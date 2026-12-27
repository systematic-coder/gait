//! Single-tool execution helpers and the in-memory post-tool output filter.
//! Owns the bridge from `ToolCall` → `Tool` execution → `ToolResult`, plus
//! the `parse` / `curate_prompt` / hook-based rewrite that happens before the
//! model sees the result on the next turn.

use std::path::Path;
use std::sync::Arc;

use grep_regex::RegexMatcher;
use grep_searcher::{Searcher, Sink, SinkMatch};

use crate::config::PreviewPolicy;
use crate::proto::gait::log::v1 as pb;
use crate::proto::{events, Recorder};
use crate::tools::shell::ShellExecution;
use crate::types::{
    AssistantPart, Hook, HookContext, Rec, Tool, ToolCall, ToolResult, ToolResultKind,
};

use super::curate::apply_curate_filter;
use super::limits_note::limits_note;

/// Output of one tool execution: the parts for the in-memory message, the
/// in-memory result, and the log event ID so a Replace can target it later.
pub(super) struct ToolExecResult {
    pub part: AssistantPart,
    pub result: ToolResult,
    /// UUID of the `ToolResult` event written to the log.
    pub log_event_id: String,
    /// Complete, unfiltered tool output retained outside the prompt/event log.
    /// Synthetic results have no full output because no tool output was produced.
    pub full_output: Option<crate::tools::FullOutput>,
}

/// Result of `execute_capability_raw`: the tool's raw output plus what each caller needs.
pub(super) struct RawExecOutcome {
    pub value: serde_json::Value,
    pub duration: Option<pbjson_types::Duration>,
    pub via_hand: bool,
    /// Read only by `capabilities::CapabilityDispatcher::invoke`, which is
    /// itself unreachable in production code under `min` (neither `mcp` nor
    /// `code-mode`) — see the matching `cfg_attr` there.
    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    pub sandbox_denied: Option<pb::SandboxDenied>,
    /// The logged id and body of the `SandboxApplied` that bounded a failed
    /// sealed shell command. Set only when the command ran and exited non-zero
    /// under active kernel enforcement; see `failed_sealed_limits`.
    pub failed_limits: Option<(String, pb::SandboxApplied)>,
}

/// The replayed sandbox that bounds a failed sealed shell command, if this
/// call is one: a shell-shaped result with a non-zero exit that was not
/// refused before it ran, under active kernel enforcement.
fn failed_sealed_limits(
    value: &serde_json::Value,
    sandbox: Option<(String, pb::SandboxApplied)>,
) -> Option<(String, pb::SandboxApplied)> {
    let (Some(_), Some(exit_code)) = (value.get("output"), value.get("exit_code")) else {
        return None;
    };
    if process_exit_code(exit_code) == 0 {
        return None;
    }
    if value.get("not_run").and_then(serde_json::Value::as_bool) == Some(true) {
        return None;
    }
    sandbox.filter(|(_, applied)| applied.enforcement == pb::SandboxEnforcement::Active as i32)
}

/// Tools the brain cannot run itself: under a spine they are fired through it
/// (the spine holds the agent identity, the send command and the child-session
/// machinery), even though they touch no world path.
fn runs_in_spine(tool_name: &str) -> bool {
    matches!(tool_name, "spawn_agent" | "run_workflow")
        || tool_name == message_attestation::SEND_MESSAGE_TOOL
}

/// Run one tool's actual work: argument coercion, routing, event replay, and timing.
pub(super) async fn execute_capability_raw(
    tool: &dyn Tool,
    args: serde_json::Value,
    emitter: &dyn Rec,
    relay: Option<&crate::turn::nerve::NerveWriter>,
    output_presentation: crate::types::OutputPresentation,
) -> anyhow::Result<RawExecOutcome> {
    let coerced_args = crate::tools::coerce_scalar_params(args, tool.parameters());
    let started = std::time::Instant::now();
    let is_relay_spawn = runs_in_spine(tool.name()) && relay.is_some();
    let via_hand = tool.access().touches_world() || is_relay_spawn;
    // The logged id and body of the hand's `SandboxApplied` event, if it sent one.
    let mut replayed_sandbox: Option<(String, pb::SandboxApplied)> = None;
    let (res, sandbox_denied): (
        Result<serde_json::Value, crate::tools::ToolError>,
        Option<pb::SandboxDenied>,
    ) = if via_hand {
        use crate::turn::synapse::{ScopeRequest, Synapse as _};
        let scope_req = ScopeRequest {
            access: tool.access(),
            output_presentation,
        };
        let fired = if let Some(nerve_writer) = relay {
            use crate::turn::synapse::RelaySynapse;
            RelaySynapse {
                writer: nerve_writer.clone(),
            }
            .fire(tool, coerced_args.clone(), scope_req)
            .await
        } else {
            use crate::turn::synapse::InProcessSynapse;
            InProcessSynapse
                .fire(tool, coerced_args.clone(), scope_req)
                .await
        };
        match fired {
            Ok((value, events, whitelist_items, sandbox_denied_item)) => {
                for event in events {
                    if let Some(body) = event.body {
                        let applied = match &body {
                            pb::event::Body::Payload(pb::Payload {
                                kind: Some(pb::payload::Kind::SandboxApplied(applied)),
                                ..
                            }) => Some(applied.clone()),
                            _ => None,
                        };
                        let recorded = emitter.record(body)?;
                        if let Some(applied) = applied {
                            replayed_sandbox = Some((recorded.id, applied));
                        }
                    }
                }
                if !whitelist_items.is_empty() {
                    emitter.record(events::sandbox_whitelist_match(&whitelist_items))?;
                }
                if let Some(sd) = &sandbox_denied_item {
                    #[cfg(feature = "telemetry")]
                    {
                        let (session_id, turn_id) = crate::trace::brain_ids();
                        concord_telemetry::event!(gait_events::gait::events::v1::SandboxDenied {
                            source_record_id: format!(
                                "{session_id}:{turn_id}:{}",
                                crate::trace::next_seq()
                            ),
                            gait_session_id: session_id,
                            turn_id,
                            tool: sd.tool_name.clone(),
                            dimension: sd.dimension.clone(),
                        });
                    }
                    emitter.record(events::sandbox_denied(
                        &sd.tool_name,
                        &sd.resource,
                        &sd.dimension,
                    ))?;
                }
                (value, sandbox_denied_item)
            }
            Err(e) => (Err(e), None),
        }
    } else {
        (
            crate::turn::tool_failure::for_caller(
                tool.execute(coerced_args.clone(), emitter).await,
                output_presentation,
            ),
            None,
        )
    };
    let elapsed = started.elapsed();
    let duration = Some(pbjson_types::Duration {
        seconds: elapsed.as_secs() as i64,
        nanos: elapsed.subsec_nanos() as i32,
    });
    let failed_limits = res
        .as_ref()
        .ok()
        .and_then(|value| failed_sealed_limits(value, replayed_sandbox));
    Ok(RawExecOutcome {
        value: res.map_err(anyhow::Error::from)?,
        duration,
        via_hand,
        sandbox_denied,
        failed_limits,
    })
}

/// What a relayed result said when it carried no full-output marker: the spine
/// reports a failed hand ("hand error: ...", "hand crashed ...", a failed
/// archive) as plain text, and that text is the only account of the cause.
fn unarchived_result_text(value: &serde_json::Value) -> String {
    const LIMIT: usize = 600;
    let text = value
        .get("output")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.as_str())
        .map_or_else(|| value.to_string(), str::to_owned);
    match text.char_indices().nth(LIMIT) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text,
    }
}

/// Archive a brain-side tool result through the spine.
async fn archive_through_spine(
    writer: &crate::turn::nerve::NerveWriter,
    tool_name: &str,
    value: serde_json::Value,
    gait_dir: &Path,
    session_id: &str,
) -> anyhow::Result<(serde_json::Value, crate::tools::FullOutput)> {
    let value = crate::turn::synapse::RelaySynapse {
        writer: writer.clone(),
    }
    .archive_output(tool_name, value)
    .await
    .map_err(anyhow::Error::from)?;
    let full_output = crate::tools::full_output_ref_from_value(&value, gait_dir, session_id)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "archived tool result missing a valid full-output reference: {}",
                unarchived_result_text(&value)
            )
        })?;
    Ok((value, full_output))
}

/// Archive a failed call's text: through the spine if there is one, else here.
async fn archive_error_output(
    relay: Option<&crate::turn::nerve::NerveWriter>,
    tool_name: &str,
    value: serde_json::Value,
    gait_dir: &Path,
    session_id: &str,
) -> anyhow::Result<(serde_json::Value, crate::tools::FullOutput)> {
    if let Some(writer) = relay {
        archive_through_spine(writer, tool_name, value, gait_dir, session_id).await
    } else {
        crate::tools::ensure_archived_model_value(value, gait_dir, session_id, tool_name)
            .map_err(Into::into)
    }
}

/// Execute one tool call: emit ToolCall event, run the tool, emit ToolResult event.
/// Used identically by the normal execution loop and the permission-resume path.
/// Does NOT handle output/mcp/skill special tools — those are never gated.
///
/// `relay`: when `Some`, the brain is running under a spine — use `RelaySynapse`
/// (fires the tool through the spine over the Nerve). When `None`, falls back to
/// `SubprocessSynapse` (direct spawn of `gait __run-tool`, Phase 2).
#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_tool_call(
    tc: &ToolCall,
    tools: &[Arc<dyn Tool>],
    emitter: &Recorder,
    approval_prefix: Option<String>,
    _codebase: &std::path::Path,
    gait_dir: &std::path::Path,
    session_id: &str,
    relay: Option<&crate::turn::nerve::NerveWriter>,
) -> anyhow::Result<ToolExecResult> {
    let id = tc.tool_call_id.clone();
    emitter.record(events::tool_call(
        id.clone(),
        tc.tool_name.clone(),
        &tc.args,
    ))?;
    let assistant_part = AssistantPart::ToolCall(ToolCall {
        tool_call_id: id.clone(),
        tool_name: tc.tool_name.clone(),
        args: tc.args.clone(),
    });
    // Generic timing for every tool. Shell no longer bakes "exit N (Xms)" into
    // its output string — duration lives in the proto `ToolResult.duration` field
    // and process exit live in `ToolResult.process`. We measure the full
    // tool.execute() call so the timing matches what the model observed.
    let outer_started = std::time::Instant::now();
    let mut failed_limits: Option<(String, pb::SandboxApplied)> = None;
    let (raw, duration, process, full_output) = match tools
        .iter()
        .find(|t| t.name() == tc.tool_name)
    {
        Some(t) => {
            match execute_capability_raw(
                t.as_ref(),
                tc.args.clone(),
                emitter,
                relay,
                crate::types::OutputPresentation::ModelPreview,
            )
            .await
            {
                Ok(outcome) => {
                    let v = outcome.value;
                    let duration = outcome.duration;
                    let via_hand = outcome.via_hand;
                    failed_limits = outcome.failed_limits;
                    let (v, full_output) = if via_hand && relay.is_some() {
                        let full_output =
                            crate::tools::full_output_ref_from_value(&v, gait_dir, session_id)
                                .ok_or_else(|| {
                                    anyhow::anyhow!(
                                "relayed tool result missing a valid full-output reference: {}",
                                unarchived_result_text(&v)
                            )
                                })?;
                        (v, Some(full_output))
                    } else if relay.is_none() {
                        let (v, full_output) = crate::tools::ensure_archived_model_value(
                            v,
                            gait_dir,
                            session_id,
                            &tc.tool_name,
                        )?;
                        (v, Some(full_output))
                    } else {
                        // Control/transcript/MCP tools intentionally execute in
                        // the brain. Send their completed value to the spine so
                        // every successful tool still crosses the same full-output
                        // archive and model-facing boundary.
                        let (v, full_output) = archive_through_spine(
                            relay.expect("guarded by relay.is_some()"),
                            &tc.tool_name,
                            v,
                            gait_dir,
                            session_id,
                        )
                        .await?;
                        (v, Some(full_output))
                    };
                    // Process-tool shape (set by shell today): unwrap to model-facing
                    // text and lift process metadata. The model never sees the JSON
                    // wrapper — turn.rs is the single place that bridges Value → ToolResult.
                    if let (Some(output), Some(exit_code)) = (v.get("output"), v.get("exit_code")) {
                        let output = output.as_str().unwrap_or("").to_string();
                        let exit_code = process_exit_code(exit_code);
                        (
                            output,
                            duration,
                            Some(pb::ProcessResult {
                                exit_code,
                                sandbox_event_id: None,
                            }),
                            full_output,
                        )
                    } else if v.is_string() {
                        (
                            v.as_str()
                                .expect("guarded by v.is_string() check above")
                                .to_owned(),
                            duration,
                            None,
                            full_output,
                        )
                    } else {
                        (v.to_string(), duration, None, full_output)
                    }
                }
                Err(e) => {
                    let text = match e.downcast_ref::<crate::tools::ToolError>() {
                        Some(tool_error) => tool_error.model_text(&tc.tool_name),
                        None => format!("error: {e}"),
                    };
                    // A policy deny names its pattern; say that no unlock lifts it.
                    let text = match e.downcast_ref::<crate::turn::capabilities::CapabilityError>()
                    {
                        Some(crate::turn::capabilities::CapabilityError::Denied { .. }) => {
                            super::block_text::policy_denial_text(&text)
                        }
                        _ => text,
                    };
                    let value = serde_json::Value::String(text.clone());
                    let duration = Some(pbjson_types::Duration {
                        seconds: outer_started.elapsed().as_secs() as i64,
                        nanos: outer_started.elapsed().subsec_nanos() as i32,
                    });
                    let archivable =
                        e.downcast_ref::<crate::tools::ToolError>()
                            .is_some_and(|error| {
                                matches!(
                                    error,
                                    crate::tools::ToolError::Execute(_)
                                        | crate::tools::ToolError::InvalidParams(_)
                                )
                            });
                    let large = text.len() > crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES;
                    // Errors are tool output. Without a relay all are archived here; with one the
                    // spine archives an oversized brain-side failure, and everything else
                    // (including transport failures) stays local.
                    let (value, full_output) = if relay.is_none() || (archivable && large) {
                        match archive_error_output(
                            relay,
                            &tc.tool_name,
                            value,
                            gait_dir,
                            session_id,
                        )
                        .await
                        {
                            Ok((value, full_output)) => (value, Some(full_output)),
                            Err(_) => {
                                let prefix_bytes = approval_prefix
                                    .as_ref()
                                    .map_or(0, |prefix| prefix.len() + 1);
                                let budget = crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES
                                    .saturating_sub(prefix_bytes);
                                let bounded = crate::tools::text_head_tail(&text, budget);
                                (serde_json::Value::String(bounded), None)
                            }
                        }
                    } else {
                        (value, None)
                    };
                    (
                        value.as_str().unwrap_or_default().to_string(),
                        duration,
                        None,
                        full_output,
                    )
                }
            }
        }
        None => {
            let value = serde_json::Value::String(format!("unknown tool: {}", tc.tool_name));
            let (value, full_output) = if relay.is_none() {
                let (value, full_output) = crate::tools::ensure_archived_model_value(
                    value,
                    gait_dir,
                    session_id,
                    &tc.tool_name,
                )?;
                (value, Some(full_output))
            } else {
                (value, None)
            };
            (
                value.as_str().unwrap_or_default().to_string(),
                None,
                None,
                full_output,
            )
        }
    };
    let output = match (approval_prefix, full_output.as_ref()) {
        (Some(prefix), Some(full_output)) => {
            crate::tools::model_text_for_inline_with_note(&raw, &prefix, full_output)
        }
        (Some(prefix), None) => format!("{prefix}\n{raw}"),
        (None, _) => raw,
    };
    // After the output bound, so the note always reaches the model whole.
    let (output, process) = match failed_limits {
        Some((event_id, applied)) => (
            format!("{output}\n{}", limits_note(&applied)),
            process.map(|process| pb::ProcessResult {
                sandbox_event_id: Some(event_id),
                ..process
            }),
        ),
        None => (output, process),
    };
    let tr_event = emitter.record(events::tool_result(
        id.clone(),
        output.clone(),
        duration,
        process,
    ))?;
    let tool_result = ToolResult {
        kind: ToolResultKind::ToolResult,
        tool_call_id: id,
        result: serde_json::Value::String(output),
    };
    Ok(ToolExecResult {
        part: assistant_part,
        result: tool_result,
        log_event_id: tr_event.id,
        full_output,
    })
}

/// In `always` mode, stream a tool's preview (e.g. a diff) live on the ephemeral
/// `delta` channel — never written to the log. No-op for other policies or when
/// the tool has no preview.
pub(super) fn stream_preview_if_always(
    policy: PreviewPolicy,
    tool: Option<&dyn Tool>,
    args: &serde_json::Value,
    emitter: &Recorder,
) {
    if policy != PreviewPolicy::Always {
        return;
    }
    if let Some(p) = tool.and_then(|t| t.preview(args)) {
        emitter.publish_delta(format!("\n{}\n", p));
    }
}

/// A process tool's exit code. Values relayed from the hand arrive as protobuf
/// Values, which carry every number as a float (`1.0`), so `as_i64` alone
/// would read every relayed exit code as 0.
fn process_exit_code(v: &serde_json::Value) -> i32 {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .unwrap_or(0) as i32
}

/// Build and durably record a `ToolExecResult` for a tool-call error.
///
/// `execute_tool_call` records the `ToolCall` before work begins. The next model
/// request is reconstructed from the durable log, so every later failure must
/// record the matching `ToolResult` here or the provider sees an orphaned call.
pub(super) fn error_tool_result(
    tc: &ToolCall,
    e: anyhow::Error,
    emitter: &Recorder,
) -> anyhow::Result<ToolExecResult> {
    let output = format!("error: {e}");
    let event = emitter.record(events::tool_result(
        tc.tool_call_id.clone(),
        output.clone(),
        None,
        None,
    ))?;
    Ok(ToolExecResult {
        part: AssistantPart::ToolCall(tc.clone()),
        result: ToolResult {
            kind: ToolResultKind::ToolResult,
            tool_call_id: tc.tool_call_id.clone(),
            result: serde_json::Value::String(output),
        },
        log_event_id: event.id,
        full_output: None,
    })
}

/// Outcome of verifier dispatch through the permission gate and Synapse.
/// Indicates whether execution succeeded (with ShellExecution result) or requires
/// a pause for permission/sandbox approval.
#[derive(Debug)]
pub(super) enum VerifierDispatchOutcome {
    /// Verifier executed successfully; contains the shell execution result.
    Executed(ShellExecution),
    /// Permission gate requires user approval; contains the permission items.
    NeedsPermission(Vec<pb::PermissionItem>),
    /// Permission gate or risk classifier denied it, no prompt; the string is
    /// the reason shown to the model.
    Denied(String),
}

/// Dispatch a fixed verifier command through the same permission gate and Synapse
/// hand used for model-proposed shell calls. Returns either the execution result
/// or a pause outcome indicating what approval is required.
///
/// This internal-only dispatch path:
/// - Takes the resolved command string (never from model input)
/// - Routes through the same allow/deny/classify decision as model shell calls
/// - Uses Synapse::fire to enforce sandbox and permission policies
/// - Never registers a visible `verified_goal` tool
/// - Reuses `ShellTool::run_configured` as the actual execution once approved
#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_verifier(
    command: &str,
    tool: &dyn Tool,
    emitter: &dyn Rec,
    relay: Option<&crate::turn::nerve::NerveWriter>,
    effective_allow: &[String],
    deny: &[String],
    auto: bool,
    classifier: &dyn super::execute::Classifier,
    classify_policy: Option<&pb::ClassifyPolicy>,
    classify_denial_streak: &mut u32,
    verifier_approved: bool,
) -> anyhow::Result<VerifierDispatchOutcome> {
    use crate::permissions::gate::{classify as gate_classify, GateDecision};

    // Construct shell arguments for the verifier command
    let shell_args = serde_json::json!({
        "cmd": command,
        "reason": "[verified_goal verifier]"
    });

    // Build a synthetic tool call to check permissions
    let synthetic_call = ToolCall {
        tool_call_id: "verified_goal".into(),
        tool_name: "shell".into(),
        args: shell_args.clone(),
    };

    // Apply the permission gate: check allow/deny/classify
    match gate_classify(&synthetic_call, Some(tool), effective_allow, deny, auto) {
        GateDecision::Deny => {
            // A deny is not a prompt: record the same permission_denied event
            // other denials emit and surface the reason to the model.
            let perm = tool.permission(&shell_args);
            let pattern = if let crate::types::ToolPermission::RequiresApproval(requests) = &perm {
                requests
                    .iter()
                    .find_map(|req| {
                        crate::permissions::find_matched_deny_pattern("shell", req, deny)
                    })
                    .unwrap_or_else(|| "shell".to_string())
            } else {
                "shell".to_string()
            };
            emitter.record(crate::proto::events::permission_denied(
                "shell", command, &pattern,
            ))?;
            return Ok(VerifierDispatchOutcome::Denied(format!(
                "permission denied by pattern {pattern}"
            )));
        }
        GateDecision::Allow { .. } => {
            // Allowed to proceed; execute through Synapse
        }
        GateDecision::Gate { .. } if verifier_approved => {
            // The user approved this verifier pause: run it once.
        }
        GateDecision::Gate { items } => {
            // Consult the risk classifier; approve, deny, or leave pending.
            match super::execute::classify_gated_items(
                "shell",
                &shell_args,
                &items,
                classify_policy,
                classifier,
                emitter,
                classify_denial_streak,
            )
            .await?
            {
                super::execute::GatedVerdict::Approved => {
                    // Fall through and execute exactly as the Allow arm does.
                }
                super::execute::GatedVerdict::Denied => {
                    return Ok(VerifierDispatchOutcome::Denied(
                        "denied by the risk classifier".to_string(),
                    ));
                }
                super::execute::GatedVerdict::Unresolved => {
                    return Ok(VerifierDispatchOutcome::NeedsPermission(items));
                }
            }
        }
    }

    // Execute through the normal capability path (Synapse::fire)
    match execute_capability_raw(
        tool,
        shell_args,
        emitter,
        relay,
        crate::types::OutputPresentation::ModelPreview,
    )
    .await
    {
        Ok(outcome) => {
            // Extract shell execution result from the tool output
            if let (Some(output), Some(exit_code)) =
                (outcome.value.get("output"), outcome.value.get("exit_code"))
            {
                let mut output_str = output.as_str().unwrap_or("").to_string();
                if let Some((_, applied)) = &outcome.failed_limits {
                    output_str = format!("{output_str}\n{}", limits_note(applied));
                }
                let exit_code_i32 = process_exit_code(exit_code);
                Ok(VerifierDispatchOutcome::Executed(ShellExecution {
                    exit_code: Some(exit_code_i32),
                    output: output_str,
                }))
            } else {
                // A failed tool call comes back as a plain string that says what
                // failed; like any other failed tool call, its text is capped.
                let output = match outcome.value.as_str() {
                    Some(_) => unarchived_result_text(&outcome.value),
                    None => "verifier: unexpected tool output shape".into(),
                };
                Ok(VerifierDispatchOutcome::Executed(ShellExecution {
                    exit_code: None,
                    output,
                }))
            }
        }
        Err(e) => {
            // Execution error (spawn/timeout/etc)
            Ok(VerifierDispatchOutcome::Executed(ShellExecution {
                exit_code: None,
                output: format!("verifier error: {}", e),
            }))
        }
    }
}

/// Run a pipeline of rg (grep) and sd-style (find/replace) operations on `raw` in-process.
/// `ops` is a JSON array of `{"rg": "<pattern>"}` and/or `{"sd": ["<from>", "<to>"]}` items.
/// No subprocess, no shell injection surface — pure in-process regex, linear time, no backtracking.
///
/// `pub(crate)` because `turn/tests.rs` calls it directly via `use super::*`.
pub(crate) fn apply_parse_filter(raw: &str, ops: &serde_json::Value) -> String {
    let ops = match ops.as_array() {
        Some(a) => a,
        None => return raw.to_string(),
    };
    if ops.is_empty() {
        return raw.to_string();
    }

    let mut current = raw.to_string();

    for op in ops {
        if let Some(pattern) = op.get("rg").and_then(|v| v.as_str()) {
            struct LineCollector(Vec<String>);
            impl Sink for LineCollector {
                type Error = std::io::Error;
                fn matched(
                    &mut self,
                    _searcher: &Searcher,
                    mat: &SinkMatch<'_>,
                ) -> Result<bool, Self::Error> {
                    let line = String::from_utf8_lossy(mat.bytes()).into_owned();
                    self.0.push(line.trim_end_matches('\n').to_string());
                    Ok(true)
                }
            }
            current = match RegexMatcher::new(pattern) {
                Ok(matcher) => {
                    let mut collector = LineCollector(vec![]);
                    let _ =
                        Searcher::new().search_slice(&matcher, current.as_bytes(), &mut collector);
                    if collector.0.is_empty() {
                        "(no matches)".to_string()
                    } else {
                        collector.0.join("\n")
                    }
                }
                Err(e) => format!("[rg error: invalid pattern {:?}: {}]", pattern, e),
            };
        } else if let Some(sd_args) = op.get("sd").and_then(|v| v.as_array()) {
            // Use regex::bytes directly — the `sd` CLI crate is binary-only and has no lib API.
            let from = sd_args.first().and_then(|v| v.as_str()).unwrap_or("");
            let to = sd_args.get(1).and_then(|v| v.as_str()).unwrap_or("");
            current = match regex::bytes::RegexBuilder::new(from)
                .multi_line(true)
                .build()
            {
                Ok(re) => {
                    let replaced = re.replace_all(current.as_bytes(), to.as_bytes());
                    String::from_utf8_lossy(&replaced).into_owned()
                }
                Err(e) => format!("[sd error: invalid pattern {:?}: {}]", from, e),
            };
        }
    }

    current
}

/// Apply the post-tool pipeline to a single tool result.
/// Calls `post_tool` hooks first (they may rewrite the result), then runs the
/// in-memory output filter (`parse` regex ops or `curate_prompt` side-turn).
/// Mutates `exec.result` AND, if the output changed, emits a `Replace` event
/// targeting the original `ToolResult` event (`exec.log_event_id`) so retrace
/// reconstructs the filtered (not raw) version on replay.
///
/// Skip the Replace when `log_event_id` is empty (the error path produced no
/// event to target).
pub(super) async fn apply_output_filter(
    exec: &mut ToolExecResult,
    tc: &ToolCall,
    hooks: &[Box<dyn Hook>],
    emitter: &Recorder,
    ctx: &HookContext,
    model: &str,
    provider: Arc<dyn gait_provider::provider::Provider>,
) {
    // Post-tool hooks — ctx.tool_result is set by the caller to the original raw output
    for h in hooks {
        if let Some(new) = h.post_tool(ctx, emitter).await {
            exec.result.result = serde_json::Value::String(new);
        }
    }
    // Parse/curate filter — mutates the in-memory result.
    let result_str = exec
        .result
        .result
        .as_str()
        .map(|s| s.to_string())
        .unwrap_or_else(|| exec.result.result.to_string());
    if let Some(parse_ops) = tc.args.get("parse") {
        exec.result.result = serde_json::Value::String(apply_parse_filter(&result_str, parse_ops));
    } else if let Some(curate_prompt) = tc.args.get("curate_prompt").and_then(|v| v.as_str()) {
        let gd = ctx.gait_dir.clone();
        let cp = ctx.codebase.clone();
        let m = model.to_string();
        let prov = provider.clone();
        exec.result.result = Box::pin(async move {
            apply_curate_filter(&result_str, curate_prompt, &gd, &cp, &m, prov).await
        })
        .await;
    }

    let filtered = exec
        .result
        .result
        .as_str()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| exec.result.result.to_string());
    if filtered == ctx.tool_result {
        return;
    }
    exec.result.result = serde_json::Value::String(match exec.full_output.as_ref() {
        Some(full_output) => crate::tools::model_text_for_inline(&filtered, full_output),
        None => filtered,
    });

    // If any transform changed the result vs the original raw, emit a Replace so
    // retrace uses the filtered output on replay. Skip if log_event_id is empty
    // (error path) or the result is unchanged.
    if !exec.log_event_id.is_empty() {
        let new_output = exec
            .result
            .result
            .as_str()
            .map(|s| s.to_string())
            .unwrap_or_else(|| exec.result.result.to_string());
        let replacement = pb::Payload {
            kind: Some(pb::payload::Kind::ToolResult(pb::ToolResult {
                call_id: exec.result.tool_call_id.clone(),
                output: new_output,
                ..Default::default()
            })),
        };
        let _ = emitter.record(crate::proto::events::replace(
            exec.log_event_id.clone(),
            replacement,
            None,
        ));
    }
}

#[cfg(test)]
mod synapse_routing_tests {
    use super::*;
    use crate::types::{Tool, ToolAccess, ToolCall};
    use tempfile::tempdir;

    #[test]
    fn exit_code_survives_the_relay_float_conversion() {
        // The hand relays tool values as protobuf Values, which carry every
        // number as a float: a failing command's exit code arrives as 1.0.
        assert_eq!(process_exit_code(&serde_json::json!(1.0)), 1);
        assert_eq!(process_exit_code(&serde_json::json!(101)), 101);
        assert_eq!(process_exit_code(&serde_json::json!(-9.0)), -9);
    }

    struct TouchTool;
    #[async_trait::async_trait]
    impl Tool for TouchTool {
        fn name(&self) -> &str {
            "touch"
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
            _a: serde_json::Value,
            rec: &dyn crate::types::Rec,
        ) -> Result<serde_json::Value, crate::tools::ToolError> {
            rec.record(crate::proto::events::cwd("/from-tool"))
                .map_err(crate::tools::ToolError::Internal)?;
            Ok(serde_json::Value::String("ok".into()))
        }
        fn access(&self) -> ToolAccess {
            ToolAccess {
                reads: true,
                ..Default::default()
            }
        }
    }

    struct HugeOutputTool;
    #[async_trait::async_trait]
    impl Tool for HugeOutputTool {
        fn name(&self) -> &str {
            "huge_output"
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
            Ok(serde_json::Value::String(
                "line\n".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES),
            ))
        }
    }

    struct BrainFailedTool;
    #[async_trait::async_trait]
    impl Tool for BrainFailedTool {
        fn name(&self) -> &str {
            "brain_failed"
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
            Err(crate::tools::ToolError::Failed {
                model: serde_json::json!("seen by model"),
                error: "thrown".into(),
            })
        }
    }

    #[tokio::test]
    async fn raw_brain_tool_failure_uses_caller_presentation() {
        let recorder = crate::proto::Recorder::buffering();
        let model = execute_capability_raw(
            &BrainFailedTool,
            serde_json::json!({}),
            &recorder,
            None,
            crate::types::OutputPresentation::ModelPreview,
        )
        .await
        .unwrap();
        assert_eq!(model.value, serde_json::json!("seen by model"));

        let script = execute_capability_raw(
            &BrainFailedTool,
            serde_json::json!({}),
            &recorder,
            None,
            crate::types::OutputPresentation::CodemodeFull,
        )
        .await;
        let script_error = match script {
            Ok(_) => panic!("script failure unexpectedly succeeded"),
            Err(error) => error,
        };
        assert_eq!(script_error.to_string(), "thrown");
    }

    #[tokio::test]
    async fn world_tool_events_are_recorded_by_caller() {
        let dir = tempdir().unwrap();
        // Create session directory so the log file can be written.
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), "stest123")
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), "stest123", tx);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(TouchTool)];
        let tc = ToolCall {
            tool_call_id: "c1".into(),
            tool_name: "touch".into(),
            args: serde_json::json!({}),
        };

        let out = execute_tool_call(
            &tc,
            &tools,
            &rec,
            None,
            dir.path(),
            dir.path(),
            "stest123",
            None, // no relay in test
        )
        .await
        .unwrap();
        let result = out.result.result.as_str().unwrap();
        assert!(result.starts_with("ok\n\n[full output:"));
        assert_eq!(
            std::fs::read_to_string(out.full_output.as_ref().unwrap().path.clone()).unwrap(),
            "ok"
        );

        // The cwd event the tool emitted must be present in the real log.
        let log = std::fs::read_to_string(&rec.tx_path).unwrap();
        assert!(
            log.contains("/from-tool"),
            "tool-emitted event must be replayed into the log"
        );
        let call = log.find("\"toolCall\"").unwrap();
        let cwd = log.find("/from-tool").unwrap();
        let result = log.rfind("\"toolResult\"").unwrap();
        assert!(
            call < cwd && cwd < result,
            "durable event order was not ToolCall -> tool event -> ToolResult"
        );
    }

    #[tokio::test]
    async fn a_failed_relayed_call_still_records_the_hand_events() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);
        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let event = |body| {
                crate::proto::envelope::mint(
                    body,
                    None,
                    crate::proto::envelope::EventScope::Session,
                )
            };
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue("boom".into())),
                    }),
                    events: vec![event(crate::proto::events::sandbox_applied(
                        "active", None, None,
                    ))],
                    final_content: None,
                    whitelist_match_items: vec![pb::SandboxWhitelistMatchItem {
                        tool_name: "touch".into(),
                        resource: "touch".into(),
                        dimension: "read".into(),
                        pattern: "touch".into(),
                    }],
                    sandbox_denied: None,
                    is_error: Some(true),
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let recorder = crate::proto::Recorder::buffering();
        let result = execute_capability_raw(
            &TouchTool,
            serde_json::json!({}),
            &recorder,
            Some(&writer),
            crate::types::OutputPresentation::CodemodeFull,
        )
        .await;
        let err = match result {
            Ok(_) => panic!("failed relayed call unexpectedly succeeded"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("boom"));

        let events = recorder.take_buffer();
        assert!(events.iter().any(|event| {
            matches!(
                event.body,
                Some(pb::event::Body::Payload(pb::Payload {
                    kind: Some(pb::payload::Kind::SandboxApplied(_)),
                    ..
                }))
            )
        }));
        assert!(events.iter().any(|event| {
            matches!(
                event.body,
                Some(pb::event::Body::Payload(pb::Payload {
                    kind: Some(pb::payload::Kind::SandboxWhitelistMatch(_)),
                    ..
                }))
            )
        }));
    }

    /// Runs one shell-shaped call through a fake spine that answers with `result`
    /// and replays one `SandboxApplied` event of `enforcement` carrying `limits`.
    /// Returns the text the model sees and the durable log of the session.
    async fn shell_call_through_fake_spine(
        result: serde_json::Value,
        enforcement: &'static str,
        limits: Option<crate::limits::EnforcedLimits>,
    ) -> (String, Vec<pb::Event>) {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let dir = tempdir().unwrap();
        let id = "stest-sealed";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);
        let footer = format!(
            "[full output: {} (4 bytes)]",
            crate::session::live::outputs_dir(dir.path(), id)
                .join("tools")
                .join("boom.txt")
                .display()
        );
        let mut result = result;
        if let Some(output) = result.get_mut("output") {
            let text = format!("{}\n\n{footer}", output.as_str().unwrap_or_default());
            *output = serde_json::Value::String(text);
        }

        let (brain_read, spine_write_half) = tokio::io::duplex(64 * 1024);
        let (spine_read_half, brain_write) = tokio::io::duplex(64 * 1024);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);
        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(serde_json::from_value(result).unwrap()),
                    events: vec![crate::proto::envelope::mint(
                        crate::proto::events::sandbox_applied(enforcement, None, limits),
                        None,
                        crate::proto::envelope::EventScope::Session,
                    )],
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(TouchTool)];
        let tc = ToolCall {
            tool_call_id: "c1".into(),
            tool_name: "touch".into(),
            args: serde_json::json!({}),
        };
        let out = execute_tool_call(
            &tc,
            &tools,
            &rec,
            None,
            dir.path(),
            dir.path(),
            id,
            Some(&writer),
        )
        .await
        .unwrap();
        let log = crate::proto::wire::read_events(&rec.tx_path).unwrap();
        (out.result.result.as_str().unwrap().to_string(), log)
    }

    /// The `sandbox_event_id` the logged `ToolResult` carries, if any.
    fn logged_sandbox_event_id(log: &[pb::Event]) -> Option<String> {
        log.iter().find_map(|event| match &event.body {
            Some(pb::event::Body::Payload(pb::Payload {
                kind: Some(pb::payload::Kind::ToolResult(result)),
                ..
            })) => result
                .process
                .as_ref()
                .and_then(|process| process.sandbox_event_id.clone()),
            _ => None,
        })
    }

    /// The id of the logged `SandboxApplied` event.
    fn logged_sandbox_applied_id(log: &[pb::Event]) -> String {
        log.iter()
            .find(|event| {
                matches!(
                    event.body,
                    Some(pb::event::Body::Payload(pb::Payload {
                        kind: Some(pb::payload::Kind::SandboxApplied(_)),
                        ..
                    }))
                )
            })
            .expect("a SandboxApplied event is logged")
            .id
            .clone()
    }

    const LIMITS_LAST_LINE: &str =
        "The command failed. Gait can't tell whether the sandbox was the cause.";

    #[tokio::test]
    async fn a_failed_sealed_shell_result_states_its_limits() {
        let (text, log) = shell_call_through_fake_spine(
            serde_json::json!({"output": "boom", "exit_code": 1}),
            "active",
            None,
        )
        .await;
        assert!(text.starts_with("boom\n"), "got: {text}");
        assert!(text.contains("[sandbox] This command ran in a sandbox."));
        assert!(text.ends_with(LIMITS_LAST_LINE), "got: {text}");
        assert_eq!(
            logged_sandbox_event_id(&log),
            Some(logged_sandbox_applied_id(&log))
        );
    }

    #[tokio::test]
    async fn a_failing_command_under_filled_limits_states_each_limit() {
        let dir = tempdir().unwrap();
        let limits = crate::limits::EnforcedLimits {
            read_all: false,
            readable: vec![std::path::PathBuf::from("/usr")],
            writable: vec![dir.path().to_path_buf()],
            read_deny: vec![std::path::PathBuf::from("/secret")],
            write_deny: vec![std::path::PathBuf::from("/locked")],
            network: crate::limits::EnforcedNetwork::Off,
            listen: crate::limits::EnforcedListen::None,
            deny_ancestors_list_only: true,
        };
        let (text, log) = shell_call_through_fake_spine(
            serde_json::json!({"output": "boom", "exit_code": 1}),
            "active",
            Some(limits),
        )
        .await;
        let expected_tail = format!(
            "[sandbox] This command ran in a sandbox.\n\
             \x20 can write: {}\n\
             \x20 can read:  the above, plus /usr\n\
             \x20 cannot read or write: /secret\n\
             \x20 cannot write: /locked (unless listed above)\n\
             \x20 network:   off\n\
             \x20 local ports: cannot listen\n\
             \x20 also: nothing directly in a folder that leads to a blocked path can be made, removed or renamed\n\
             {LIMITS_LAST_LINE}",
            dir.path().display()
        );
        assert!(text.ends_with(&expected_tail), "got: {text}");
        assert_eq!(
            logged_sandbox_event_id(&log),
            Some(logged_sandbox_applied_id(&log))
        );
    }

    #[tokio::test]
    async fn a_successful_or_unsealed_shell_result_states_nothing() {
        for (exit_code, enforcement) in [(0, "noop"), (1, "noop")] {
            let (text, log) = shell_call_through_fake_spine(
                serde_json::json!({"output": "boom", "exit_code": exit_code}),
                enforcement,
                None,
            )
            .await;
            assert!(!text.contains("[sandbox]"), "got: {text}");
            assert!(!text.contains("Gait can't tell"), "got: {text}");
            assert_eq!(logged_sandbox_event_id(&log), None);
        }
    }

    #[tokio::test]
    async fn a_shell_call_refused_for_its_directory_states_nothing() {
        let (text, log) = shell_call_through_fake_spine(
            serde_json::json!({
                "output": "cd: no such directory: nope",
                "exit_code": 1,
                "not_run": true
            }),
            "active",
            None,
        )
        .await;
        assert!(!text.contains("[sandbox]"), "got: {text}");
        assert_eq!(logged_sandbox_event_id(&log), None);
    }

    #[tokio::test]
    async fn the_verifier_output_carries_the_note() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let dir = tempdir().unwrap();
        let id = "svg-note";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);
        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        let (brain_read, spine_write_half) = tokio::io::duplex(64 * 1024);
        let (spine_read_half, brain_write) = tokio::io::duplex(64 * 1024);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);
        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(
                        serde_json::from_value(serde_json::json!({
                            "output": "boom", "exit_code": 1
                        }))
                        .unwrap(),
                    ),
                    events: vec![crate::proto::envelope::mint(
                        crate::proto::events::sandbox_applied("active", None, None),
                        None,
                        crate::proto::envelope::EventScope::Session,
                    )],
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let outcome = dispatch_verifier(
            "printf boom; exit 1",
            &shell_tool as &dyn Tool,
            &rec,
            Some(&writer),
            &[],
            &[],
            true,
            &super::super::execute::DisabledClassifier,
            None,
            &mut 0u32,
            false,
        )
        .await
        .unwrap();

        match outcome {
            VerifierDispatchOutcome::Executed(execution) => {
                assert_eq!(execution.exit_code, Some(1));
                assert!(
                    execution.output.starts_with("boom\n"),
                    "{}",
                    execution.output
                );
                assert!(
                    execution.output.ends_with(LIMITS_LAST_LINE),
                    "{}",
                    execution.output
                );
            }
            other => panic!("expected Executed, got {:?}", other),
        }
    }

    struct FailingRec;
    impl crate::types::Rec for FailingRec {
        fn record(
            &self,
            _body: crate::proto::gait::log::v1::event::Body,
        ) -> anyhow::Result<crate::proto::gait::log::v1::Event> {
            Err(anyhow::anyhow!("simulated durable-write failure"))
        }
        fn publish_delta(&self, _content: String) {}
        fn spawn_process(&self, _argv: Vec<String>, _detached: bool) {}
        fn tx_path(&self) -> &std::path::Path {
            std::path::Path::new("/dev/null")
        }
    }

    #[tokio::test]
    async fn raw_runner_aborts_when_durable_event_recording_fails() {
        let result = execute_capability_raw(
            &TouchTool,
            serde_json::json!({}),
            &FailingRec,
            None,
            crate::types::OutputPresentation::ModelPreview,
        )
        .await;
        assert!(
            result.is_err(),
            "durable event recording failure must abort"
        );
    }

    struct ErrorTool;
    #[async_trait::async_trait]
    impl Tool for ErrorTool {
        fn name(&self) -> &str {
            "error_tool"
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
            Err(crate::tools::ToolError::Execute("probe failed".into()))
        }
    }

    struct ChosenErrorTool {
        kind: ChosenErrorKind,
        text: String,
    }

    enum ChosenErrorKind {
        Execute,
        InvalidParams,
        Internal,
    }

    #[async_trait::async_trait]
    impl Tool for ChosenErrorTool {
        fn name(&self) -> &str {
            "chosen_error"
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn parameters(&self) -> &serde_json::Value {
            static PARAMETERS: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            PARAMETERS.get_or_init(|| serde_json::json!({"type":"object"}))
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
            _rec: &dyn crate::types::Rec,
        ) -> Result<serde_json::Value, crate::tools::ToolError> {
            let error = match self.kind {
                ChosenErrorKind::Execute => crate::tools::ToolError::Execute(self.text.clone()),
                ChosenErrorKind::InvalidParams => {
                    crate::tools::ToolError::InvalidParams(self.text.clone())
                }
                ChosenErrorKind::Internal => {
                    crate::tools::ToolError::Internal(anyhow::anyhow!(self.text.clone()))
                }
            };
            Err(error)
        }
    }

    #[derive(Clone, Copy)]
    enum ArchiveReply {
        Archive,
        Failure,
        Closed,
    }

    async fn test_spine(
        gait_dir: std::path::PathBuf,
        session_id: String,
        reply: ArchiveReply,
    ) -> (
        crate::turn::nerve::NerveWriter,
        tokio::sync::mpsc::UnboundedReceiver<gait_proto::gait::sandbox::v1::signal::Body>,
    ) {
        use gait_proto::gait::sandbox::v1::{signal, Feedback};
        let (brain_read, spine_write) = tokio::io::duplex(8192);
        let (spine_read, brain_write) = tokio::io::duplex(8192);
        let (writer, handle) = crate::turn::nerve::start_nerve(brain_read, brain_write);
        let (seen_tx, seen_rx) = tokio::sync::mpsc::unbounded_channel();
        if matches!(reply, ArchiveReply::Closed) {
            drop(spine_read);
            drop(spine_write);
            drop(handle);
            return (writer, seen_rx);
        }
        tokio::spawn(async move {
            let _nerve_handle = handle;
            let mut reader = spine_read;
            let mut writer = spine_write;
            let request = crate::turn::nerve::read_signal(&mut reader).await.unwrap();
            let body = request.body.unwrap();
            seen_tx.send(body.clone()).unwrap();
            let signal::Body::ArchiveOutput(archive) = body else {
                panic!("test expected ArchiveOutput");
            };
            let result = match reply {
                ArchiveReply::Archive => {
                    let value = serde_json::to_value(archive.result.unwrap()).unwrap();
                    let (bounded, _) = crate::tools::ensure_archived_model_value(
                        value,
                        &gait_dir,
                        &session_id,
                        &archive.tool,
                    )
                    .unwrap();
                    serde_json::from_value(bounded).unwrap()
                }
                ArchiveReply::Failure => pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(
                        "failed to archive tool output: disk full".into(),
                    )),
                },
                ArchiveReply::Closed => unreachable!(),
            };
            let response = gait_proto::gait::sandbox::v1::Signal {
                corr_id: request.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(result),
                    ..Default::default()
                })),
            };
            crate::turn::nerve::write_signal(&mut writer, &response)
                .await
                .unwrap();
        });
        (writer, seen_rx)
    }

    fn large_error() -> String {
        format!(
            "HEAD {} TAIL",
            "filler ".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES * 3)
        )
    }

    fn expected_model_text(kind: &ChosenErrorKind, text: &str) -> String {
        match kind {
            ChosenErrorKind::InvalidParams => format!(
                "error: invalid arguments for `chosen_error`: {text} — fix the arguments to \
                 match the tool's parameter schema and retry"
            ),
            ChosenErrorKind::Execute | ChosenErrorKind::Internal => format!("error: {text}"),
        }
    }

    async fn call_chosen(
        kind: ChosenErrorKind,
        text: String,
        relay: Option<&crate::turn::nerve::NerveWriter>,
        gait_dir: &std::path::Path,
        approval: Option<String>,
        id: &str,
    ) -> (ToolExecResult, Vec<crate::proto::gait::log::v1::Event>) {
        let recorder = crate::proto::Recorder::buffering();
        let call = ToolCall {
            tool_call_id: id.into(),
            tool_name: "chosen_error".into(),
            args: serde_json::json!({}),
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            execute_tool_call(
                &call,
                &[Arc::new(ChosenErrorTool { kind, text })],
                &recorder,
                approval,
                gait_dir,
                gait_dir,
                id,
                relay,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let events = recorder.take_buffer();
        (result, events)
    }

    #[tokio::test]
    async fn a_large_brain_tool_error_is_archived_through_the_spine() {
        let root = tempdir().unwrap();
        for (index, (kind, text)) in [
            (ChosenErrorKind::Execute, large_error()),
            (ChosenErrorKind::InvalidParams, large_error()),
        ]
        .into_iter()
        .enumerate()
        {
            let session = format!("archive-{index}");
            let (writer, mut seen) = test_spine(
                root.path().to_path_buf(),
                session.clone(),
                ArchiveReply::Archive,
            )
            .await;
            let expected = expected_model_text(&kind, &text);
            let (result, events) =
                call_chosen(kind, text, Some(&writer), root.path(), None, &session).await;
            let output = result.result.result.as_str().unwrap();
            assert!(
                output.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES,
                "length {}",
                output.len()
            );
            assert!(output.starts_with("[Tool output truncated by Gait: original was "));
            assert!(output.contains("\n\nerror:"));
            assert!(output.contains("HEAD") && output.contains("TAIL"));
            assert!(result.full_output.is_some());
            let full = result.full_output.unwrap();
            assert_eq!(std::fs::read_to_string(full.path).unwrap(), expected);
            assert!(output.ends_with(']'));
            assert!(seen.recv().await.is_some());
            assert!(seen.try_recv().is_err());
            assert!(events.iter().any(|event| {
                matches!(
                    crate::turn::event_kind(event),
                    Some(crate::proto::gait::log::v1::payload::Kind::ToolResult(result))
                        if result.output == output
                )
            }));
        }
    }

    #[tokio::test]
    async fn a_brain_tool_error_within_the_limit_is_unchanged() {
        let root = tempdir().unwrap();
        for (index, text) in vec![
            "short".to_string(),
            "x".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES - "error: ".len()),
        ]
        .into_iter()
        .enumerate()
        {
            let (writer, mut seen) = test_spine(
                root.path().to_path_buf(),
                format!("small-{index}"),
                ArchiveReply::Archive,
            )
            .await;
            let (result, _events) = call_chosen(
                ChosenErrorKind::Execute,
                text.clone(),
                Some(&writer),
                root.path(),
                None,
                &format!("small-{index}"),
            )
            .await;
            assert_eq!(
                result.result.result.as_str().unwrap(),
                format!("error: {text}")
            );
            assert!(result.full_output.is_none());
            assert!(seen.try_recv().is_err());
        }
        let text = "x".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES - "error: ".len() + 1);
        let (writer, mut seen) = test_spine(
            root.path().to_path_buf(),
            "small-large".into(),
            ArchiveReply::Archive,
        )
        .await;
        let (result, _events) = call_chosen(
            ChosenErrorKind::Execute,
            text,
            Some(&writer),
            root.path(),
            None,
            "small-large",
        )
        .await;
        assert!(result.full_output.is_some());
        assert!(seen.recv().await.is_some());
        assert!(seen.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_large_transport_failure_stays_local() {
        let root = tempdir().unwrap();
        let text = large_error();
        let expected = format!("error: internal tool error: {text}");
        let (writer, mut seen) = test_spine(
            root.path().to_path_buf(),
            "transport".into(),
            ArchiveReply::Archive,
        )
        .await;
        let (result, _events) = call_chosen(
            ChosenErrorKind::Internal,
            text,
            Some(&writer),
            root.path(),
            None,
            "transport",
        )
        .await;
        assert_eq!(result.result.result.as_str().unwrap(), expected);
        assert!(result.full_output.is_none());
        assert!(seen.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_failed_error_archive_gives_a_bounded_text() {
        let root = tempdir().unwrap();
        for (index, approval) in [None, Some("[User approved once.]".into())]
            .into_iter()
            .enumerate()
        {
            let (writer, mut seen) = test_spine(
                root.path().to_path_buf(),
                format!("fail-{index}"),
                ArchiveReply::Failure,
            )
            .await;
            let (result, _events) = call_chosen(
                ChosenErrorKind::Execute,
                large_error(),
                Some(&writer),
                root.path(),
                approval.clone(),
                &format!("fail-{index}"),
            )
            .await;
            let output = result.result.result.as_str().unwrap();
            assert!(
                output.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES,
                "length {}",
                output.len()
            );
            assert!(output.contains("HEAD") && output.contains("TAIL"));
            if let Some(prefix) = approval {
                assert!(output.starts_with(&prefix));
            }
            assert!(result.full_output.is_none());
            assert!(seen.recv().await.is_some());
        }
        let (writer, _seen) = test_spine(
            root.path().to_path_buf(),
            "closed".into(),
            ArchiveReply::Closed,
        )
        .await;
        let (result, _events) = call_chosen(
            ChosenErrorKind::Execute,
            large_error(),
            Some(&writer),
            root.path(),
            None,
            "closed",
        )
        .await;
        let output = result.result.result.as_str().unwrap();
        assert!(
            output.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES,
            "length {}",
            output.len()
        );
        assert!(output.contains("HEAD") && output.contains("TAIL"));
        assert!(result.full_output.is_none());
    }

    #[tokio::test]
    async fn a_failed_local_error_archive_gives_a_bounded_text() {
        let root = tempdir().unwrap();
        let file = root.path().join("not-a-directory");
        std::fs::write(&file, "x").unwrap();
        let (result, _events) = call_chosen(
            ChosenErrorKind::Execute,
            large_error(),
            None,
            &file,
            None,
            "local-fail",
        )
        .await;
        let output = result.result.result.as_str().unwrap();
        assert!(
            output.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES,
            "length {}",
            output.len()
        );
        assert!(output.contains("HEAD") && output.contains("TAIL"));
    }

    #[tokio::test]
    async fn a_small_error_without_a_relay_keeps_its_footer() {
        let root = tempdir().unwrap();
        let (result, _events) = call_chosen(
            ChosenErrorKind::Execute,
            "short".into(),
            None,
            root.path(),
            None,
            "small-local",
        )
        .await;
        let output = result.result.result.as_str().unwrap();
        assert!(output.starts_with("error: short\n\n[full output: "));
        assert!(result.full_output.is_some());
    }

    struct NamedTool {
        name: &'static str,
        value: &'static str,
    }
    #[async_trait::async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.name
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
            Ok(serde_json::Value::String(self.value.into()))
        }
    }

    #[tokio::test]
    async fn baseline_outer_error_metadata_and_unknown_tool_contract() {
        let dir = tempdir().unwrap();
        let id = "scontract1";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);
        let unknown = execute_tool_call(
            &ToolCall {
                tool_call_id: "unknown".into(),
                tool_name: "missing".into(),
                args: serde_json::json!({}),
            },
            &[],
            &rec,
            None,
            dir.path(),
            dir.path(),
            id,
            None,
        )
        .await
        .unwrap();
        assert!(unknown
            .result
            .result
            .as_str()
            .unwrap()
            .starts_with("unknown tool: missing"));
        let known = execute_tool_call(
            &ToolCall {
                tool_call_id: "error".into(),
                tool_name: "error_tool".into(),
                args: serde_json::json!({}),
            },
            &[Arc::new(ErrorTool)],
            &rec,
            None,
            dir.path(),
            dir.path(),
            id,
            None,
        )
        .await
        .unwrap();
        assert!(known
            .result
            .result
            .as_str()
            .unwrap()
            .starts_with("error: probe failed"));
        let events = crate::session::log::read_events(&rec.tx_path).unwrap();
        let unknown_result = events
            .iter()
            .find_map(|e| match crate::turn::event_kind(e) {
                Some(crate::proto::gait::log::v1::payload::Kind::ToolResult(r))
                    if r.call_id == "unknown" =>
                {
                    Some(r)
                }
                _ => None,
            })
            .unwrap();
        assert!(unknown_result.duration.is_none() && unknown_result.process.is_none());
        let known_result = events
            .iter()
            .find_map(|e| match crate::turn::event_kind(e) {
                Some(crate::proto::gait::log::v1::payload::Kind::ToolResult(r))
                    if r.call_id == "error" =>
                {
                    Some(r)
                }
                _ => None,
            })
            .unwrap();
        assert!(known_result.duration.is_some() && known_result.process.is_none());
    }

    #[tokio::test]
    async fn baseline_zero_tools_and_duplicate_name_resolution() {
        let dir = tempdir().unwrap();
        let id = "sduplicate1";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);
        let tc = ToolCall {
            tool_call_id: "empty".into(),
            tool_name: "same".into(),
            args: serde_json::json!({}),
        };
        let empty = execute_tool_call(&tc, &[], &rec, None, dir.path(), dir.path(), id, None)
            .await
            .unwrap();
        assert!(empty
            .result
            .result
            .as_str()
            .unwrap()
            .starts_with("unknown tool: same"));
        let first: Arc<dyn Tool> = Arc::new(NamedTool {
            name: "same",
            value: "first",
        });
        let second: Arc<dyn Tool> = Arc::new(NamedTool {
            name: "same",
            value: "second",
        });
        let outer = execute_tool_call(
            &tc,
            &[
                Arc::new(NamedTool {
                    name: "same",
                    value: "first",
                }),
                Arc::new(NamedTool {
                    name: "same",
                    value: "second",
                }),
            ],
            &rec,
            None,
            dir.path(),
            dir.path(),
            id,
            None,
        )
        .await
        .unwrap();
        assert!(outer.result.result.as_str().unwrap().starts_with("first"));
        let dispatcher = crate::turn::capabilities::CapabilityDispatcher::new(
            vec![first, second],
            Vec::new(),
            std::collections::HashMap::new(),
            std::iter::empty::<String>(),
            None,
            Vec::new(),
        );
        let nested = dispatcher
            .invoke(
                crate::turn::capabilities::CapabilityInvocation {
                    address: crate::turn::capabilities::CapabilityAddress::Native {
                        tool: "same".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();
        assert_eq!(nested, serde_json::json!("second"));
    }

    // ── Verified Goal Dispatch Tests ───────────────────────────────────────

    #[tokio::test]
    async fn verified_goal_auto_approved_runs_through_synapse() {
        let dir = tempdir().unwrap();
        let id = "svg-auto-1";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);

        // Build a minimal shell tool
        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        // In auto mode with no deny list, the verifier should execute
        let outcome = dispatch_verifier(
            "printf ready",
            &shell_tool as &dyn Tool,
            &rec,
            None,
            &[],  // effective_allow
            &[],  // deny
            true, // auto
            &super::super::execute::DisabledClassifier,
            None,
            &mut 0u32,
            false,
        )
        .await
        .unwrap();

        match outcome {
            VerifierDispatchOutcome::Executed(execution) => {
                assert_eq!(execution.exit_code, Some(0));
                assert!(execution.output.contains("ready"));
            }
            other => panic!("expected Executed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn verified_goal_deny_is_not_a_prompt() {
        let dir = tempdir().unwrap();
        let id = "svg-deny-1";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);

        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        // In supervised mode with shell denied, must stay a deny: no prompt, no run
        let outcome = dispatch_verifier(
            "printf test",
            &shell_tool as &dyn Tool,
            &rec,
            None,
            &[],                      // effective_allow
            &["shell:*".to_string()], // deny shell:*
            false,                    // not auto
            &super::super::execute::DisabledClassifier,
            None,
            &mut 0u32,
            false,
        )
        .await
        .unwrap();

        assert!(
            matches!(outcome, VerifierDispatchOutcome::Denied(_)),
            "expected Denied, got {outcome:?}"
        );
        match outcome {
            VerifierDispatchOutcome::Denied(reason) => {
                assert!(
                    reason.contains("shell"),
                    "denial reason should mention the deny pattern: {reason}"
                );
            }
            other => panic!("expected Denied, got {other:?}"),
        }
    }

    /// Test-only fake classifier: fixed risk scores, counts calls.
    struct CountingClassifier {
        scores: gait_provider::classify::RiskScores,
        calls: std::sync::Mutex<u32>,
    }
    impl CountingClassifier {
        fn approving() -> Self {
            Self {
                scores: gait_provider::classify::RiskScores {
                    confidentiality_risk: 0.02,
                    integrity_risk: 0.01,
                    availability_risk: 0.01,
                },
                calls: std::sync::Mutex::new(0),
            }
        }
        fn denying() -> Self {
            Self {
                scores: gait_provider::classify::RiskScores {
                    confidentiality_risk: 0.02,
                    integrity_risk: 0.87,
                    availability_risk: 0.01,
                },
                calls: std::sync::Mutex::new(0),
            }
        }
    }
    #[async_trait::async_trait]
    impl super::super::execute::Classifier for CountingClassifier {
        async fn classify(
            &self,
            _inference: &str,
            _state: &str,
        ) -> Result<gait_provider::classify::RiskScores, gait_provider::classify::ClassifyError>
        {
            *self.calls.lock().unwrap() += 1;
            Ok(gait_provider::classify::RiskScores {
                confidentiality_risk: self.scores.confidentiality_risk,
                integrity_risk: self.scores.integrity_risk,
                availability_risk: self.scores.availability_risk,
            })
        }
    }

    #[tokio::test]
    async fn verified_goal_gated_call_consults_the_classifier_and_denies_high_risk() {
        let dir = tempdir().unwrap();
        let id = "svg-classify-deny";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);

        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        let classifier = CountingClassifier::denying();
        let policy = pb::ClassifyPolicy {
            inference: "fake".into(),
            risk_threshold: 0.3,
            max_consecutive_denials: 3,
        };

        let outcome = dispatch_verifier(
            "printf ready",
            &shell_tool as &dyn Tool,
            &rec,
            None,
            &[], // effective_allow
            &[], // deny
            false,
            &classifier,
            Some(&policy),
            &mut 0u32,
            false,
        )
        .await
        .unwrap();

        assert!(
            *classifier.calls.lock().unwrap() >= 1,
            "classifier must be consulted for a gated call"
        );
        assert!(
            matches!(outcome, VerifierDispatchOutcome::Denied(_)),
            "expected Denied, got {outcome:?}"
        );
    }

    #[tokio::test]
    async fn verified_goal_gated_call_classifier_approval_executes() {
        let dir = tempdir().unwrap();
        let id = "svg-classify-approve";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);

        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        let classifier = CountingClassifier::approving();
        let policy = pb::ClassifyPolicy {
            inference: "fake".into(),
            risk_threshold: 0.3,
            max_consecutive_denials: 3,
        };

        let outcome = dispatch_verifier(
            "printf ready",
            &shell_tool as &dyn Tool,
            &rec,
            None,
            &[], // effective_allow
            &[], // deny
            false,
            &classifier,
            Some(&policy),
            &mut 0u32,
            false,
        )
        .await
        .unwrap();

        assert_eq!(*classifier.calls.lock().unwrap(), 1);
        match outcome {
            VerifierDispatchOutcome::Executed(execution) => {
                assert_eq!(execution.exit_code, Some(0));
            }
            other => panic!("expected Executed, got {:?}", other),
        }
    }

    async fn verifier_output_for_failed_hand(text: String) -> String {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let dir = tempdir().unwrap();
        let id = "svg-hand-error";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);

        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        let (brain_read, spine_write_half) = tokio::io::duplex(64 * 1024);
        let (spine_read_half, brain_write) = tokio::io::duplex(64 * 1024);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);
        let task = tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            while let Ok(signal) = nerve::read_signal(&mut r).await {
                let Some(signal::Body::Impulse(_)) = signal.body else {
                    continue;
                };
                let response = gait_proto::gait::sandbox::v1::Signal {
                    corr_id: signal.corr_id,
                    body: Some(signal::Body::Feedback(Feedback {
                        result: Some(pbjson_types::Value {
                            kind: Some(pbjson_types::value::Kind::StringValue(text.clone())),
                        }),
                        events: vec![],
                        final_content: None,
                        whitelist_match_items: vec![],
                        sandbox_denied: None,
                        is_error: None,
                    })),
                };
                if nerve::write_signal(&mut w, &response).await.is_err() {
                    break;
                }
            }
        });

        let outcome = dispatch_verifier(
            "printf ready",
            &shell_tool as &dyn Tool,
            &rec,
            Some(&writer),
            &[],
            &[],
            true,
            &super::super::execute::DisabledClassifier,
            None,
            &mut 0u32,
            false,
        )
        .await
        .unwrap();
        task.abort();

        match outcome {
            VerifierDispatchOutcome::Executed(execution) => {
                assert_eq!(execution.exit_code, None);
                execution.output
            }
            other => panic!("expected Executed, got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verified_goal_keeps_the_text_of_a_failed_hand_call() {
        let text =
            "hand error: error[gait.config.invalid]: gait.jsonc parse error in /x/gait.jsonc: boom"
                .to_string();
        let output = verifier_output_for_failed_hand(text.clone()).await;
        assert_eq!(output, text);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn verified_goal_caps_the_text_of_a_failed_hand_call() {
        let text = format!("hand crashed: {}", "x".repeat(5000));
        let output = verifier_output_for_failed_hand(text.clone()).await;
        let expected = format!("{}...", text.chars().take(600).collect::<String>());
        assert_eq!(output, expected);
    }

    #[tokio::test]
    async fn verified_goal_nonzero_exit_preserved() {
        let dir = tempdir().unwrap();
        let id = "svg-exit-1";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), id, tx);

        let shell_tool = crate::tools::ShellTool::new(crate::tools::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            id.to_string(),
        ));

        // Run a command that exits with a nonzero code
        let outcome = dispatch_verifier(
            "printf failed; exit 7",
            &shell_tool as &dyn Tool,
            &rec,
            None,
            &[],  // effective_allow
            &[],  // deny
            true, // auto
            &super::super::execute::DisabledClassifier,
            None,
            &mut 0u32,
            false,
        )
        .await
        .unwrap();

        match outcome {
            VerifierDispatchOutcome::Executed(execution) => {
                assert_eq!(execution.exit_code, Some(7));
                assert!(execution.output.contains("failed"));
            }
            other => panic!("expected Executed, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn shared_output_boundary_applies_before_model_and_log() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), "sbound1")
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), "sbound1", tx);
        let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(HugeOutputTool)];
        let tc = ToolCall {
            tool_call_id: "c-bound".into(),
            tool_name: "huge_output".into(),
            args: serde_json::json!({}),
        };

        let out = execute_tool_call(
            &tc,
            &tools,
            &rec,
            None,
            dir.path(),
            dir.path(),
            "sbound1",
            None,
        )
        .await
        .unwrap();
        let model_output = out.result.result.as_str().unwrap();
        assert!(model_output.contains("Tool output truncated by Gait"));
        assert!(model_output.contains("[full output:"));
        assert!(model_output.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        assert_eq!(
            std::fs::read_to_string(&out.full_output.as_ref().unwrap().path).unwrap(),
            "line\n".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES)
        );

        let log = std::fs::read_to_string(&rec.tx_path).unwrap();
        assert!(log.contains("Tool output truncated by Gait"));
        assert!(!log.contains(&"line\\n".repeat(crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES)));
    }

    #[test]
    fn failed_execution_is_durable_and_retraces_as_a_pair() {
        let dir = tempdir().unwrap();
        let session_id = "serror1";
        std::fs::create_dir_all(
            crate::session::live::log_path(dir.path(), session_id)
                .parent()
                .unwrap(),
        )
        .unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let rec = crate::proto::Recorder::for_session(dir.path(), session_id, tx);
        let tc = ToolCall {
            tool_call_id: "c-error".into(),
            tool_name: "spawn_agent".into(),
            args: serde_json::json!({"task": "check"}),
        };
        rec.record(events::tool_call(
            tc.tool_call_id.clone(),
            tc.tool_name.clone(),
            &tc.args,
        ))
        .unwrap();

        let result = error_tool_result(
            &tc,
            anyhow::anyhow!("relayed result missing its archive reference"),
            &rec,
        )
        .unwrap();
        assert!(!result.log_event_id.is_empty());

        let events = crate::session::log::read_events(&rec.tx_path).unwrap();
        let messages = crate::session::retrace::messages(&events).unwrap();
        let call_is_present = messages.iter().any(|message| {
            matches!(
                message,
                crate::types::Message::Assistant {
                    content: crate::types::AssistantContent::Parts(parts),
                    ..
                } if parts.iter().any(|part| matches!(
                    part,
                    crate::types::AssistantPart::ToolCall(call)
                        if call.tool_call_id == tc.tool_call_id
                ))
            )
        });
        let result_is_present = messages.iter().any(|message| {
            matches!(
                message,
                crate::types::Message::ToolResult { content, .. }
                    if content.iter().any(|item|
                        item.tool_call_id == tc.tool_call_id
                            && item.result.as_str().is_some_and(|text|
                                text.contains("relayed result missing its archive reference")
                            )
                    )
            )
        });
        assert!(
            call_is_present && result_is_present,
            "messages: {messages:?}"
        );
    }
}

#[cfg(test)]
mod unarchived_text_tests {
    use super::unarchived_result_text;
    use serde_json::json;

    #[test]
    fn a_hand_failure_string_is_reported_whole() {
        assert_eq!(
            unarchived_result_text(&json!("hand error: seal failed: EPERM")),
            "hand error: seal failed: EPERM"
        );
    }

    #[test]
    fn an_output_field_is_read_and_long_text_is_cut() {
        let long = "x".repeat(2000);
        let text = unarchived_result_text(&json!({ "output": long }));
        assert_eq!(text.chars().count(), 603);
        assert!(text.ends_with("..."));
    }

    #[test]
    fn a_non_text_value_is_shown_as_json() {
        assert_eq!(unarchived_result_text(&json!({"a": 1})), r#"{"a":1}"#);
    }
}

#[cfg(test)]
mod spine_routing_tests {
    use super::runs_in_spine;

    #[test]
    fn spine_run_tools_are_routed_through_the_spine() {
        for name in [
            "spawn_agent",
            "run_workflow",
            message_attestation::SEND_MESSAGE_TOOL,
        ] {
            assert!(
                runs_in_spine(name),
                "{name} must be fired through the spine, not run in the brain"
            );
        }
        for name in ["read", "shell", "structured_done", "clarify"] {
            assert!(!runs_in_spine(name), "{name} is not a spine-run tool");
        }
    }
}

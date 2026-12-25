//! Crash-resume handling.
//!
//! **Why this doesn't take `&TurnEnv`:** `TurnEnv` is constructed once, after
//! the pre_turn hook loop, because its `system_prompt` field borrows the
//! `system_prompt` local *after* hooks have possibly replaced it (`system_prompt
//! = new_sp`). This phase runs *before* that hook loop (preserving the current
//! event order in the transcript — moving it later would reorder the emitted
//! events, which the "byte-identical transcript" constraint forbids). Since
//! `apply_if_pending` doesn't need `system_prompt` at all, it takes the
//! specific borrows it needs directly rather than forcing an early, separate
//! `TurnEnv` construction into existence.

use crate::proto::gait::log::v1::{payload, Event};
use crate::proto::{events, Recorder};
use crate::session::Ingestor;

use super::event_kind;
use super::state::TurnState;

/// Detects one kind of "continue without a new user turn" resume:
/// **Crash resume** — any `ToolCall` in the log has no matching
///    `ToolResult` yet: gait exited (kill/crash) between recording the
///    intent to call a tool and recording its outcome. This is NEVER
///    re-executed blindly — tools aren't guaranteed idempotent (a shell
///    command or file edit could double-apply) — instead a synthetic
///    failure `ToolResult` is recorded so the model sees the call as failed
///    and can decide whether to retry.
///
///    This must scan the *whole* log, not just the last event: parallel
///    tool calls run concurrently (`turn/execute.rs`), so a crash mid-batch
///    can leave the log as `call_A, call_B, result_A` — the last event is a
///    `ToolResult`, but `call_B` is still dangling. Left unresolved, the
///    fold (`retrace::messages`) would emit an assistant message with
///    `tool_use` for both A and B while the tool-result message only
///    covers A, which providers reject as a malformed message ("tool call
///    result does not follow tool call").
///
/// This rebuilds `state.messages` from the resulting log — all without
/// an extra LLM round-trip.
///
/// When there is nothing to resume, falls back to the normal path: fold the
/// log into `state.messages` and build this turn's `state.turn_ctx`.
///
/// `pre_events` is the caller's already-fetched event snapshot (avoids a
/// redundant `ingestor.events()` call — the caller needs it anyway to compute
/// `current_turn`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_if_pending(
    pre_events: &[Event],
    ingestor: &Ingestor,
    emitter: &Recorder,
    state: &mut TurnState,
    codebase_hash: &str,
    dirty_files: &[String],
    processes: &[(String, i32, bool, String)],
) -> anyhow::Result<()> {
    let did_resume = if let Some(dangling_ids) = dangling_tool_call_ids(pre_events) {
        // Crash resume: one or more ToolCalls in the log have no matching
        // ToolResult — gait exited between recording the intent and
        // recording the outcome (possibly mid-parallel-batch, see the
        // doc comment above). Synthesize a failure result for each so the
        // model never sees a dangling tool_use with no result.
        for call_id in dangling_ids {
            let output = "interrupted: gait exited before this tool call finished — the result is unknown; retry if the task still needs it."
                .to_string();
            emitter.record(events::tool_result(call_id, output, None, None))?;
        }
        let events_after = ingestor.events()?;
        state.messages = crate::session::retrace::messages(&events_after)?;
        true
    } else {
        false
    };

    if !did_resume {
        // The input event (user_turn / reply) is appended by the caller before the
        // turn (Phase 4 Option A); here we only fold the log into messages.
        let events = ingestor.events()?;
        state.messages = crate::session::retrace::messages(&events)?;
        // turn_ctx is prepended to `outgoing` INSIDE the step loop (Task 5, plan §5d)
        // so that pre_step mutations logged on this turn land in the transcript alongside
        // a fresh turn_ctx for THIS step, not the prior turn's.
        state.turn_ctx = Some(super::prompt::build_turn_context(
            codebase_hash,
            dirty_files,
            processes,
        ));
    }

    Ok(())
}

/// Scan the whole event log for `ToolCall`s with no matching `ToolResult`,
/// preserving call order. Returns `None` if there are none (nothing to
/// crash-resume); `Some(vec![...])` (possibly with more than one id) if any
/// dangling calls are found — the caller synthesizes a failure result for
/// each so no `tool_use` is ever left without a result.
fn dangling_tool_call_ids(events: &[Event]) -> Option<Vec<String>> {
    let mut pending: Vec<String> = Vec::new();
    for event in events {
        match event_kind(event) {
            Some(payload::Kind::ToolCall(tc)) => pending.push(tc.call_id.clone()),
            Some(payload::Kind::ToolResult(tr)) => pending.retain(|id| id != &tr.call_id),
            _ => {}
        }
    }
    if pending.is_empty() {
        None
    } else {
        Some(pending)
    }
}

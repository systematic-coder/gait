//! One LLM streaming step — Stage 4 / Task 16.
//!
//! Owns the eager-connect + chunk-accumulation portion of the step loop:
//! calls `provider.stream(...)`, races the connect against cancellation,
//! then drains the resulting chunk stream into a [`StepYield`].
//!
//! **Risk (per plan-01 §Task 16, preserved exactly):** does not reorder
//! message-reconstruction relative to the caller (that already happened
//! before this is called), and does not move any `.await` across a
//! cancellation check — the two `tokio::select!` cancel races (connect, and
//! per-chunk) are reproduced verbatim, in the same order, with the same
//! `biased;` priority.
//!
//! Connect cancellation returns an empty [`StepYield`] so the caller's normal
//! post-step cancellation check records a cancelled turn. All other failure
//! modes here (the `ProviderError` stream-error variants and the generic
//! stream-error catch-all) collapse to `Err(anyhow::Error)`.
//! The *separate* post-stream cancellation check (Esc pressed while the
//! step's tool-call events were still being processed) is NOT this
//! function's concern — the driver checks that itself, immediately after
//! calling `run_step`, since it must produce `StepOutcome::Cancelled`, not
//! `Fail`.

use futures_util::StreamExt;

use crate::types::{Message, ToolCall};
use gait_provider::provider::StreamChunk;

use super::state::{TurnEnv, TurnState};

/// Resolves when the cancellation token is cancelled; never resolves if no token.
async fn cancel_token_fut(token: Option<&tokio_util::sync::CancellationToken>) {
    match token {
        Some(t) => t.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Everything one step's LLM stream produced, for the driver to hand to the
/// tool-execution phase.
pub(crate) struct StepYield {
    pub step_text: String,
    pub step_tool_calls: Vec<ToolCall>,
    /// Model text that arrived *after* a tool call completed mid-stream —
    /// flushed as deltas once the tool-execution phase is done with this step.
    pub post_tool_text: Vec<String>,
    pub step_thinking_text: String,
    pub step_thinking_signature: String,
    /// True when a `CutOff` chunk arrived: the reply stopped at the output limit.
    pub cut_off: bool,
}

/// A reply that stopped at the model's output limit.
#[derive(Debug, coded_error::CodedError)]
#[coded(namespace = "gait.reply")]
pub enum Error {
    #[coded(code = "cut_off", class = Infrastructure)]
    CutOff,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CutOff => {
                write!(f, "the reply was cut off at the model's output limit")
            }
        }
    }
}

impl std::error::Error for Error {}

/// Runs one LLM streaming step: eager-connect (racing cancellation), then
/// drains chunks until `StreamChunk::Done` or the stream closes.
///
/// `state.total_usage` is updated in place as `StepUsage` chunks arrive —
/// this is the one piece of `TurnState` this phase mutates directly rather
/// than returning via `StepYield`.
pub(crate) async fn run_step(
    env: &TurnEnv<'_>,
    state: &mut TurnState,
    outgoing: &[Message],
    session_state_body: &str,
) -> anyhow::Result<StepYield> {
    // The eager-connect phase (Task 3): this `.await` performs the HTTP POST and
    // returns a classified `ProviderError` if anything failed before the first
    // byte. We must still Esc-cancel from here, so wrap it in the same
    // cancel-select the loop below uses.
    let stream_fut = gait_provider::telemetry::with_call(
        gait_provider::telemetry::CallContext {
            session_id: env.session_id.to_owned(),
            turn_id: std::env::var(crate::trace::TURN_ID_ENV).unwrap_or_default(),
            model: env.model.to_owned(),
            inference: env.inference.to_owned(),
            reasoning_effort: env
                .llm_params
                .openai
                .as_ref()
                .and_then(|o| o.reasoning_effort.clone())
                .unwrap_or_default(),
        },
        env.provider.stream(
            env.system_prompt,
            outgoing,
            &state.tools,
            env.llm_params,
            Some(session_state_body),
        ),
    );
    let mut chunk_stream = tokio::select! {
        biased;
        _ = cancel_token_fut(env.cancel) => {
            return Ok(StepYield {
                step_text: String::new(),
                step_tool_calls: vec![],
                post_tool_text: vec![],
                step_thinking_text: String::new(),
                step_thinking_signature: String::new(),
                cut_off: false,
            });
        }
        // The coded error rides along, so a connect-phase 429 that exhausts its
        // retries reaches the turn's error record as `gait.provider.rate_limit`.
        res = stream_fut => res.map_err(|e| coded_error::attach(anyhow::anyhow!("provider error: {e}"), &e))?,
    };

    let mut step_text = String::new();
    let mut step_tool_calls: Vec<ToolCall> = vec![];
    let mut post_tool_text: Vec<String> = vec![];
    let mut seen_tool_complete = false;
    let mut seen_first_content = false;
    let mut step_thinking_text = String::new();
    let mut step_thinking_signature = String::new();
    let mut cut_off = false;
    loop {
        let chunk_opt = tokio::select! {
            biased;
            _ = cancel_token_fut(env.cancel) => None,
            chunk = chunk_stream.next()   => chunk,
        };
        let Some(chunk_result) = chunk_opt else { break };
        let chunk = match chunk_result {
            Ok(c) => c,
            Err(
                e @ gait_provider::provider::ProviderError::StreamIncomplete { received_bytes },
            ) => {
                // Task 6: transport_error observability — v1 uses log::warn!
                // A structured recorder event can follow once transport errors
                // are promoted to first-class proto events.
                #[allow(clippy::print_stderr)]
                // tracked debt: sealed-brain stderr bypasses the Nerve/event channel — see docs/superpowers/plans/2026-07-05-repl-stderr-race-fix.md
                {
                    crate::err_line!(
                        "[gait] transport_error kind=stream_incomplete received_bytes={received_bytes}"
                    );
                }
                return Err(coded_error::attach(
                    anyhow::anyhow!("stream incomplete after {received_bytes} bytes"),
                    &e,
                ));
            }
            Err(e @ gait_provider::provider::ProviderError::Timeout { phase }) => {
                #[allow(clippy::print_stderr)]
                // tracked debt: sealed-brain stderr bypasses the Nerve/event channel — see docs/superpowers/plans/2026-07-05-repl-stderr-race-fix.md
                {
                    crate::err_line!("[gait] transport_error kind=timeout phase={phase:?}");
                }
                return Err(coded_error::attach(
                    anyhow::anyhow!("stream timeout in phase {phase:?}"),
                    &e,
                ));
            }
            Err(e @ gait_provider::provider::ProviderError::Overloaded) => {
                #[allow(clippy::print_stderr)]
                // tracked debt: sealed-brain stderr bypasses the Nerve/event channel — see docs/superpowers/plans/2026-07-05-repl-stderr-race-fix.md
                {
                    crate::err_line!("[gait] transport_error kind=overloaded");
                }
                return Err(coded_error::attach(
                    anyhow::anyhow!("provider overloaded"),
                    &e,
                ));
            }
            Err(e) => {
                return Err(coded_error::attach(
                    anyhow::anyhow!("stream error: {}", e),
                    &e,
                ))
            }
        };
        match chunk {
            StreamChunk::Text(t) => {
                if !seen_first_content {
                    crate::diagnostic::set_phase(crate::diagnostic::Phase::Streaming);
                    seen_first_content = true;
                }
                if seen_tool_complete {
                    post_tool_text.push(t.clone());
                }
                // Stream ALL assistant text live, pre- and post-tool. The pre-tool
                // `else { publish_delta }` branch was dropped in c13b565's stream.rs
                // extraction (which claimed "preserved exactly"), which silently
                // stopped plain no-tool replies from ever emitting a delta — and the
                // REPL renders ONLY deltas (AssistantText is a view no-op), so plain
                // replies vanished. Publishing every Text chunk restores the original
                // behavior and keeps post-tool text streaming exactly once.
                env.emitter.publish_delta(t.clone());
                step_text.push_str(&t);
            }

            StreamChunk::ToolCallComplete {
                tool_call_id,
                tool_name,
                args,
            } => {
                seen_tool_complete = true;
                step_tool_calls.push(ToolCall {
                    tool_call_id,
                    tool_name,
                    args,
                });
            }
            StreamChunk::StepUsage(u) => {
                state.total_usage = state.total_usage.add(&u);
            }
            StreamChunk::Done => break,
            StreamChunk::ThinkingDelta(t) => {
                crate::diagnostic::set_phase(crate::diagnostic::Phase::Reasoning);
                step_thinking_text.push_str(&t);
            }
            StreamChunk::ThinkingSignature { signature, .. } => {
                step_thinking_signature = signature;
            }
            StreamChunk::ToolCallDelta { .. } => {}
            StreamChunk::CutOff => cut_off = true,
        }
    }

    Ok(StepYield {
        step_text,
        step_tool_calls,
        post_tool_text,
        step_thinking_text,
        step_thinking_signature,
        cut_off,
    })
}

#[cfg(test)]
mod tests {
    use gait_provider::provider::{ProviderError, TimeoutPhase};

    #[test]
    fn stream_error_keeps_its_display_text() {
        let cases = [
            (
                ProviderError::StreamIncomplete { received_bytes: 7 },
                "stream incomplete after 7 bytes",
            ),
            (
                ProviderError::Timeout {
                    phase: TimeoutPhase::Ttfb,
                },
                "stream timeout in phase Ttfb",
            ),
            (ProviderError::Overloaded, "provider overloaded"),
        ];
        for (provider_error, display) in cases {
            let err = coded_error::attach(anyhow::anyhow!(display), &provider_error);
            assert_eq!(err.to_string(), display);
            let facts = coded_error::facts_anyhow(&err);
            assert_eq!(facts.code, coded_error::CodedError::code(&provider_error));
            assert_eq!(facts.class, coded_error::CodedError::class(&provider_error));
        }
    }
}

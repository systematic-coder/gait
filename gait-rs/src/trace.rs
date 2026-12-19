//! Spans around the turn's steps and tools, so a trace shows the gaps between
//! them and not one opaque prompt bar. Without the `telemetry` feature these
//! are no-ops.
use std::future::Future;

#[cfg(feature = "telemetry")]
pub(crate) type Span = tracing::Span;
#[cfg(not(feature = "telemetry"))]
#[derive(Clone)]
pub(crate) struct Span;

/// The span of one turn in the spine: the brain's and the tools' spans hang
/// below it. `turn_id` and `model` are recorded once the turn has begun.
pub(crate) fn turn_span(session_id: &str) -> Span {
    #[cfg(feature = "telemetry")]
    return tracing::info_span!(
        "gait.turn",
        gait_session_id = %session_id,
        turn_id = tracing::field::Empty,
        model = tracing::field::Empty,
    );
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = session_id;
        Span
    }
}

/// The id of this turn: the `turn_id` the upstream put in the incoming
/// baggage (structmux/multimatrix mint it), else `session_id:started_ms`.
pub(crate) fn turn_id(session_id: &str, started_ms: u64) -> String {
    #[cfg(feature = "telemetry")]
    if let Some(id) = concord_telemetry::carrier::capture()
        .baggage
        .as_deref()
        .and_then(turn_id_from_baggage)
    {
        return id;
    }
    format!("{session_id}:{started_ms}")
}

#[cfg(feature = "telemetry")]
/// `turn_id` from a W3C baggage header value (`k=v,k2=v2;prop`).
pub(crate) fn turn_id_from_baggage(baggage: &str) -> Option<String> {
    baggage.split(',').find_map(|member| {
        let (key, rest) = member.trim().split_once('=')?;
        let value = rest.split(';').next()?.trim();
        (key.trim() == "turn_id" && !value.is_empty()).then(|| value.to_owned())
    })
}

/// Records the turn's id and model on the current `gait.turn` span.
pub(crate) fn note_turn(turn_id: &str, model: &str) {
    #[cfg(feature = "telemetry")]
    {
        let span = tracing::Span::current();
        span.record("turn_id", turn_id);
        span.record("model", model);
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = (turn_id, model);
}

/// How the spine tells the brain which turn it is running: the id the spine
/// already put on `gait.turn`, so both processes name the turn the same way.
pub(crate) const TURN_ID_ENV: &str = "GAIT_TURN_ID";

#[cfg(feature = "telemetry")]
/// A process-wide counter for ids of events that can repeat within a turn.
pub(crate) fn next_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// The session and turn this brain process works on. The brain runs exactly one
/// turn, so a process-wide value is exact; set when the root span is made.
static BRAIN_IDS: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();

#[cfg(feature = "telemetry")]
/// (session_id, turn_id) of the turn this brain runs, once it has started.
pub(crate) fn brain_ids() -> (String, String) {
    BRAIN_IDS.get().cloned().unwrap_or_default()
}

/// The root span of the sealed brain's turn: the spine's trace continues here
/// through `TRACEPARENT`/`BAGGAGE`, and every `gait.step` below it exports under
/// the spine's turn.
pub(crate) fn brain_span(session_id: &str) -> Span {
    BRAIN_IDS.get_or_init(|| {
        (
            session_id.to_owned(),
            std::env::var(TURN_ID_ENV).unwrap_or_default(),
        )
    });
    #[cfg(feature = "telemetry")]
    {
        let span = tracing::info_span!(
            "gait.brain",
            gait_session_id = %session_id,
            turn_id = %std::env::var(TURN_ID_ENV).unwrap_or_default(),
            error.code = tracing::field::Empty,
            error.class = tracing::field::Empty,
        );
        concord_telemetry::propagation::set_parent_from_env(&span);
        span
    }
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = session_id;
        Span
    }
}

/// The root span of a hand process: it continues the spine's `gait.tool` span
/// through `TRACEPARENT`/`BAGGAGE`. It is exported only when the hand's seal
/// lets the process reach the OTLP endpoint (the session's network policy).
pub(crate) fn hand_span(tool: &str, session_id: &str) -> Span {
    #[cfg(feature = "telemetry")]
    {
        let span = tracing::info_span!(
            "gait.hand",
            tool,
            gait_session_id = %session_id,
            error.code = tracing::field::Empty,
            error.class = tracing::field::Empty,
        );
        concord_telemetry::propagation::set_parent_from_env(&span);
        span
    }
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = (tool, session_id);
        Span
    }
}

/// Records the code of `error` on `span` (`error.code`, `error.class`).
pub(crate) fn record_error_code(span: &Span, error: &anyhow::Error) {
    #[cfg(feature = "telemetry")]
    {
        let facts = coded_error::facts_anyhow(error);
        span.record("error.code", facts.code);
        span.record("error.class", facts.class.as_str());
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = (span, error);
}

/// Ends the process after exporting what is buffered. `std::process::exit`
/// skips destructors, so the telemetry guard would never flush, and the spine
/// kills the brain's process group moments after it sees `Terminated`.
pub(crate) fn exit(code: i32) -> ! {
    crate::telemetry::flush();
    std::process::exit(code)
}

/// The span of one model step: the request, its stream and the tool calls it triggers.
pub(crate) fn step_span(step: usize) -> Span {
    #[cfg(feature = "telemetry")]
    return tracing::info_span!("gait.step", step);
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = step;
        Span
    }
}

/// The span of one tool call. `ok` and `error.code` are recorded when it ends.
pub(crate) fn tool_span(tool: &str, session_id: &str, turn_id: &str) -> Span {
    #[cfg(feature = "telemetry")]
    return tracing::info_span!(
        "gait.tool",
        tool,
        gait_session_id = %session_id,
        turn_id = %turn_id,
        ok = tracing::field::Empty,
        error.type = tracing::field::Empty,
        error.code = tracing::field::Empty,
    );
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = (tool, session_id, turn_id);
        Span
    }
}

/// How a tool call ended, from what the spine can see of its feedback: a
/// permission denial, a sandbox denial, or a tool-reported error. A command
/// that ran and exited non-zero is an ordinary result, not a failure here.
pub(crate) fn tool_outcome_code(
    feedback: &gait_proto::gait::sandbox::v1::Feedback,
) -> Option<&'static str> {
    if crate::turn::tool_failure::is_killed_feedback(feedback) {
        Some("gait.tool.killed")
    } else if feedback.denied.is_some() {
        Some("gait.tool.permission_denied")
    } else if feedback.sandbox_denied.is_some() {
        Some("gait.tool.sandbox_denied")
    } else if feedback.is_error == Some(true) {
        Some("gait.tool.failed")
    } else {
        None
    }
}

/// Records the outcome on the current `gait.tool` span.
pub(crate) fn note_tool_outcome(code: Option<&str>) {
    #[cfg(feature = "telemetry")]
    {
        let span = tracing::Span::current();
        span.record("ok", code.is_none());
        if let Some(code) = code {
            span.record("error.type", code);
            span.record("error.code", code);
        }
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = code;
}

/// Runs `fut` inside `span`.
pub(crate) async fn within<F: Future>(span: Span, fut: F) -> F::Output {
    #[cfg(feature = "telemetry")]
    return tracing::Instrument::instrument(fut, span).await;
    #[cfg(not(feature = "telemetry"))]
    {
        let _ = span;
        fut.await
    }
}

/// Runs `fut` in the caller's current span, captured immediately.
pub(crate) fn in_current_span<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    #[cfg(feature = "telemetry")]
    let span = tracing::Span::current();
    #[cfg(not(feature = "telemetry"))]
    let span = Span;
    within(span, fut)
}

/// Stamps a process's start record with the carrier of the turn starting it.
pub(crate) fn with_start_carrier(
    #[allow(unused_mut)] mut start: crate::proto::gait::log::v1::ProcessStart,
) -> crate::proto::gait::log::v1::ProcessStart {
    #[cfg(feature = "telemetry")]
    {
        let carrier = concord_telemetry::carrier::capture();
        start.traceparent = carrier.traceparent;
        start.tracestate = carrier.tracestate;
        start.baggage = carrier.baggage;
    }
    start
}

/// A short span for a process's wake, linked to the turn that started the
/// process. Closed as soon as it is made: it marks the wake and its cause.
pub(crate) fn note_process_wake(update: &crate::proto::gait::log::v1::ProcessUpdate) {
    #[cfg(feature = "telemetry")]
    {
        let span = tracing::info_span!(parent: None, "gait.process_update", process = %update.name);
        concord_telemetry::carrier::link_from(
            &span,
            &concord_telemetry::TraceCarrier {
                traceparent: update.traceparent.clone(),
                tracestate: update.tracestate.clone(),
                baggage: update.baggage.clone(),
            },
        );
        // `link_from` does not adopt the wake's labels; the span is never
        // entered, so they are added inside it.
        crate::telemetry::adopt_labels(&span, update.baggage.as_deref());
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = update;
}

/// [`note_process_wake`] for a completion body; other bodies are ignored.
pub(crate) fn note_process_wake_body(body: &crate::proto::gait::log::v1::event::Body) {
    use crate::proto::gait::log::v1::{event::Body, payload::Kind};
    if let Body::Payload(payload) = body {
        if let Some(Kind::ProcessUpdate(update)) = payload.kind.as_ref() {
            note_process_wake(update);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::tool_outcome_code;
    #[cfg(feature = "telemetry")]
    use super::turn_id_from_baggage;
    #[cfg(feature = "telemetry")]
    use super::{note_tool_outcome, tool_span};
    use gait_proto::gait::sandbox::v1::Feedback;

    #[test]
    fn a_tool_outcome_names_the_denial_or_error() {
        assert_eq!(tool_outcome_code(&Feedback::default()), None);
        let sandbox = Feedback {
            sandbox_denied: Some(Default::default()),
            ..Default::default()
        };
        assert_eq!(
            tool_outcome_code(&sandbox),
            Some("gait.tool.sandbox_denied")
        );
        let failed = Feedback {
            is_error: Some(true),
            ..Default::default()
        };
        assert_eq!(tool_outcome_code(&failed), Some("gait.tool.failed"));
        let denied = Feedback {
            denied: Some(Default::default()),
            ..Default::default()
        };
        assert_eq!(
            tool_outcome_code(&denied),
            Some("gait.tool.permission_denied")
        );
    }

    #[test]
    fn a_killed_tool_has_its_own_outcome_code() {
        let feedback = Feedback {
            result: Some(pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(format!(
                    "{} 15 before it finished",
                    crate::turn::tool_failure::KILLED_PREFIX
                ))),
            }),
            ..Default::default()
        };
        assert_eq!(tool_outcome_code(&feedback), Some("gait.tool.killed"));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    #[serial_test::serial]
    fn a_failed_outcome_sets_error_type_and_code() {
        let _capture = concord_telemetry::testing::capture_exclusive();

        let span = tool_span("shell", "s-tool", "t-tool");
        let _enter = span.enter();
        note_tool_outcome(Some("gait.tool.failed"));
        drop(_enter);
        drop(span);
        let finished = concord_telemetry::testing::spans()
            .into_iter()
            .rev()
            .find(|s| s.name == "gait.tool")
            .expect("the tool span finished");
        let value = |key: &str| {
            finished
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(value("error.type").as_deref(), Some("gait.tool.failed"));
        assert_eq!(value("error.code").as_deref(), Some("gait.tool.failed"));
        assert_ne!(value("ok").as_deref(), Some("true"));

        let ok_span = tool_span("shell", "s-tool", "t-tool");
        let _enter = ok_span.enter();
        note_tool_outcome(None);
        drop(_enter);
        drop(ok_span);
        let ok_finished = concord_telemetry::testing::spans()
            .into_iter()
            .rev()
            .find(|s| {
                s.name == "gait.tool"
                    && s.attributes
                        .iter()
                        .any(|kv| kv.key.as_str() == "ok" && kv.value.to_string() == "true")
            })
            .expect("the ok tool span finished");
        assert!(ok_finished
            .attributes
            .iter()
            .all(|kv| kv.key.as_str() != "error.type"));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    fn the_turn_id_comes_out_of_a_baggage_header() {
        assert_eq!(
            turn_id_from_baggage("action_id=a1, turn_id=t-9;prop=1,session_id=s").as_deref(),
            Some("t-9")
        );
        assert_eq!(turn_id_from_baggage("action_id=a1"), None);
        assert_eq!(turn_id_from_baggage("turn_id="), None);
        assert_eq!(turn_id_from_baggage(""), None);
    }

    #[cfg(feature = "telemetry")]
    #[test]
    #[serial_test::serial]
    fn the_hand_span_continues_the_trace_in_its_environment() {
        let _capture = concord_telemetry::testing::capture_exclusive();
        std::env::set_var(
            "TRACEPARENT",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        );
        let span = super::hand_span("shell", "s-hand");
        std::env::remove_var("TRACEPARENT");
        super::record_error_code(&span, &anyhow::anyhow!("plain"));
        drop(span);
        let finished = concord_telemetry::testing::spans()
            .into_iter()
            .rev()
            .find(|s| s.name == "gait.hand")
            .expect("the hand span finished");
        assert_eq!(
            finished.span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(finished.parent_span_id.to_string(), "b7ad6b7169203331");
        assert!(finished
            .attributes
            .iter()
            .any(|kv| kv.key.as_str() == "error.code"));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    #[serial_test::serial]
    fn a_process_wake_span_names_and_labels_the_process() {
        let _capture = concord_telemetry::testing::capture_exclusive();
        let update = crate::proto::gait::log::v1::ProcessUpdate {
            name: "build".into(),
            ..Default::default()
        };

        super::note_process_wake(&update);

        let span = concord_telemetry::testing::spans()
            .into_iter()
            .rev()
            .find(|span| span.name == "gait.process_update")
            .expect("the process update span finished");
        assert!(span
            .attributes
            .iter()
            .any(|kv| kv.key.as_str() == "process" && kv.value.to_string() == "build"));
        let retired = ["dae", "mon"].concat();
        assert!(!span.attributes.iter().any(|kv| kv.key.as_str() == retired));
    }
}

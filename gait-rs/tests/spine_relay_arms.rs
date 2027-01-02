//! Tasks 5 & 6: Relay arms — StreamForward / Diagnostic characterization.
//!
//! Pins the spine's signal-relay arms (everything except `Append` and `Terminated`,
//! covered by `spine_persistence.rs` and `spine_terminal_failure.rs`) so a later
//! refactor (TurnContext / SessionJournal / DiagnosticSink / BrainProcess) cannot
//! silently regress:
//!
//! - **StreamForward** → `sink.item(&StreamItem)` (live stream → embedder sink).
//!   The brain wraps each `StreamItem` it would have sent into a `StreamForward`
//!   signal; the spine unwraps and calls `sink.item`. Per-phase enrichment
//!   (`enrich_permissions_preview`) happens inline — the StreamItem we observe
//!   on the sink has already been through that step.
//!
//! - **Diagnostic** (per-phase ping) → written to `diagnostic.jsonl`, but ONLY
//!   when `GAIT_DEBUG` is set to a non-empty value
//!   (`src/turn/spine.rs:619-621` gates on
//!   `crate::diagnostic::debug_enabled()`). Terminal-failure records use the
//!   same gate; see `spine_terminal_failure.rs`. This test pins the current
//!   behavior: per-phase Diagnostic pings do NOT land in `diagnostic.jsonl`
//!   unless `GAIT_DEBUG` is set.
//!
use crate::common::*;

use gait_proto::gait::log::v1::{stream_item, StreamItem, TextDelta};
use gait_proto::gait::sandbox::v1::{signal, Diagnostic, Signal, StreamForward};

/// Build a `StreamItem` carrying a text delta — the shape the brain uses
/// for streaming assistant output (see `src/proto/emitter.rs:217`).
/// There is no public `stream_item_text` constructor today, so we use the
/// proto enum directly. (Adapting to whatever helper lands later is a
/// one-line change.)
fn stream_item_text(content: &str) -> StreamItem {
    StreamItem {
        item: Some(stream_item::Item::Delta(TextDelta {
            content: content.to_string(),
        })),
    }
}

#[tokio::test]
async fn stream_forward_reaches_sink_items() {
    let tmp = tempfile::tempdir().unwrap();
    let sf = Signal {
        corr_id: 0,
        body: Some(signal::Body::StreamForward(StreamForward {
            item: Some(stream_item_text("hello")),
        })),
    };
    let (sink, _calls) = run_one(
        tmp.path(),
        "r1",
        &[append_assistant("done"), sf, terminated_ok("done")],
    )
    .await;

    assert_eq!(
        sink.items.len(),
        1,
        "StreamForward must reach sink.item() exactly once; got items={:?}",
        sink.items
    );
    // The text content must survive the round-trip — the spine doesn't
    // inspect Deltas (only Events go through enrich_permissions_preview,
    // see spine.rs:501-521), so the Delta text lands on the sink verbatim.
    match &sink.items[0].item {
        Some(stream_item::Item::Delta(d)) => assert_eq!(d.content, "hello"),
        other => panic!("expected Delta(\"hello\"), got {other:?}"),
    }
    // And of course the turn still terminates cleanly.
    assert_eq!(
        sink.results.len(),
        1,
        "StreamForward must not break the turn"
    );
}

#[tokio::test]
async fn diagnostic_writes_diagnostic_jsonl_only_when_gait_debug_set() {
    // PIN current behavior: per-phase Diagnostic pings are GAIT_DEBUG-gated
    // (src/turn/spine.rs:619-621). We DO NOT set GAIT_DEBUG in this test
    // process — `debug_enabled()` returns false → diagnostic.jsonl must NOT
    // exist for this session.
    //
    // The opposite case (GAIT_DEBUG=1 → line written) is exercised by the
    // diagnostic module's own tests; the integration gate lives here.
    let tmp = tempfile::tempdir().unwrap();
    let d = Signal {
        corr_id: 0,
        body: Some(signal::Body::Diagnostic(Diagnostic {
            record_json: "{\"phase\":\"test\"}".into(),
            phase: "test".into(),
            elapsed_ms: 0,
        })),
    };
    let _ = run_one(
        tmp.path(),
        "r2",
        &[append_assistant("done"), d, terminated_ok("done")],
    )
    .await;

    let path = gait_core::session::live::diagnostic_path(tmp.path(), "r2");
    assert!(
        !path.exists(),
        "diagnostic.jsonl must NOT exist for per-phase Diagnostic pings when \
         GAIT_DEBUG is unset (spine.rs:619-621 gate); if you intended to \
         change the gating, update this test deliberately."
    );
}

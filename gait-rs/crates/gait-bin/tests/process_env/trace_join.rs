#![cfg(feature = "telemetry")]

use gait_events::gait::events::v1::AgentSpawned;

#[test]
#[serial_test::serial]
fn parented_span_gives_events_the_caller_trace_id() {
    let cap = concord_telemetry::testing::capture_exclusive();
    let span = tracing::info_span!("t");
    concord_telemetry::propagation::set_parent(&span, |key| {
        (key == "traceparent")
            .then(|| "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_string())
    });
    span.in_scope(|| {
        concord_telemetry::event!(AgentSpawned {
            source_record_id: "trace-join-child".to_owned(),
            gait_session_id: "trace-join-parent".to_owned(),
            child_session_id: "trace-join-child".to_owned(),
            agent_name: "probe".to_owned(),
        });
    });
    let expected: [u8; 16] = [
        0x0a, 0xf7, 0x65, 0x19, 0x16, 0xcd, 0x43, 0xdd, 0x84, 0x48, 0xeb, 0x21, 0x1c, 0x80, 0x31,
        0x9c,
    ];
    assert_eq!(
        cap.trace_id_for(<AgentSpawned as concord_telemetry::Event>::TYPE_NAME),
        Some(expected)
    );
}

/// Runs `gait workflow run w` in this process (a workflow of one shell step) and
/// returns the finished `gait.cli` span of the run as (trace id, parent span id, `action_id` label).
async fn workflow_cli_span() -> (String, String, Option<String>) {
    let root = tempfile::tempdir().unwrap();
    let gait_dir = root.path();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(gait_dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t.com")
            .output()
            .unwrap();
    };
    git(&["init", "--initial-branch=main"]);
    git(&["commit", "--allow-empty", "-m", "init"]);
    std::fs::create_dir_all(gait_dir.join("codebase")).unwrap();
    std::fs::create_dir_all(gait_dir.join("workflows")).unwrap();
    std::fs::write(
        gait_dir.join("workflows").join("w.js"),
        "await gait.wf.config({ name: \"w\" });\nawait gait.wf.shell({ id: \"s\", script: \"true\" });\n",
    )
    .unwrap();
    let argv: Vec<String> = ["gait", "workflow", "run", "w", "--gait-dir"]
        .map(String::from)
        .into_iter()
        .chain([gait_dir.display().to_string()])
        .collect();
    let code = gait_bin::run_registry(argv, gait_bin::ops::registry()).await;
    assert_eq!(code, std::process::ExitCode::SUCCESS);
    let span = concord_telemetry::testing::spans()
        .into_iter()
        .rev()
        .find(|s| s.name == "gait.cli")
        .expect("the workflow run opened a gait.cli span");
    (
        span.span_context.trace_id().to_string(),
        span.parent_span_id.to_string(),
        concord_telemetry::testing::span_attr(&span, "action_id"),
    )
}

/// A workflow run continues the trace in `TRACEPARENT` and carries the labels in
/// `BAGGAGE`, so the brains and model calls below it do too.
#[tokio::test]
#[serial_test::serial]
async fn a_workflow_run_continues_the_callers_trace_and_labels() {
    let _cap = concord_telemetry::testing::capture_exclusive();
    // SAFETY: serial test; nothing else in this binary reads these meanwhile.
    unsafe {
        std::env::set_var(
            "TRACEPARENT",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        );
        std::env::set_var("BAGGAGE", "action_id=A1");
    }
    let span = workflow_cli_span().await;
    unsafe {
        std::env::remove_var("TRACEPARENT");
        std::env::remove_var("BAGGAGE");
    }
    assert_eq!(span.0, "0af7651916cd43dd8448eb211c80319c");
    assert_eq!(span.1, "b7ad6b7169203331");
    assert_eq!(span.2.as_deref(), Some("A1"));
}

/// Without the variables the run is a root span and carries no labels.
#[tokio::test]
#[serial_test::serial]
async fn a_workflow_run_without_a_carrier_is_a_root_with_no_labels() {
    let _cap = concord_telemetry::testing::capture_exclusive();
    unsafe {
        std::env::remove_var("TRACEPARENT");
        std::env::remove_var("BAGGAGE");
    }
    let span = workflow_cli_span().await;
    assert_eq!(span.1, "0000000000000000");
    assert_eq!(span.2, None);
}

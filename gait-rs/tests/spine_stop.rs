use crate::common::*;
use gait_core::embed::{run_loop, Session};
use gait_core::embed::{CascadeKillHandle, Diag};
use gait_core::port::input::{ArgSource, InputEnvelope, TurnSource, TurnStart};
use gait_core::proto::event_kind;
use gait_core::proto::gait::log::v1::{payload, turn_result, Event};
use gait_proto::envelope::{self, EventScope};
use gait_proto::gait::sandbox::v1::{signal, Append, Diagnostic, Signal};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(unix)]
fn process_ignores_sigint() -> bool {
    let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
    unsafe {
        // SAFETY: querying the current SIGINT disposition with a null new action is read-only.
        libc::sigaction(libc::SIGINT, std::ptr::null(), &mut action);
    }
    action.sa_sigaction == libc::SIG_IGN
}

#[cfg(unix)]
async fn run_one_without_cascade(
    gait_dir: &Path,
    session_id: &str,
    signals: &[Signal],
) -> (gait_core::embed::RecordingSink, Calls) {
    write_frames(gait_dir, signals);
    let mock = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mock_brain_core"));
    let calls = Calls::default();
    let session = std::sync::Arc::new(Session {
        id: session_id.into(),
        gait_dir: gait_dir.to_path_buf(),
        codebase_path: gait_dir.to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let mut sink = gait_core::embed::RecordingSink::default();
    let mut driver = MockDriver {
        codebase: gait_dir.to_path_buf(),
        gait_bin: mock,
    };
    let source = ArgSource::new(None);
    run_loop(
        source,
        &mut sink,
        session,
        gait_dir,
        session_id,
        &mut driver,
        None,
    )
    .await
    .expect("run_loop");
    (sink, calls)
}

struct DurableStopSource {
    start: Option<TurnStart>,
}

#[async_trait::async_trait(?Send)]
impl TurnSource for DurableStopSource {
    async fn next(&mut self) -> Option<TurnStart> {
        self.start.take()
    }
}

fn append_tool_call(call_id: &str) -> Signal {
    let body = gait_core::proto::events::tool_call(
        call_id.into(),
        "shell".into(),
        &serde_json::json!({"command": "x"}),
    );
    let event = envelope::mint(
        body,
        None,
        EventScope::Step {
            run: 0,
            turn: 0,
            step: 0,
        },
    );
    Signal {
        corr_id: 0,
        body: Some(signal::Body::Append(Append { event: Some(event) })),
    }
}

struct CauseSink {
    inner: gait_core::embed::RecordingSink,
    cause: gait_core::proto::events::CancelCause,
}

impl gait_core::embed::TurnSink for CauseSink {
    fn item(&mut self, item: &gait_core::proto::gait::log::v1::StreamItem) {
        self.inner.item(item);
    }
    fn result(&mut self, result: &gait_core::proto::gait::log::v1::RunResult) {
        self.inner.result(result);
    }
    fn session_id(&mut self, id: &str) {
        self.inner.session_id(id);
    }
    fn diagnostic(&mut self, level: Diag, message: &str) {
        self.inner.diagnostic(level, message);
    }
    fn cancel_cause(&mut self) -> Option<gait_core::proto::events::CancelCause> {
        Some(self.cause.clone())
    }
}

fn cause_sink() -> CauseSink {
    CauseSink {
        inner: gait_core::embed::RecordingSink::default(),
        cause: gait_core::proto::events::CancelCause {
            kind: gait_core::proto::gait::log::v1::CancelActorKind::Orchestrator,
            id: "svc".into(),
            reason: Some("why".into()),
        },
    }
}

fn diagnostic_ping() -> Signal {
    Signal {
        corr_id: 0,
        body: Some(signal::Body::Diagnostic(Diagnostic {
            record_json: r#"{"phase":"streaming"}"#.into(),
            phase: "streaming".into(),
            elapsed_ms: 100,
        })),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_brain_ignores_sigint_only_when_a_stop_can_reach_it() {
    let with_cascade = tempfile::tempdir().unwrap();
    std::fs::write(with_cascade.path().join("mock_report_sigint"), b"").unwrap();
    let cascade = CascadeKillHandle::new();
    run_one_with_cascade(with_cascade.path(), "sigint-cascade", &[], &cascade).await;
    assert_eq!(
        std::fs::read_to_string(with_cascade.path().join("mock_sigint_ignored")).unwrap(),
        "true"
    );

    let without_cascade = tempfile::tempdir().unwrap();
    std::fs::write(without_cascade.path().join("mock_report_sigint"), b"").unwrap();
    run_one_without_cascade(without_cascade.path(), "sigint-no-cascade", &[]).await;
    assert_eq!(
        std::fs::read_to_string(without_cascade.path().join("mock_sigint_ignored")).unwrap(),
        process_ignores_sigint().to_string()
    );
}

fn wait_then_kill(
    path: &Path,
    needle: &str,
    cascade: &CascadeKillHandle,
) -> std::thread::JoinHandle<bool> {
    let path = path.to_path_buf();
    let needle = needle.to_owned();
    let cascade = cascade.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if std::fs::read_to_string(&path).is_ok_and(|text| text.contains(&needle)) {
                cascade.kill();
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    })
}

fn assert_cancelled(dir: &Path, sid: &str, sink: &gait_core::embed::RecordingSink) -> Vec<Event> {
    let path = gait_core::session::live::log_path(dir, sid);
    let log = std::fs::read_to_string(&path).unwrap();
    assert!(!log.contains("LLM timed out"), "{log}");
    let events = gait_core::session::log::read_events(&path).unwrap();
    let cancellation = events
        .iter()
        .find(|event| {
            matches!(
                event_kind(event),
                Some(payload::Kind::CancellationSignal(_))
            )
        })
        .expect("CancellationSignal");
    let turn = events
        .iter()
        .find_map(|event| match event_kind(event) {
            Some(payload::Kind::TurnResult(result)) => Some(result),
            _ => None,
        })
        .expect("TurnResult");
    match turn.outcome.as_ref() {
        Some(turn_result::Outcome::Cancelled(cancelled)) => {
            assert_eq!(cancelled.signal_event_id, cancellation.id);
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    let cancellation_index = events
        .iter()
        .position(|event| event.id == cancellation.id)
        .unwrap();
    assert!(events
        .iter()
        .skip(cancellation_index + 1)
        .any(|event| { matches!(event_kind(event), Some(payload::Kind::RunCancelled(_))) }));
    assert!(!sink
        .diagnostics
        .iter()
        .any(|(diag, _)| matches!(diag, Diag::Error)));
    let diagnostic = std::fs::read_to_string(gait_core::session::live::diagnostic_path(dir, sid))
        .unwrap_or_default();
    assert!(diagnostic.contains("brain_exit=signal: 15"), "{diagnostic}");
    events
}

fn assert_stop_before_brain(dir: &Path, sid: &str, sink: &CauseSink) {
    assert!(!dir.join("mock_pid").exists());
    let events =
        gait_core::session::log::read_events(&gait_core::session::live::log_path(dir, sid))
            .unwrap();
    let cancellation = events
        .iter()
        .find_map(|event| match event_kind(event) {
            Some(payload::Kind::CancellationSignal(signal)) => Some((event, signal)),
            _ => None,
        })
        .unwrap();
    let (cancellation_event, cancellation) = cancellation;
    assert_eq!(cancellation.actor_id, "svc");
    assert_eq!(
        cancellation.actor_kind,
        gait_core::proto::gait::log::v1::CancelActorKind::Orchestrator as i32
    );
    assert_eq!(cancellation.reason.as_deref(), Some("why"));
    let turn_result = events
        .iter()
        .find_map(|event| match event_kind(event) {
            Some(payload::Kind::TurnResult(result)) => Some(result),
            _ => None,
        })
        .unwrap();
    match turn_result.outcome.as_ref() {
        Some(turn_result::Outcome::Cancelled(cancelled)) => {
            assert_eq!(cancelled.signal_event_id, cancellation_event.id);
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    let run_cancelled = events
        .iter()
        .find_map(|event| match event_kind(event) {
            Some(payload::Kind::RunCancelled(cancelled)) => Some(cancelled),
            _ => None,
        })
        .unwrap();
    let cancellation_index = events
        .iter()
        .position(|event| event.id == cancellation_event.id)
        .unwrap();
    let run_cancelled_index = events
        .iter()
        .position(|event| matches!(event_kind(event), Some(payload::Kind::RunCancelled(_))))
        .unwrap();
    assert!(run_cancelled_index > cancellation_index);
    assert!(run_cancelled
        .final_state
        .as_ref()
        .and_then(|state| state.codebase.as_ref())
        .is_some());
    assert_eq!(sink.inner.results.len(), 1);
    assert!(!sink
        .inner
        .diagnostics
        .iter()
        .any(|(diag, _)| matches!(diag, Diag::Error)));
}

#[tokio::test]
async fn stopped_mid_turn_without_finalize_is_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    set_hang(tmp.path(), 120_000);
    let cascade = CascadeKillHandle::new();
    let stopper = wait_then_kill(
        &gait_core::session::live::log_path(tmp.path(), "stop1"),
        "partial-reply",
        &cascade,
    );
    let run = tokio::time::timeout(
        Duration::from_secs(60),
        run_one_with_cascade(
            tmp.path(),
            "stop1",
            &[append_assistant("partial-reply")],
            &cascade,
        ),
    )
    .await
    .expect("stopping turn timed out");
    assert!(stopper.join().unwrap());
    assert_cancelled(tmp.path(), "stop1", &run.0);
}

#[tokio::test]
async fn stopped_without_finalize_records_the_sinks_cancel_cause() {
    let tmp = tempfile::tempdir().unwrap();
    set_hang(tmp.path(), 120_000);
    let cascade = CascadeKillHandle::new();
    let stopper = wait_then_kill(
        &gait_core::session::live::log_path(tmp.path(), "stop-cause"),
        "partial-reply",
        &cascade,
    );
    write_frames(tmp.path(), &[append_assistant("partial-reply")]);
    let calls = Calls::default();
    let session = std::sync::Arc::new(Session {
        id: "stop-cause".into(),
        gait_dir: tmp.path().to_path_buf(),
        codebase_path: tmp.path().to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let mock = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mock_brain_core"));
    let mut driver = MockDriver {
        codebase: tmp.path().to_path_buf(),
        gait_bin: mock,
    };
    let mut sink = cause_sink();
    tokio::time::timeout(
        Duration::from_secs(60),
        run_loop(
            ArgSource::new(None),
            &mut sink,
            session,
            tmp.path(),
            "stop-cause",
            &mut driver,
            Some(&cascade),
        ),
    )
    .await
    .expect("stopping turn timed out")
    .expect("run_loop");
    assert!(stopper.join().unwrap());

    let events = gait_core::session::log::read_events(&gait_core::session::live::log_path(
        tmp.path(),
        "stop-cause",
    ))
    .unwrap();
    let cancellations: Vec<_> = events
        .iter()
        .filter_map(|event| match event_kind(event) {
            Some(payload::Kind::CancellationSignal(signal)) => Some(signal),
            _ => None,
        })
        .collect();
    assert_eq!(cancellations.len(), 1);
    let cancellation = cancellations[0];
    assert_eq!(
        cancellation.actor_kind,
        gait_core::proto::gait::log::v1::CancelActorKind::Orchestrator as i32
    );
    assert_eq!(cancellation.actor_id, "svc");
    assert_eq!(cancellation.reason.as_deref(), Some("why"));
}

#[cfg(unix)]
#[tokio::test]
async fn stopped_brain_signal_gets_the_sinks_cancel_cause() {
    let tmp = tempfile::tempdir().unwrap();
    let event = envelope::mint(
        gait_core::proto::events::cancellation_signal(None),
        None,
        EventScope::Turn { run: 0, turn: 0 },
    );
    let event_id = event.id.clone();
    let brain_signal = Signal {
        corr_id: 0,
        body: Some(signal::Body::Append(Append { event: Some(event) })),
    };
    write_frames(tmp.path(), &[brain_signal]);
    std::fs::rename(
        tmp.path().join("mock_frames.bin"),
        tmp.path().join("mock_frames_on_term.bin"),
    )
    .unwrap();
    write_frames(tmp.path(), &[append_assistant("partial-reply")]);

    let cascade = CascadeKillHandle::new();
    let stopper = wait_then_kill(
        &gait_core::session::live::log_path(tmp.path(), "stop-cause-brain"),
        "partial-reply",
        &cascade,
    );
    let calls = Calls::default();
    let session = std::sync::Arc::new(Session {
        id: "stop-cause-brain".into(),
        gait_dir: tmp.path().to_path_buf(),
        codebase_path: tmp.path().to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let mock = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mock_brain_core"));
    let mut driver = MockDriver {
        codebase: tmp.path().to_path_buf(),
        gait_bin: mock,
    };
    let mut sink = cause_sink();
    tokio::time::timeout(
        Duration::from_secs(60),
        run_loop(
            ArgSource::new(None),
            &mut sink,
            session,
            tmp.path(),
            "stop-cause-brain",
            &mut driver,
            Some(&cascade),
        ),
    )
    .await
    .expect("stopping turn timed out")
    .expect("run_loop");
    assert!(stopper.join().unwrap());

    let events = gait_core::session::log::read_events(&gait_core::session::live::log_path(
        tmp.path(),
        "stop-cause-brain",
    ))
    .unwrap();
    let cancellations: Vec<_> = events
        .iter()
        .filter_map(|event| match event_kind(event) {
            Some(payload::Kind::CancellationSignal(signal)) => Some((event, signal)),
            _ => None,
        })
        .collect();
    assert_eq!(cancellations.len(), 1);
    let (cancellation_event, cancellation) = cancellations[0];
    assert_eq!(cancellation_event.id, event_id);
    assert_eq!(
        cancellation.actor_kind,
        gait_core::proto::gait::log::v1::CancelActorKind::Orchestrator as i32
    );
    assert_eq!(cancellation.actor_id, "svc");
    assert_eq!(cancellation.reason.as_deref(), Some("why"));
    let turn = events
        .iter()
        .find_map(|event| match event_kind(event) {
            Some(payload::Kind::TurnResult(result)) => Some(result),
            _ => None,
        })
        .expect("TurnResult");
    match turn.outcome.as_ref() {
        Some(turn_result::Outcome::Cancelled(cancelled)) => {
            assert_eq!(cancelled.signal_event_id, event_id);
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
}

#[tokio::test]
async fn stopped_before_first_signal_is_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    set_delay(tmp.path(), 120_000);
    let cascade = CascadeKillHandle::new();
    let pid = tmp.path().join("mock_pid");
    let stopper = wait_then_kill(&pid, "", &cascade);
    let run = tokio::time::timeout(
        Duration::from_secs(60),
        run_one_with_cascade(tmp.path(), "stop2", &[], &cascade),
    )
    .await
    .expect("stopping turn timed out");
    assert!(stopper.join().unwrap());
    assert_cancelled(tmp.path(), "stop2", &run.0);
}

#[tokio::test]
async fn a_stop_requested_before_the_turn_spawns_no_brain() {
    let tmp = tempfile::tempdir().unwrap();
    write_frames(tmp.path(), &[]);
    let cascade = CascadeKillHandle::new();
    cascade.kill();
    let calls = Calls::default();
    let session = std::sync::Arc::new(Session {
        id: "stop-before-spawn".into(),
        gait_dir: tmp.path().to_path_buf(),
        codebase_path: tmp.path().to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let mock = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mock_brain_core"));
    let mut driver = MockDriver {
        codebase: tmp.path().to_path_buf(),
        gait_bin: mock,
    };
    let mut sink = cause_sink();
    tokio::time::timeout(
        Duration::from_secs(60),
        run_loop(
            ArgSource::new(None),
            &mut sink,
            session,
            tmp.path(),
            "stop-before-spawn",
            &mut driver,
            Some(&cascade),
        ),
    )
    .await
    .expect("stopping turn timed out")
    .expect("run_loop");

    assert_stop_before_brain(tmp.path(), "stop-before-spawn", &sink);
}

#[tokio::test]
async fn a_stop_between_the_durable_trigger_and_the_spawn_spawns_no_brain() {
    let tmp = tempfile::tempdir().unwrap();
    write_frames(tmp.path(), &[]);
    let cascade = CascadeKillHandle::new();
    let callback_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let callback_ran_in_callback = callback_ran.clone();
    let cascade_in_callback = cascade.clone();
    let source = DurableStopSource {
        start: Some(TurnStart::Input {
            bodies: vec![InputEnvelope::from((
                gait_core::proto::events::user_text("stop me".into()),
                None,
            ))],
            on_durable: Some(Box::new(move || {
                callback_ran_in_callback.store(true, std::sync::atomic::Ordering::SeqCst);
                cascade_in_callback.kill();
                Ok(())
            })),
        }),
    };
    let calls = Calls::default();
    let session = std::sync::Arc::new(Session {
        id: "stop-after-durable".into(),
        gait_dir: tmp.path().to_path_buf(),
        codebase_path: tmp.path().to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let mock = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mock_brain_core"));
    let mut driver = MockDriver {
        codebase: tmp.path().to_path_buf(),
        gait_bin: mock,
    };
    let mut sink = cause_sink();
    tokio::time::timeout(
        Duration::from_secs(60),
        run_loop(
            source,
            &mut sink,
            session,
            tmp.path(),
            "stop-after-durable",
            &mut driver,
            Some(&cascade),
        ),
    )
    .await
    .expect("stopping turn timed out")
    .expect("run_loop");

    assert!(callback_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_stop_before_brain(tmp.path(), "stop-after-durable", &sink);
}

#[tokio::test]
async fn stopped_during_a_tool_call_says_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    set_hang(tmp.path(), 120_000);
    let cascade = CascadeKillHandle::new();
    let stopper = wait_then_kill(
        &gait_core::session::live::log_path(tmp.path(), "stop3"),
        "call-1",
        &cascade,
    );
    let run = tokio::time::timeout(
        Duration::from_secs(60),
        run_one_with_cascade(tmp.path(), "stop3", &[append_tool_call("call-1")], &cascade),
    )
    .await
    .expect("stopping turn timed out");
    assert!(stopper.join().unwrap());
    let events = assert_cancelled(tmp.path(), "stop3", &run.0);
    assert!(events.iter().any(|event| matches!(event_kind(event), Some(payload::Kind::ToolResult(result)) if result.call_id == "call-1" && result.output.contains("cancelled"))));
}

#[cfg(unix)]
#[tokio::test]
async fn a_tool_requested_after_a_stop_is_not_run() {
    let tmp = tempfile::tempdir().unwrap();
    set_hang(tmp.path(), 120_000);
    std::fs::write(tmp.path().join("mock_ignore_term"), b"").unwrap();
    std::fs::write(tmp.path().join("mock_tool_after_stop"), b"").unwrap();
    let cascade = CascadeKillHandle::new();
    let dir = tmp.path().to_path_buf();
    let thread_cascade = cascade.clone();
    let stopper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if dir.join("mock_pid").exists() {
                let handle = thread_cascade.kill_in_background();
                std::fs::write(dir.join("mock_go"), b"").unwrap();
                if let Some(handle) = handle {
                    handle.join().unwrap();
                }
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });
    let run = tokio::time::timeout(
        Duration::from_secs(60),
        run_one_with_cascade(tmp.path(), "stop5", &[], &cascade),
    )
    .await
    .expect("stopping turn timed out");
    assert!(stopper.join().unwrap());
    let feedback = std::fs::read_to_string(tmp.path().join("mock_feedback")).unwrap();
    assert!(feedback.contains("the run is stopping"), "{feedback}");
    let events = gait_core::session::log::read_events(&gait_core::session::live::log_path(
        tmp.path(),
        "stop5",
    ))
    .unwrap();
    let cancellation = events
        .iter()
        .find(|event| {
            matches!(
                event_kind(event),
                Some(payload::Kind::CancellationSignal(_))
            )
        })
        .expect("CancellationSignal");
    let turn = events
        .iter()
        .find_map(|event| match event_kind(event) {
            Some(payload::Kind::TurnResult(result)) => Some(result),
            _ => None,
        })
        .expect("TurnResult");
    match turn.outcome.as_ref() {
        Some(turn_result::Outcome::Cancelled(cancelled)) => {
            assert_eq!(cancelled.signal_event_id, cancellation.id);
        }
        other => panic!("expected Cancelled, got {other:?}"),
    }
    assert!(!run
        .0
        .diagnostics
        .iter()
        .any(|(diag, _)| matches!(diag, Diag::Error)));
}

#[tokio::test]
async fn brain_killed_without_a_stop_is_a_failure() {
    let tmp = tempfile::tempdir().unwrap();
    set_hang(tmp.path(), 120_000);
    let cascade = CascadeKillHandle::new();
    let log_path = gait_core::session::live::log_path(tmp.path(), "stop4");
    let dir = tmp.path().to_path_buf();
    let stopper = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if std::fs::read_to_string(&log_path).is_ok_and(|text| text.contains("partial-reply")) {
                if let Some(pid) = std::fs::read_to_string(dir.join("mock_pid"))
                    .ok()
                    .and_then(|pid| pid.trim().parse::<libc::pid_t>().ok())
                {
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });
    let run = tokio::time::timeout(
        Duration::from_secs(60),
        run_one_with_cascade(
            tmp.path(),
            "stop4",
            &[diagnostic_ping(), append_assistant("partial-reply")],
            &cascade,
        ),
    )
    .await
    .expect("brain kill timed out");
    assert!(stopper.join().unwrap());
    let log_path = gait_core::session::live::log_path(tmp.path(), "stop4");
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("LLM timed out"));
    assert!(log.contains("brain_exit=signal: 15"));
    let events = gait_core::session::log::read_events(&log_path).unwrap();
    assert!(!events.iter().any(|event| matches!(
        event_kind(event),
        Some(payload::Kind::CancellationSignal(_))
    )));
    assert!(matches!(
        run.0.results[0].turns[0].outcome,
        Some(turn_result::Outcome::Failed(_))
    ));
}

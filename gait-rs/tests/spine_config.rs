//! A turn whose `gait.jsonc` cannot be strictly loaded is refused by `run_loop`
//! before any session write, hook, or brain launch.

use crate::common::*;

use gait_core::embed::{
    BrainLaunch, CascadeKillHandle, Diag, RecordingSink, TurnDriver, TurnSink, TurnStart,
};
use std::cell::RefCell;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

/// Wraps `MockDriver` (with a missing `gait_bin`) and records the error `run_loop` hands to `on_turn_error`.
struct ErrorSpy {
    inner: MockDriver,
    errors: Rc<RefCell<Vec<anyhow::Error>>>,
    continue_on_error: bool,
}

#[async_trait::async_trait(?Send)]
impl TurnDriver for ErrorSpy {
    fn brain_launch(
        &self,
        session_id: &str,
        config: &gait_core::config::GaitConfig,
    ) -> anyhow::Result<BrainLaunch> {
        self.inner.brain_launch(session_id, config)
    }
    fn on_turn_error(&mut self, sink: &mut dyn TurnSink, e: anyhow::Error) -> ControlFlow<()> {
        sink.diagnostic(Diag::Error, &format!("{e}"));
        self.errors.borrow_mut().push(e);
        if self.continue_on_error {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }
}

/// Yields one input turn whose `on_durable` callback sets a flag.
struct OneInput {
    durable: Arc<Mutex<bool>>,
}

#[async_trait::async_trait(?Send)]
impl gait_core::port::input::TurnSource for OneInput {
    async fn next(&mut self) -> Option<TurnStart> {
        let flag = self.durable.clone();
        let body = gait_core::proto::events::user_text("hello".into());
        Some(TurnStart::Input {
            bodies: vec![(body, None).into()],
            on_durable: Some(Box::new(move || {
                *flag.lock().unwrap() = true;
                Ok(())
            })),
        })
    }
}

/// Runs one input turn against `gait_dir` with the given `gait.jsonc` bytes.
/// Returns the recorded errors, whether `on_durable` ran, and the session log events.
async fn run_with_gait_jsonc(
    gait_dir: &std::path::Path,
    session_id: &str,
    bytes: &[u8],
) -> (Vec<anyhow::Error>, bool, usize) {
    std::fs::write(gait_dir.join("gait.jsonc"), bytes).unwrap();
    let calls = Calls::default();
    let session = std::sync::Arc::new(gait_core::embed::Session {
        id: session_id.into(),
        gait_dir: gait_dir.to_path_buf(),
        codebase_path: gait_dir.to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let durable = Arc::new(Mutex::new(false));
    let errors = Rc::new(RefCell::new(Vec::new()));
    let mut sink = RecordingSink::default();
    let mut driver = ErrorSpy {
        inner: MockDriver {
            codebase: gait_dir.to_path_buf(),
            gait_bin: std::path::PathBuf::from("/nonexistent/gait-brain-does-not-exist"),
        },
        errors: errors.clone(),
        continue_on_error: false,
    };
    let cascade = CascadeKillHandle::new();
    gait_core::embed::run_loop(
        OneInput {
            durable: durable.clone(),
        },
        &mut sink,
        session,
        gait_dir,
        session_id,
        &mut driver,
        Some(&cascade),
    )
    .await
    .expect("run_loop");
    let log_path = gait_core::session::live::log_path(gait_dir, session_id);
    let events = if log_path.exists() {
        gait_core::session::log::read_events(&log_path)
            .unwrap()
            .len()
    } else {
        0
    };
    let durable_ran = *durable.lock().unwrap();
    let errors = errors.borrow_mut().drain(..).collect();
    (errors, durable_ran, events)
}

#[tokio::test]
async fn a_turn_with_a_broken_gait_jsonc_is_refused_before_anything_happens() {
    let invalid: &[(&str, &[u8])] = &[
        ("syntax error", b"{ \"inference\": "),
        ("non-UTF-8", &[0xff, 0xfe, 0x00, 0x7b, 0x80]),
    ];
    for (label, bytes) in invalid {
        let tmp = tempfile::tempdir().unwrap();
        let (errors, durable_ran, events) = run_with_gait_jsonc(tmp.path(), "cfg-bad", bytes).await;
        assert_eq!(errors.len(), 1, "{label}: expected one recorded error");
        let facts = coded_error::facts_anyhow(&errors[0]);
        assert_eq!(facts.code, "gait.config.invalid", "{label}");
        assert!(
            format!("{:#}", errors[0]).contains("gait.jsonc"),
            "{label}: error text must name gait.jsonc: {}",
            errors[0]
        );
        assert_eq!(events, 0, "{label}: session log must have no events");
        assert!(!durable_ran, "{label}: on_durable must not run");
    }

    // A valid `{}` config with the real mock brain succeeds.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("inferences/mock")).unwrap();
    std::fs::write(
        tmp.path().join("inferences/mock/inference.textproto"),
        "model: \"mock/model\"\ncompaction_threshold_tokens: 128000\n",
    )
    .unwrap();
    write_frames(
        tmp.path(),
        &[append_assistant("done"), terminated_ok("done")],
    );
    std::fs::write(tmp.path().join("gait.jsonc"), b"{ \"inference\": ").unwrap();
    let calls = Calls::default();
    let session = std::sync::Arc::new(gait_core::embed::Session {
        id: "cfg-ok".into(),
        gait_dir: tmp.path().to_path_buf(),
        codebase_path: tmp.path().to_path_buf(),
        assigned_by: None,
        repos: mock_repos(&calls),
    });
    let mut sink = RecordingSink::default();
    struct RepairInput {
        gait_dir: std::path::PathBuf,
        count: usize,
        durable: Arc<Mutex<bool>>,
    }
    #[async_trait::async_trait(?Send)]
    impl gait_core::port::input::TurnSource for RepairInput {
        async fn next(&mut self) -> Option<TurnStart> {
            if self.count == 2 {
                return None;
            }
            if self.count == 1 {
                std::fs::write(self.gait_dir.join("gait.jsonc"), b"{}").unwrap();
            }
            self.count += 1;
            let durable = self.durable.clone();
            Some(TurnStart::Input {
                bodies: vec![(gait_core::proto::events::user_text("hello".into()), None).into()],
                on_durable: Some(Box::new(move || {
                    *durable.lock().unwrap() = true;
                    Ok(())
                })),
            })
        }
    }
    let errors = Rc::new(RefCell::new(Vec::new()));
    let durable = Arc::new(Mutex::new(false));
    let driver = MockDriver {
        codebase: tmp.path().to_path_buf(),
        gait_bin: std::path::PathBuf::from(env!("CARGO_BIN_EXE_mock_brain_core")),
    };
    let mut driver = ErrorSpy {
        inner: driver,
        errors: errors.clone(),
        continue_on_error: true,
    };
    let cascade = CascadeKillHandle::new();
    gait_core::embed::run_loop(
        RepairInput {
            gait_dir: tmp.path().to_path_buf(),
            count: 0,
            durable: durable.clone(),
        },
        &mut sink,
        session,
        tmp.path(),
        "cfg-ok",
        &mut driver,
        Some(&cascade),
    )
    .await
    .expect("run_loop");
    assert_eq!(
        sink.results.len(),
        1,
        "valid config: expected one TurnResult"
    );
    assert!(
        *durable.lock().unwrap(),
        "valid config: on_durable must run"
    );
    assert_eq!(
        errors.borrow().len(),
        1,
        "same session: expected one refusal"
    );
    assert_eq!(sink.results.len(), 1, "same session: valid turn must run");
}

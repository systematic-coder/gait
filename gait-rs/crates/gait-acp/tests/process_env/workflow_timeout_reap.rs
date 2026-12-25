//! A workflow turn whose future is dropped (the step timeout, or the run
//! going away) must leave no brain process behind.
//!
//! The mock brain streams one event, then hangs for two minutes. The turn runs
//! through the real `ScriptTurnExecutor`; the test drops the turn's future the way
//! a `timeout` does, and then looks for a live `mock_brain_acp` carrying this
//! test's `GAIT_HOME`. Linux only: it reads /proc.
#![cfg(target_os = "linux")]

use serial_test::serial;
use std::path::Path;
use std::time::{Duration, Instant};

use gait_workflow::script_turns::ScriptTurnExecutor;
use gait_workflow::turn_exec::{TurnExecutor, TurnRequest};
use prost::Message;

fn frame(sig: &gait_proto::gait::sandbox::v1::Signal) -> Vec<u8> {
    let b = sig.encode_to_vec();
    let mut f = vec![1u8];
    f.extend_from_slice(&(b.len() as u32).to_be_bytes());
    f.extend_from_slice(&b);
    f
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@test.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@test.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    run(&["commit", "--allow-empty", "-m", "init"]);
    let _ = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["branch", "-m", "master", "main"])
        .output();
}

/// Live processes whose executable is the mock brain and whose environment names `home`.
fn brains_of(home: &Path) -> Vec<i32> {
    let want = format!("GAIT_HOME={}", home.display());
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        if !exe.to_string_lossy().contains("mock_brain_acp") {
            continue;
        }
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            continue;
        };
        // A zombie keeps its /proc entry but has no environment: it is not running.
        if env.split(|b| *b == 0).any(|kv| kv == want.as_bytes()) {
            found.push(pid);
        }
    }
    found
}

#[tokio::test]
#[serial]
async fn a_dropped_turn_takes_its_brain_with_it() {
    unsafe { std::env::set_var("GAIT_BRAIN_EXE", env!("CARGO_BIN_EXE_mock_brain_acp")) };
    let t = tempfile::TempDir::new().unwrap();
    let gait_dir = t.path().join("home");
    std::fs::create_dir_all(&gait_dir).unwrap();
    unsafe { std::env::set_var("GAIT_HOME", &gait_dir) };
    init_git_repo(&gait_dir);
    let repo = t.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_git_repo(&repo);
    std::fs::write(
        repo.join(".gaitref"),
        format!("gaitdir: {}\n", gait_dir.display()),
    )
    .unwrap();
    std::fs::create_dir_all(gait_dir.join("inferences/mock")).unwrap();
    std::fs::write(
        gait_dir.join("inferences/mock/inference.textproto"),
        "model: \"mock/model\"\ncompaction_threshold_tokens: 128000\n",
    )
    .unwrap();
    std::fs::write(gait_dir.join("gait.jsonc"), r#"{ "inference": "mock" }"#).unwrap();

    use gait_core::proto::gait::log::v1::{Event, StreamItem, stream_item};
    use gait_proto::gait::sandbox::v1::{Signal, StreamForward, signal};
    let assistant = Event {
        body: Some(gait_core::proto::events::assistant_text("working".into())),
        ..Default::default()
    };
    let sig = Signal {
        corr_id: 0,
        body: Some(signal::Body::StreamForward(StreamForward {
            item: Some(StreamItem {
                item: Some(stream_item::Item::Event(assistant)),
            }),
        })),
    };
    std::fs::write(gait_dir.join("mock_frames.bin"), frame(&sig)).unwrap();
    std::fs::write(gait_dir.join("mock_hang_ms"), "120000").unwrap();

    let exec = ScriptTurnExecutor::new(gait_dir.clone(), repo, "reap-run".into());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    exec.attach_output(tx);
    // Drain the frames so the turn is never blocked on its output.
    tokio::spawn(async move { while rx.recv().await.is_some() {} });

    let req = TurnRequest {
        id: "t".into(),
        prompt: "hi".into(),
        ..Default::default()
    };
    // Drive the turn until the brain is up (it is, once a process shows), then
    // drop the future, as a step timeout does.
    let mut turn = Box::pin(exec.run_turn(req));
    let started = Instant::now();
    loop {
        tokio::select! {
            _ = &mut turn => panic!("the turn ended by itself; the mock brain should hang"),
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                if !brains_of(&gait_dir).is_empty() {
                    break;
                }
                assert!(started.elapsed() < Duration::from_secs(60), "no brain ever started");
            }
        }
    }
    drop(turn);

    let gone = Instant::now();
    while !brains_of(&gait_dir).is_empty() {
        assert!(
            gone.elapsed() < Duration::from_secs(10),
            "the brain {:?} is still running after its turn was dropped: {}",
            brains_of(&gait_dir),
            brains_of(&gait_dir)
                .iter()
                .map(|p| std::fs::read_to_string(format!("/proc/{p}/status"))
                    .unwrap_or_default()
                    .lines()
                    .filter(|l| l.starts_with("State")
                        || l.starts_with("PPid")
                        || l.starts_with("NSpgid")
                        || l.starts_with("SigIgn"))
                    .collect::<Vec<_>>()
                    .join(" "))
                .collect::<Vec<_>>()
                .join(" | ")
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

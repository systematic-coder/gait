//! A signal stops every step in flight, shell groups included.
//!
//! Its own test program: `live_stop::kill_all` is process-wide, so it must not
//! run beside other tests' shell steps.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gait_core::proto::gait::workflow::v1::{workflow_event, NodeErrorKind};
use gait_workflow::run_log::WorkflowRunLog;
use gait_workflow::script::{run_script, ScriptRunOpts};
use gait_workflow::turn_exec::testing::ScriptedTurnExecutor;
use gait_workflow::turn_exec::{TurnExecutor, TurnOutcome, TurnRequest};
use tempfile::TempDir;

fn init_git_repo(dir: &Path) {
    std::process::Command::new("git")
        .args(["init", "--initial-branch=main"])
        .current_dir(dir)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "--allow-empty", "-m", "init"])
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "t@t.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "t@t.com")
        .output()
        .unwrap();
}

fn pid_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

async fn wait_for(limit: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    check()
}

/// `live_stop::kill_all` (what the run's stop handler calls) takes a running
/// shell and its background child down, and the step ends.
#[tokio::test]
async fn a_signal_stop_takes_a_running_shell_group_down() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let pid_file = tmp.path().join("SIGNAL_GRANDCHILD_PID");
    let script = serde_json::to_string(&format!(
        "if [ -e '{done}' ]; then echo again; exit 0; fi; sleep 600 & echo $! > '{pid}'; wait",
        done = tmp.path().join("RERUN_OK").display(),
        pid = pid_file.display()
    ))
    .unwrap();
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        await gait.wf.shell({{ id: "long", script: {script}, onFail: "continue" }});
    "#
    );
    let script_path = tmp.path().join("wf.js");
    std::fs::write(&script_path, source).unwrap();
    let read_pid = {
        let pid_file = pid_file.clone();
        move || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
        }
    };
    let stopper = {
        let read_pid = read_pid.clone();
        tokio::spawn(async move {
            assert!(
                wait_for(Duration::from_secs(10), || read_pid().is_some()).await,
                "the shell must have started its background process"
            );
            tokio::task::spawn_blocking(gait_workflow::live_stop::kill_all)
                .await
                .unwrap();
        })
    };
    let mut sink = gait_core::embed::CliSink::stdio(true);
    let mut observer = gait_workflow::observer::NullObserver;
    let run = run_script(
        ScriptRunOpts {
            script_path,
            run_id: "signal-stop-001".into(),
            gait_dir: tmp.path().to_path_buf(),
            codebase: tmp.path().to_path_buf(),
            args: vec![],
            force_rerun_nodes: vec![],
            force: false,
            turns: Arc::new(ScriptedTurnExecutor::new()),
        },
        &mut sink,
        &mut observer,
    );
    let res = tokio::time::timeout(Duration::from_secs(20), run)
        .await
        .expect("the stopped shell step must end, not hang");
    stopper.await.unwrap();
    // A stopped step is not a finished one: the log must carry no result for it,
    // neither a completion nor an `onFail: continue` error result, or
    // `gait workflow continue` would replay the empty result forever.
    let events = WorkflowRunLog::open(&tmp.path().join("workflow-runs"), "signal-stop-001")
        .unwrap()
        .read_events()
        .unwrap();
    let finished = events.iter().any(|e| match &e.kind {
        Some(workflow_event::Kind::NodeComplete(nc)) => nc.node_id == "long",
        Some(workflow_event::Kind::NodeError(ne)) => {
            ne.node_id == "long" && ne.kind == NodeErrorKind::Continued as i32
        }
        _ => false,
    });
    assert!(
        !finished,
        "a stopped shell step must not be logged as finished: {res:?}"
    );
    let cancelled = events.iter().any(|e| match &e.kind {
        Some(workflow_event::Kind::NodeError(ne)) => {
            ne.node_id == "long" && ne.kind == NodeErrorKind::Cancelled as i32
        }
        _ => false,
    });
    assert!(
        cancelled,
        "a stopped shell step is logged as cancelled: {res:?}"
    );
    let pid = read_pid().expect("pid recorded");
    assert!(
        wait_for(Duration::from_secs(5), || !pid_alive(pid)).await,
        "the stopped shell's background process (pid {pid}) must be gone"
    );
    // `workflow continue` of the same run re-runs the stopped step.
    // (A new process starts with no stop under way; the test reuses this one.)
    gait_workflow::live_stop::reset();
    std::fs::write(tmp.path().join("RERUN_OK"), "").unwrap();
    let script_path = tmp.path().join("wf.js");
    let mut sink = gait_core::embed::CliSink::stdio(true);
    let mut observer = gait_workflow::observer::NullObserver;
    let resumed = run_script(
        ScriptRunOpts {
            script_path,
            run_id: "signal-stop-001".into(),
            gait_dir: tmp.path().to_path_buf(),
            codebase: tmp.path().to_path_buf(),
            args: vec![],
            force_rerun_nodes: vec![],
            force: false,
            turns: Arc::new(ScriptedTurnExecutor::new()),
        },
        &mut sink,
        &mut observer,
    )
    .await;
    assert!(
        matches!(
            resumed,
            Ok(gait_workflow::outcome::WorkflowOutcome::Completed)
        ),
        "continuing a stopped run re-runs the stopped step: {resumed:?}"
    );
    let events = WorkflowRunLog::open(&tmp.path().join("workflow-runs"), "signal-stop-001")
        .unwrap()
        .read_events()
        .unwrap();
    assert!(
        events.iter().any(|e| matches!(
            &e.kind,
            Some(workflow_event::Kind::NodeComplete(nc)) if nc.node_id == "long" && nc.output == "again"
        )),
        "the re-run of the stopped step is what the log now holds"
    );
    // The same, for the other ways a step can end under a stop.
    gait_workflow::live_stop::reset();
    a_shell_that_traps_the_stop_and_exits_143_is_cancelled().await;
    gait_workflow::live_stop::reset();
    a_turn_killed_by_a_stop_is_cancelled_and_not_retried().await;
    gait_workflow::live_stop::reset();
    a_hook_that_fails_during_a_stop_cancels_its_step().await;
    gait_workflow::live_stop::reset();
    // The stop above set the latch;, in the same test, so no
    // other test of this program registers a step while it is set.
    a_step_registered_after_a_stop_is_stopped_at_once();
}

/// After a stop, a step that starts is stopped as it starts (the next step of the
/// script must not begin work the signal meant to end). Called by the test above.
fn a_step_registered_after_a_stop_is_stopped_at_once() {
    gait_workflow::live_stop::kill_all();
    let child = unsafe {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("600")
            .pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            })
            .spawn()
            .unwrap()
    };
    let pid = child.id() as i32;
    let _registered = gait_workflow::live_stop::register_group_for_test(pid);
    gait_workflow::live_stop::join_pending();
    let mut child = child;
    let status = child.wait().unwrap();
    assert!(
        !status.success(),
        "the late group was killed, not left to sleep"
    );
    gait_workflow::live_stop::reset();
}

/// Run `source` as run `run_id` of a fresh gait dir.
async fn run_source(
    tmp: &Path,
    run_id: &str,
    source: &str,
    turns: Arc<dyn TurnExecutor>,
) -> anyhow::Result<gait_workflow::outcome::WorkflowOutcome> {
    let script_path = tmp.join(format!("{run_id}.js"));
    std::fs::write(&script_path, source).unwrap();
    let mut sink = gait_core::embed::CliSink::stdio(true);
    let mut observer = gait_workflow::observer::NullObserver;
    run_script(
        ScriptRunOpts {
            script_path,
            run_id: run_id.into(),
            gait_dir: tmp.to_path_buf(),
            codebase: tmp.to_path_buf(),
            args: vec![],
            force_rerun_nodes: vec![],
            force: false,
            turns,
        },
        &mut sink,
        &mut observer,
    )
    .await
}

/// The log has a Cancelled event for `node` and nothing that `continue` would
/// replay for it: no completion, no error result of any other kind.
fn assert_only_cancelled(tmp: &Path, run_id: &str, node: &str) {
    let events = WorkflowRunLog::open(&tmp.join("workflow-runs"), run_id)
        .unwrap()
        .read_events()
        .unwrap();
    let mut kinds = Vec::new();
    for e in &events {
        match &e.kind {
            Some(workflow_event::Kind::NodeComplete(nc)) if nc.node_id == node => {
                kinds.push("complete".to_string())
            }
            Some(workflow_event::Kind::NodeError(ne)) if ne.node_id == node => {
                kinds.push(format!("error kind {}", ne.kind))
            }
            _ => {}
        }
    }
    assert_eq!(
        kinds,
        vec![format!("error kind {}", NodeErrorKind::Cancelled as i32)],
        "step {node} of run {run_id} must be logged as cancelled only"
    );
}

/// A shell that traps the SIGTERM and exits 143 (what a shell reports when its
/// child took the stop) ends with an exit code, not a signal. It is still stopped.
async fn a_shell_that_traps_the_stop_and_exits_143_is_cancelled() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let started = tmp.path().join("STARTED");
    let script = serde_json::to_string(&format!(
        "trap 'exit 143' TERM; : > '{}'; sleep 600 & wait",
        started.display()
    ))
    .unwrap();
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t" }});
        await gait.wf.shell({{ id: "long", script: {script}, onFail: "continue", retry: {{ times: 2, delay: 1 }} }});
    "#
    );
    let stopper = tokio::spawn(async move {
        assert!(
            wait_for(Duration::from_secs(10), || started.exists()).await,
            "the shell must have started"
        );
        tokio::task::spawn_blocking(gait_workflow::live_stop::kill_all)
            .await
            .unwrap();
    });
    let res = tokio::time::timeout(
        Duration::from_secs(20),
        run_source(
            tmp.path(),
            "stop-143",
            &source,
            Arc::new(ScriptedTurnExecutor::new()),
        ),
    )
    .await
    .expect("the stopped shell step must end, not hang");
    stopper.await.unwrap();
    let _ = res;
    assert_only_cancelled(tmp.path(), "stop-143", "long");
}

/// A turn executor whose turn is killed by a stop: it triggers the stop, then
/// fails the way a killed turn does. Counts its calls.
struct KilledByStop {
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait(?Send)]
impl TurnExecutor for KilledByStop {
    async fn run_turn(&self, _req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::task::spawn_blocking(gait_workflow::live_stop::kill_all)
            .await
            .unwrap();
        anyhow::bail!("turn failed: killed")
    }
}

/// A turn killed by a stop is not retried and leaves no error or continue
/// result behind, though the step asks for `retry` and `onFail: continue`.
async fn a_turn_killed_by_a_stop_is_cancelled_and_not_retried() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let source = r#"
        await gait.wf.config({ name: "t" });
        await gait.wf.turn({ id: "t", prompt: "x", onFail: "continue", retry: { times: 2, delay: 1 } });
    "#;
    let turns = Arc::new(KilledByStop {
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let _ = run_source(tmp.path(), "stop-turn", source, turns.clone()).await;
    assert_eq!(
        turns.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a killed turn is not retried"
    );
    assert_only_cancelled(tmp.path(), "stop-turn", "t");
}

/// A before hook that fails while a stop is under way cancels its step, for a
/// shell step and a turn step alike, whatever `onFail` says.
async fn a_hook_that_fails_during_a_stop_cancels_its_step() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    // The stop is already under way when the steps start.
    tokio::task::spawn_blocking(gait_workflow::live_stop::kill_all)
        .await
        .unwrap();
    for (run_id, step) in [
        (
            "stop-hook-shell",
            r#"gait.wf.shell({ id: "h", script: "echo x", onFail: "continue", hooks: { before: "exit 3" } })"#,
        ),
        (
            "stop-hook-turn",
            r#"gait.wf.turn({ id: "h", prompt: "x", onFail: "continue", hooks: { before: "exit 3" } })"#,
        ),
    ] {
        let source = format!(
            r#"
            await gait.wf.config({{ name: "t" }});
            await {step};
        "#
        );
        let _ = run_source(
            tmp.path(),
            run_id,
            &source,
            Arc::new(ScriptedTurnExecutor::new()),
        )
        .await;
        assert_only_cancelled(tmp.path(), run_id, "h");
    }
}

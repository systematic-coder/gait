//! A signal stops every step in flight, shell groups included.
//!
//! Its own test program: `live_stop::kill_all` is process-wide, so it must not
//! run beside other tests' shell steps.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gait_core::proto::gait::workflow::v1::{workflow_event, NodeErrorKind};
use gait_workflow::launch::{run_named, LaunchEnv};
use gait_workflow::outcome::WorkflowOutcome;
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
        matches!(res, Ok(WorkflowOutcome::Stopped)),
        "the run ends as stopped: {res:?}"
    );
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
        matches!(resumed, Ok(WorkflowOutcome::Completed)),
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
    a_hook_killed_by_a_stop_cancels_its_step().await;
    gait_workflow::live_stop::reset();
    a_record_command_is_killed_by_a_stop().await;
    // `run_named` resets the stop itself.
    a_stop_request_ends_a_run_the_script_cannot_catch().await;
    gait_workflow::live_stop::reset();
    // In the same test, so no other test of this program registers a step while
    // the stop is under way.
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
) -> anyhow::Result<WorkflowOutcome> {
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

/// The process id a command writes with [`announce_and_sleep`].
fn read_pid(path: &Path) -> Option<i32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A command that writes its process id to `pid_file` and then stays.
fn announce_and_sleep(pid_file: &Path) -> String {
    format!(
        "echo $$ > '{0}.tmp' && mv '{0}.tmp' '{0}' && exec sleep 600",
        pid_file.display()
    )
}

/// Run `source` as run `run_id`, stop it once `pid_file` names a running command,
/// and check that the run ends as stopped and the command is gone.
async fn stop_while_command_runs(tmp: &Path, run_id: &str, source: &str, pid_file: &Path) {
    let stopper = {
        let pid_file = pid_file.to_path_buf();
        tokio::spawn(async move {
            assert!(
                wait_for(Duration::from_secs(10), || read_pid(&pid_file).is_some()).await,
                "the command must have started"
            );
            tokio::task::spawn_blocking(gait_workflow::live_stop::kill_all)
                .await
                .unwrap();
        })
    };
    let outcome = tokio::time::timeout(
        Duration::from_secs(20),
        run_source(tmp, run_id, source, Arc::new(ScriptedTurnExecutor::new())),
    )
    .await
    .expect("the stopped run must end, not hang");
    stopper.await.unwrap();
    assert!(
        matches!(outcome, Ok(WorkflowOutcome::Stopped)),
        "{run_id}: {outcome:?}"
    );
    let pid = read_pid(pid_file).expect("pid recorded");
    assert!(
        wait_for(Duration::from_secs(5), || !pid_alive(pid)).await,
        "{run_id}: the command (pid {pid}) must be gone"
    );
}

/// A before hook running when a stop arrives is killed and cancels its step, for a
/// shell step and a turn step alike, whatever `onFail` says.
async fn a_hook_killed_by_a_stop_cancels_its_step() {
    for (run_id, step) in [
        (
            "stop-hook-shell",
            r#"gait.wf.shell({ id: "h", script: "echo x", onFail: "continue", hooks: { before: HOOK } })"#,
        ),
        (
            "stop-hook-turn",
            r#"gait.wf.turn({ id: "h", prompt: "x", onFail: "continue", hooks: { before: HOOK } })"#,
        ),
    ] {
        gait_workflow::live_stop::reset();
        let tmp = TempDir::new().unwrap();
        init_git_repo(tmp.path());
        let pid_file = tmp.path().join("HOOK_PID");
        let hook = serde_json::to_string(&announce_and_sleep(&pid_file)).unwrap();
        let source = format!(
            r#"
            const HOOK = {hook};
            await gait.wf.config({{ name: "t" }});
            await {step};
        "#
        );
        stop_while_command_runs(tmp.path(), run_id, &source, &pid_file).await;
        assert_only_cancelled(tmp.path(), run_id, "h");
    }
}

/// A record command running when a stop arrives is killed, and the run ends.
async fn a_record_command_is_killed_by_a_stop() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let pid_file = tmp.path().join("RECORD_PID");
    let command = serde_json::to_string(&announce_and_sleep(&pid_file)).unwrap();
    let source = format!(
        r#"
        await gait.wf.config({{ name: "t", record: {{ commands: [{{ id: "r", command: {command} }}] }} }});
    "#
    );
    stop_while_command_runs(tmp.path(), "stop-record", &source, &pid_file).await;
}

/// A stop request ends a live run from outside, without a signal: the running
/// command dies, the script can neither catch the stop nor start its next step,
/// and the log has no final event. The request's sender then holds the run's lock.
async fn a_stop_request_ends_a_run_the_script_cannot_catch() {
    let tmp = TempDir::new().unwrap();
    init_git_repo(tmp.path());
    let pid_file = tmp.path().join("SHELL_PID");
    let command = serde_json::to_string(&announce_and_sleep(&pid_file)).unwrap();
    std::fs::create_dir_all(tmp.path().join("workflows")).unwrap();
    std::fs::write(
        tmp.path().join("workflows").join("w.js"),
        format!(
            r#"
            await gait.wf.config({{ name: "w" }});
            try {{ await gait.wf.shell({{ id: "long", script: {command} }}); }} catch {{}}
            await gait.wf.shell({{ id: "later", script: "true" }});
        "#
        ),
    )
    .unwrap();

    let (id_tx, id_rx) = tokio::sync::oneshot::channel::<String>();
    let sender = {
        let runs = tmp.path().join("workflow-runs");
        let pid_file = pid_file.clone();
        tokio::spawn(async move {
            let run_dir = runs.join(id_rx.await.unwrap());
            assert!(
                wait_for(Duration::from_secs(10), || read_pid(&pid_file).is_some()).await,
                "the shell must have started"
            );
            tokio::task::spawn_blocking(move || {
                gait_workflow::run_stop::stop_and_lock(&run_dir, Duration::from_secs(20))
            })
            .await
            .unwrap()
            .unwrap()
        })
    };
    let mut id_tx = Some(id_tx);
    let mut started = |run_id: &str, _name: &str| {
        id_tx.take().unwrap().send(run_id.to_string()).unwrap();
    };
    let mut sink = gait_core::embed::CliSink::stdio(true);
    let (run_id, outcome) = tokio::time::timeout(
        Duration::from_secs(30),
        run_named(
            "w",
            vec![],
            LaunchEnv {
                gait_dir: tmp.path().to_path_buf(),
                codebase: tmp.path().to_path_buf(),
                started: &mut started,
                sink: &mut sink,
                observer: &mut gait_workflow::observer::NullObserver,
                exit_on_signal: false,
                ended_lock: None,
            },
        ),
    )
    .await
    .expect("the run must end, not hang")
    .expect("a stopped run is not a failed one");
    assert_eq!(outcome, WorkflowOutcome::Stopped);
    let lock = sender.await.unwrap();
    assert!(lock.is_some(), "the lock is free once the run has ended");

    let pid = read_pid(&pid_file).expect("pid recorded");
    assert!(
        wait_for(Duration::from_secs(5), || !pid_alive(pid)).await,
        "the shell (pid {pid}) must be gone"
    );
    assert_only_cancelled(tmp.path(), &run_id, "long");
    let runs = tmp.path().join("workflow-runs");
    let events = WorkflowRunLog::open(&runs, &run_id)
        .unwrap()
        .read_events()
        .unwrap();
    for event in &events {
        match &event.kind {
            Some(workflow_event::Kind::NodeStart(start)) => assert_eq!(start.node_id, "long"),
            Some(
                workflow_event::Kind::WorkflowComplete(_) | workflow_event::Kind::WorkflowError(_),
            ) => panic!("a stopped run has no final event: {event:?}"),
            _ => {}
        }
    }
    assert!(!runs.join(&run_id).join("stop_request").exists());
}

//! Task 1.3: run-level branch + worktree + run-lock under `workflow-runs/<run_id>/`.
//!
//! (a) `SessionLock` (reused as a generic RAII dir lock) rejects a second
//!     concurrent acquire on the same run dir — one executor per run.
//! (b) The positive path: after a headless `run_script` call (script engine),
//!     the run dir holds a `worktree/` on branch `run/<run_id>`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use gait_core::session::SessionLock;

use gait_workflow::script::{run_script, ScriptRunOpts};
use gait_workflow::turn_exec::testing::ScriptedTurnExecutor;

use tempfile::TempDir;

/// A trivial single-node shell workflow that completes offline (no model call).
const SHELL_JS: &str = r#"
await gait.wf.config({ name: "run-lock-test" });
await gait.wf.shell({ id: "step", script: "true" });
"#;

fn init_git_repo(gait_dir: &std::path::Path) {
    std::process::Command::new("git")
        .args(["init", "--initial-branch=main"])
        .current_dir(gait_dir)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "--allow-empty", "-m", "init"])
        .current_dir(gait_dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "t@t.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "t@t.com")
        .output()
        .unwrap();
}

#[tokio::test]
async fn second_executor_on_same_run_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let gait_dir = tmp.path().to_path_buf();
    init_git_repo(&gait_dir);

    let run_dir = gait_dir.join("workflow-runs").join("run-xyz");
    std::fs::create_dir_all(&run_dir).unwrap();
    let held = SessionLock::acquire(&run_dir);
    assert!(held.is_ok());
    let _held = held.ok();
    // A second acquire on the same run dir must hard-fail (one executor per run).
    let second = SessionLock::acquire(&run_dir);
    let err = second.err().unwrap();
    assert!(err.to_string().contains("already running"), "got: {err}");
}

#[tokio::test]
async fn run_script_creates_run_branch_and_worktree() {
    let tmp = TempDir::new().unwrap();
    let gait_dir = tmp.path().to_path_buf();
    init_git_repo(&gait_dir);

    let script_path = tmp.path().join("wf.js");
    std::fs::write(&script_path, SHELL_JS).unwrap();
    let run_id = "test-run-lock-001".to_string();

    let mut sink = gait_core::embed::CliSink::stdio(true);
    let outcome = run_script(
        ScriptRunOpts {
            script_path,
            run_id: run_id.clone(),
            gait_dir: gait_dir.clone(),
            codebase: gait_dir.clone(),
            args: vec![],
            force_rerun_nodes: vec![],
            force: false,
            turns: std::sync::Arc::new(ScriptedTurnExecutor::new()),
        },
        &mut sink,
        &mut gait_workflow::observer::NullObserver,
    )
    .await
    .unwrap();

    assert_eq!(outcome, gait_workflow::outcome::WorkflowOutcome::Completed);

    let run_dir = gait_dir.join("workflow-runs").join(&run_id);
    let worktree = run_dir.join("worktree");
    assert!(
        worktree.join(".git").exists(),
        "expected worktree/.git to exist at {}",
        worktree.display()
    );

    // Branch `run/<run_id>` must exist in the main repo.
    let repo = git2::Repository::open(&gait_dir).unwrap();
    assert!(
        repo.find_branch(&format!("run/{run_id}"), git2::BranchType::Local)
            .is_ok(),
        "expected branch run/{run_id} to exist"
    );

    // The lock must have been released once run_script returned.
    let _reacquire = SessionLock::acquire(&run_dir).unwrap();
}

/// While `run_script` waits out a busy run lock, a ticking task on the same
/// `current_thread` runtime must still advance. The lock's `acquire` sleeps
/// blocking inside `spawn_blocking`, so the runtime thread never blocks: the
/// ticker (20 x 2 ms = 40 ms, well inside the busy-retry window) finishes
/// before the call returns with the busy error.
#[tokio::test(flavor = "current_thread")]
async fn run_script_on_a_busy_run_lock_does_not_stall_the_runtime() {
    let tmp = TempDir::new().unwrap();
    let gait_dir = tmp.path().to_path_buf();
    init_git_repo(&gait_dir);

    let run_dir = gait_dir.join("workflow-runs").join("run-busy");
    std::fs::create_dir_all(&run_dir).unwrap();
    let _busy = SessionLock::acquire(&run_dir).unwrap();

    let script_path = tmp.path().join("wf.js");
    std::fs::write(&script_path, SHELL_JS).unwrap();

    let ticks = Arc::new(AtomicUsize::new(0));
    let ticker_ticks = ticks.clone();
    let ticker = tokio::spawn(async move {
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            ticker_ticks.fetch_add(1, Ordering::SeqCst);
        }
    });

    let mut sink = gait_core::embed::CliSink::stdio(true);
    let res = run_script(
        ScriptRunOpts {
            script_path,
            run_id: "run-busy".to_string(),
            gait_dir: gait_dir.clone(),
            codebase: gait_dir.clone(),
            args: vec![],
            force_rerun_nodes: vec![],
            force: false,
            turns: Arc::new(ScriptedTurnExecutor::new()),
        },
        &mut sink,
        &mut gait_workflow::observer::NullObserver,
    )
    .await;
    // Read the ticker IMMEDIATELY when the call returns: if `acquire` had
    // blocked the runtime thread instead of sleeping on the blocking pool,
    // the ticker would never have been polled.
    let observed = ticks.load(Ordering::SeqCst);
    let _ = ticker.await;
    assert_eq!(
        observed, 20,
        "the runtime stalled while the run lock was busy: {observed}/20 ticks"
    );
    assert!(res.is_err(), "the busy lock must fail the run: {res:?}");
    assert!(
        format!("{:#}", res.unwrap_err()).contains("already running"),
        "the failure must be the busy run lock"
    );
}

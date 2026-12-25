//! The ONE place that runs a named workflow (`<name>.js` → the script
//! engine) and how a run log is resumed (a `WorkflowStart` with a non-empty
//! `script_source` → the script engine).
//!
//! Both the CLI (`gait workflow run|continue`) and the REPL
//! (`/workflow` → `run_named_workflow`) go through this module, so the two
//! entry points can never disagree about which engine a name or a run log
//! selects.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gait_core::embed::TurnSink;
use gait_core::proto::gait::workflow::v1::workflow_event;
use gait_core::session::SessionLock;

use crate::observer::WorkflowObserver;
use crate::outcome::WorkflowOutcome;
use crate::script::{
    load_script, lock_run, resolve_script_continue, run_script_locked, ScriptContinueError,
    ScriptRunOpts,
};

/// Why a named run or a continue refused to start.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.workflow.launch")]
pub enum LaunchError {
    /// `<name>.js` does not exist (run), or no run log exists for the run
    /// id (continue).
    #[error("[gait] cannot read {workflows_dir}/{name}.js: no such workflow")]
    #[coded(code = "not_found", class = Logical)]
    NotFound {
        workflows_dir: PathBuf,
        name: String,
    },
    /// The name is not a plain file name.
    #[error(
        "[gait] invalid workflow name {name:?}: must be a plain file name (no path separators, no '..')"
    )]
    #[coded(code = "invalid_name", class = Logical)]
    InvalidName { name: String },
    /// The script changed on disk since the run started and `--force` was
    /// not passed.
    #[error(
        "[gait] the workflow script changed since this run started; start a new run, \
         or pass --force to resume with the logged source"
    )]
    #[coded(code = "script_drift", class = Logical)]
    ScriptDrift,
    /// The run log carries no usable start event.
    #[error("[gait] run log for {run_id} has no workflow script to resume")]
    #[coded(code = "no_start", class = Infrastructure)]
    NoStart { run_id: String },
    /// The engine itself failed after starting (or loading failed in a way
    /// that is not one of the cases above).
    /// The cause is the `source`, so its text is rendered once, by the chain.
    #[error("[gait] workflow run failed")]
    #[coded(code = "failed", class = Infrastructure)]
    Failed(#[source] anyhow::Error),
}

/// Reject a workflow name that is not a plain file name: not empty, not `.`
/// or `..`, and containing no path separators.
fn validate_name(name: &str) -> Result<(), LaunchError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(LaunchError::InvalidName { name: name.into() });
    }
    Ok(())
}

/// How the caller learns the run id: called once, when the run's lock is held and
/// before the engine starts, with the id that will be used, and the workflow name (the requested name for
/// `run_named`, the logged WorkflowStart `workflow` field for `continue_run`).
pub type Started<'a> = dyn FnMut(&str, &str) + 'a;

/// Everything the launch entry points need that is not run-specific: the two
/// directories, the start-notification callback, and the output sinks.
/// Bundling these keeps every launch helper at 7 or fewer parameters.
pub struct LaunchEnv<'a, 's> {
    pub gait_dir: PathBuf,
    pub codebase: PathBuf,
    pub started: &'a mut Started<'s>,
    pub sink: &'a mut dyn TurnSink,
    pub observer: &'a mut dyn WorkflowObserver,
    /// SIGINT/SIGTERM end the process (130/143) once the running turns and shell
    /// commands are stopped, as `gait workflow` needs. False for the REPL: its own
    /// signal handler ends the session and drops the run.
    pub exit_on_signal: bool,
    /// Where the engine leaves the run's lock, still held, when the run has ended.
    /// `None`: the lock is released then.
    pub ended_lock: Option<&'a mut Option<SessionLock>>,
}

/// Run a named workflow by file name: `<gait_dir>/workflows/<name>.js`.
/// Takes the run's lock, then calls `started` with the run id BEFORE the engine
/// starts. On failure the run id (if one was minted) is returned alongside
/// the error so the caller can still reference the run.
pub async fn run_named(
    name: &str,
    args: Vec<String>,
    env: LaunchEnv<'_, '_>,
) -> Result<(String, WorkflowOutcome), (Option<String>, LaunchError)> {
    if let Err(e) = validate_name(name) {
        return Err((None, e));
    }
    let workflows_dir = env.gait_dir.join("workflows");
    let script_path = workflows_dir.join(format!("{name}.js"));
    if script_path.is_file() {
        let run_id = gait_turn_runner::mint_run_id(name);
        let run_lock = match lock_run(&env.gait_dir, &run_id, &script_path).await {
            Ok(run_lock) => run_lock,
            Err(e) => return Err((Some(run_id), LaunchError::Failed(e))),
        };
        (env.started)(&run_id, name);
        return run_script_engine(
            run_lock,
            script_path,
            run_id.clone(),
            args,
            false,
            vec![],
            env,
        )
        .await
        .map(|outcome| (run_id.clone(), outcome))
        .map_err(|e| (Some(run_id), LaunchError::Failed(e)));
    }
    Err((
        None,
        LaunchError::NotFound {
            workflows_dir,
            name: name.to_string(),
        },
    ))
}

/// The script engine for a fresh (or resumed-by-id) named run. `run_lock` is
/// released, or left in `ended_lock`, once everything the run started has been
/// stopped.
async fn run_script_engine(
    run_lock: SessionLock,
    script_path: PathBuf,
    run_id: String,
    args: Vec<String>,
    force: bool,
    force_rerun: Vec<String>,
    env: LaunchEnv<'_, '_>,
) -> anyhow::Result<WorkflowOutcome> {
    let LaunchEnv {
        gait_dir,
        codebase,
        sink,
        observer,
        exit_on_signal,
        ended_lock,
        ..
    } = env;
    let turns = Arc::new(crate::script_turns::ScriptTurnExecutor::new(
        gait_dir.clone(),
        codebase.clone(),
        run_id.clone(),
    ));
    // An interrupted run takes the brain and the brain's children with it
    // instead of orphaning them.
    crate::live_stop::reset();
    let stop_handler = install_stop_handler(exit_on_signal);
    let outcome = run_script_locked(
        ScriptRunOpts {
            script_path,
            run_id: run_id.clone(),
            gait_dir,
            codebase,
            args,
            force_rerun_nodes: force_rerun,
            force,
            turns,
        },
        &run_lock,
        sink,
        observer,
    )
    .await;
    stop_handler.run_ended().await;
    if let Some(ended_lock) = ended_lock {
        *ended_lock = Some(run_lock);
    }
    outcome
}

/// How long a signalled process waits for the engine to log the stopped steps.
/// A script that never yields (a plain JS loop) cannot end by itself.
const RUN_END_LIMIT: Duration = Duration::from_secs(2);

/// The task that waits for this run's stop signal.
struct StopHandler {
    task: tokio::task::JoinHandle<()>,
    /// A signal arrived. Not `live_stop::is_stopping`, which a stop request sets
    /// too: the task would wait for a signal that never comes.
    signalled: Arc<AtomicBool>,
    run_ended: Arc<tokio::sync::Notify>,
}

impl StopHandler {
    /// The engine has returned. After a signal this waits for the handler, which
    /// with `exit_on_signal` ends the process here.
    async fn run_ended(self) {
        let signalled = self.signalled.load(Ordering::SeqCst);
        if !signalled {
            // A signal now belongs to the caller (the CLI's own handler, the
            // REPL's, or the default disposition), not to a dead run.
            self.task.abort();
        }
        // A timed-out turn's SIGKILL runs on a background thread: wait for it.
        let _ = tokio::task::spawn_blocking(crate::live_stop::join_pending).await;
        if signalled {
            self.run_ended.notify_one();
            let _ = self.task.await;
        }
    }
}

/// Install this run's stop handler: the first SIGINT/SIGTERM stops every turn and
/// shell command in flight (SIGTERM to each process group, then SIGKILL about
/// 300 ms later), and the engine ends the run as stopped.
/// With `exit_on_signal` the process then ends with the signal's conventional
/// status (130, 143), as the one-shot `gait` run does, also when the engine does
/// not end: a registered tokio signal replaces the default disposition, so no
/// other signal could end it. Without it (the REPL) ending is up to the caller.
/// A step already journaled stays so: `gait workflow continue` resumes from it.
fn install_stop_handler(exit_on_signal: bool) -> StopHandler {
    let signalled = Arc::new(AtomicBool::new(false));
    let run_ended = Arc::new(tokio::sync::Notify::new());
    let (signal_seen, ended) = (Arc::clone(&signalled), Arc::clone(&run_ended));
    let task = tokio::spawn(async move {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut sigint), Ok(mut sigterm)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) else {
            // No signal subscription available: nothing this run can add. The
            // default disposition (or the caller's handler) still ends the
            // process.
            return;
        };
        let status = tokio::select! {
            _ = sigint.recv() => 130,
            _ = sigterm.recv() => 143,
        };
        signal_seen.store(true, Ordering::SeqCst);
        // `kill` blocks through its SIGTERM-to-SIGKILL escalation: keep it off
        // the runtime's worker threads.
        let _ = tokio::task::spawn_blocking(crate::live_stop::kill_all).await;
        if exit_on_signal {
            // Past the limit the engine is stuck in the script: exit anyway.
            let _ = tokio::time::timeout(RUN_END_LIMIT, ended.notified()).await;
            std::process::exit(status);
        }
    });
    StopHandler {
        task,
        signalled,
        run_ended,
    }
}

/// Resume a run by id, choosing the engine from the run log itself: a
/// `WorkflowStart` with a non-empty `script_source` resumes as a script run
/// (with a drift check against the logged script path). Takes the run's lock,
/// then calls `started` with the run id before the engine starts.
pub async fn continue_run(
    run_id: &str,
    force: bool,
    force_rerun: Vec<String>,
    env: LaunchEnv<'_, '_>,
) -> Result<WorkflowOutcome, LaunchError> {
    let run_log = crate::run_log::WorkflowRunLog::open(
        &env.gait_dir.join(gait_core::workflow_runs::RUNS_DIR),
        run_id,
    )
    .map_err(LaunchError::Failed)?;
    let events = run_log.read_events().map_err(LaunchError::Failed)?;

    let start = events.iter().find_map(|e| match &e.kind {
        Some(workflow_event::Kind::WorkflowStart(s)) => Some(s.clone()),
        _ => None,
    });
    let Some(start) = start else {
        return Err(LaunchError::NoStart {
            run_id: run_id.into(),
        });
    };

    continue_script_run(run_id, force, force_rerun, start, &events, env).await
}

/// Resume a script run: drift-check the disk script against the logged source
/// FIRST (so drift is reported even before any engine touches the run), then
/// run the script engine with the logged path and the SAME run id.
async fn continue_script_run(
    run_id: &str,
    force: bool,
    force_rerun: Vec<String>,
    start: gait_core::proto::gait::workflow::v1::WorkflowStart,
    events: &[gait_core::proto::gait::workflow::v1::WorkflowEvent],
    env: LaunchEnv<'_, '_>,
) -> Result<WorkflowOutcome, LaunchError> {
    let script_path = PathBuf::from(&start.script_path);
    let disk = load_script(&script_path).ok();
    let resolved = resolve_script_continue(events, disk.as_ref(), force).map_err(|e| match e {
        ScriptContinueError::Drift { .. } => LaunchError::ScriptDrift,
        ScriptContinueError::NotAScriptRun => LaunchError::NoStart {
            run_id: run_id.into(),
        },
    })?;

    if force && disk.is_some() {
        gait_core::err_line!(
            "[gait workflow] --force: resuming the ORIGINAL logged script (ignoring on-disk edits)"
        );
    }
    let run_lock = lock_run(&env.gait_dir, run_id, &script_path)
        .await
        .map_err(LaunchError::Failed)?;
    (env.started)(run_id, &start.workflow);

    run_script_engine(
        run_lock,
        script_path,
        run_id.to_string(),
        resolved.args,
        force,
        force_rerun,
        env,
    )
    .await
    .map_err(LaunchError::Failed)
}

#[cfg(test)]
mod coded_error_tests {
    use super::LaunchError;

    #[test]
    fn workflow_launch_codes_are_unique() {
        coded_error::check_codes("gait.workflow.launch.", &[LaunchError::ALL_CODES]).unwrap();
    }
}

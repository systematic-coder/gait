//! `gait workflow <run|list|continue|abort|log>` commands.
//! Pulled out of gait-bin so the bin can become a thin dispatcher.

use clap::Parser;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::cli::error::{CliError, CliResult};
use gait_core::proto::gait::workflow::v1::{workflow_event::Kind, NodeErrorKind, WorkflowEvent};
use gait_core::session::SessionLock;
use gait_workflow::observer::CliObserver;
use gait_workflow::run_log::WorkflowRunLog;
use gait_workflow::state::reconstruct_state;
use gait_workflow::types::{render_dts, DTS_FILE_NAME};
use gait_workflow::WorkflowOutcome;

/// `gait workflow <run|list|continue|abort|log>` subcommand.
#[derive(Parser, Debug)]
#[command(no_binary_name = true)]
pub struct WorkflowArgs {
    /// Gait dir (falls back to $GAIT_DIR)
    #[arg(long, env = "GAIT_DIR")]
    pub gait_dir: Option<PathBuf>,
    /// Action: run | list | continue | abort | log
    pub action: Option<String>,
    /// Remaining args (workflow name, id, …)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub rest: Vec<String>,
    /// Applies to `list`/`abort` only — `run`/`continue` stream
    /// turn output through `CliSink` (always compact, no pretty option) and
    /// `log` streams one compact JSON object per event (NDJSON; pretty would
    /// break line-per-event streaming).
    #[arg(long)]
    pub pretty: bool,
}
/// Pull a `--gait-dir <path>` or `--gait-dir=<path>` pair out of `rest`,
/// returning the extracted path (if any) and the remaining tokens.
///
/// Why this exists: `WorkflowArgs.rest` is a `#[arg(trailing_var_arg = true)]`
/// catch-all. Once clap starts consuming positionals into it, it swallows
/// every later token verbatim — including a `--gait-dir <path>` typed after
/// the action/name, e.g. `gait workflow run somename --gait-dir /path`
/// (the exact usage README.md and docs/cli-audit.md document). That flag
/// then never reaches `WorkflowArgs.gait_dir`, and `cmd_workflow` silently
/// falls back to `$GAIT_DIR`. This scans `rest` for that swallowed flag and
/// recovers it, so `--gait-dir` works regardless of where it's typed —
/// right after `workflow` (already worked) or trailing after the
/// action/rest (previously broken).
fn extract_gait_dir_from_rest(rest: &[String]) -> (Option<PathBuf>, Vec<String>) {
    let mut found: Option<PathBuf> = None;
    let mut remaining = Vec::with_capacity(rest.len());
    let mut i = 0;
    while i < rest.len() {
        if rest[i] == "--gait-dir" {
            if let Some(value) = rest.get(i + 1) {
                found = Some(PathBuf::from(value));
                i += 2;
                continue;
            }
        } else if let Some(value) = rest[i].strip_prefix("--gait-dir=") {
            found = Some(PathBuf::from(value));
            i += 1;
            continue;
        }
        remaining.push(rest[i].clone());
        i += 1;
    }
    (found, remaining)
}

/// Same problem `extract_gait_dir_from_rest` solves, for the boolean
/// `--pretty` flag: `WorkflowArgs.rest`'s `trailing_var_arg` swallows a
/// `--pretty` typed after the action (`gait workflow list --pretty`) before
/// it can reach `WorkflowArgs.pretty`.
fn extract_pretty_from_rest(rest: &[String]) -> (bool, Vec<String>) {
    let mut found = false;
    let mut remaining = Vec::with_capacity(rest.len());
    for tok in rest {
        if tok == "--pretty" {
            found = true;
        } else {
            remaining.push(tok.clone());
        }
    }
    (found, remaining)
}

/// Priority between `WorkflowArgs.gait_dir` (a leading `--gait-dir`, or
/// clap's `env = "GAIT_DIR"` fallback if no leading flag was given at all)
/// and a `--gait-dir` recovered from `rest` by `extract_gait_dir_from_rest`.
/// The recovered value must win: clap's `env` fallback populates
/// `WorkflowArgs.gait_dir` from `$GAIT_DIR` whenever no *leading* flag is
/// present, which is indistinguishable from "the user really meant the env
/// default" — but a `--gait-dir` typed after the action and swallowed into
/// `rest` is an explicit, deliberate choice that must not be shadowed by an
/// env var the user may not even know is set.
fn resolve_workflow_gait_dir(
    cli_field: Option<PathBuf>,
    from_rest: Option<PathBuf>,
) -> Option<PathBuf> {
    from_rest.or(cli_field)
}

pub async fn cmd_workflow(args: WorkflowArgs) -> anyhow::Result<u8> {
    let (gait_dir_from_rest, rest) = extract_gait_dir_from_rest(&args.rest);
    let (pretty_from_rest, rest) = extract_pretty_from_rest(&rest);
    let pretty = args.pretty || pretty_from_rest;
    let gait_dir = crate::cli::args::resolve_gait_dir_from(resolve_workflow_gait_dir(
        args.gait_dir.clone(),
        gait_dir_from_rest,
    ))
    .map_err(|error| CliError::not_found(format!("[gait] {error}")))?;
    let sub = args.action.as_deref().unwrap_or("");
    let mut run_lock = None;
    let result = match sub {
        "run" => run_holding_lock(&rest, gait_dir, &mut run_lock).await,
        "list" => cmd_workflow_list(&rest, gait_dir, pretty).map(|()| 0u8),
        "continue" => continue_holding_lock(&rest, gait_dir, &mut run_lock).await,
        "abort" => cmd_workflow_abort(&rest, gait_dir, pretty).map(|()| 0u8),
        "log" => cmd_workflow_log(&rest, gait_dir).map(|()| 0u8),
        "types" => cmd_workflow_types(&rest, gait_dir, pretty).map(|()| 0u8),
        _ => Err(CliError::usage(
            "[gait] usage: gait workflow <run|list|continue|abort|log|types>",
        )),
    };
    // Never released: whoever gets the lock next (`abort`) then knows that this
    // process has ended or is ending.
    std::mem::forget(run_lock);
    result
}

/// `gait workflow types`: write the generated TypeScript declarations for
/// workflow scripts (`gait.d.ts`) into `<gait_dir>/workflows/` and print the
/// written path as the JSON result. An unexpected extra argument is a usage
/// error.
pub fn cmd_workflow_types(argv: &[String], gait_dir: PathBuf, pretty: bool) -> CliResult {
    if let Some(extra) = argv.first() {
        return Err(CliError::usage(format!(
            "[gait] usage: gait workflow types (unexpected argument: {extra})"
        )));
    }
    let workflows_dir = gait_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir).map_err(|e| {
        CliError::failed(format!(
            "[gait] cannot create {}: {}",
            workflows_dir.display(),
            e
        ))
    })?;
    let path = workflows_dir.join(DTS_FILE_NAME);
    std::fs::write(&path, render_dts())
        .map_err(|e| CliError::failed(format!("[gait] cannot write {}: {}", path.display(), e)))?;
    gait_core::out_line!(
        "{}",
        gait_ops::render_json(
            &serde_json::json!({"path": path.display().to_string()}),
            pretty
        )
    );
    Ok(())
}

/// The options of `run` that come before the workflow name.
#[derive(Default)]
struct RunOptions {
    run_id_file: Option<PathBuf>,
    lock_file: Option<PathBuf>,
}

/// Pull the leading `--run-id-file` / `--lock-file` options (`--opt PATH` or
/// `--opt=PATH`) off the `run` argv. Only tokens before the workflow name
/// count: everything after the name belongs to the workflow script.
fn extract_run_options(argv: &[String]) -> anyhow::Result<(RunOptions, Vec<String>)> {
    let mut found = RunOptions::default();
    let mut i = 0;
    while i < argv.len() {
        let (option, inline) = match argv[i].split_once('=') {
            Some((option, value)) => (option, Some(value)),
            None => (argv[i].as_str(), None),
        };
        let slot = match option {
            "--run-id-file" => &mut found.run_id_file,
            "--lock-file" => &mut found.lock_file,
            _ => break,
        };
        let value = inline.or_else(|| {
            i += 1;
            argv.get(i).map(String::as_str)
        });
        match value {
            Some(v) if !v.is_empty() && !v.starts_with('-') => *slot = Some(PathBuf::from(v)),
            _ => return Err(CliError::usage(format!("[gait] {option} needs a path"))),
        }
        i += 1;
    }
    Ok((found, argv[i..].to_vec()))
}

/// Exit code of `run --lock-file` when another run holds the lock.
const RUN_LOCK_HELD_EXIT: u8 = 73;

/// Exit code of `run` and `continue` when the run was stopped, as after a SIGTERM.
const RUN_STOPPED_EXIT: u8 = 143;

/// The exit code for how a run ended, after saying so if it is not complete.
fn outcome_exit(outcome: WorkflowOutcome) -> u8 {
    match outcome {
        WorkflowOutcome::Completed => 0,
        WorkflowOutcome::GatePaused => {
            gait_core::err_line!("[gait workflow] paused at gate");
            2
        }
        WorkflowOutcome::Stopped => {
            gait_core::err_line!("[gait workflow] stopped");
            RUN_STOPPED_EXIT
        }
    }
}

/// Lock `path` until this process ends and write the process id into it.
/// `false`: another run holds the lock, which is reported; the file is left
/// as it was.
fn take_run_lock(path: &Path) -> anyhow::Result<bool> {
    let failed =
        |e: std::io::Error| CliError::failed(format!("[gait] cannot lock {}: {e}", path.display()));
    // Not truncated on open: the content belongs to whoever holds the lock.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(failed)?;
    match gait_core::session::lock::try_lock_with_retry(&file) {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let holder = std::io::read_to_string(&file)
                .ok()
                .and_then(|text| text.trim().parse::<u32>().ok())
                .map_or_else(|| "?".to_string(), |pid| pid.to_string());
            gait_core::err_line!(
                "[gait] --lock-file {} is held by another run (pid {holder})",
                path.display()
            );
            return Ok(false);
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(failed(e)),
    }
    file.set_len(0)
        .and_then(|()| write!(file, "{}", std::process::id()))
        .map_err(failed)?;
    // Never closed: the lock lasts until the process ends. The descriptor is
    // close-on-exec, so no command this process starts keeps it.
    std::mem::forget(file);
    Ok(true)
}

/// Temp file next to `path` (unique per process) used for the atomic write.
fn run_id_tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    PathBuf::from(tmp)
}

/// Fail early if `path` cannot be written, without creating `path` itself.
fn probe_run_id_file(path: &Path) -> anyhow::Result<()> {
    if path.is_dir() {
        return Err(CliError::usage(format!(
            "[gait] --run-id-file {} is a directory",
            path.display()
        )));
    }
    let tmp = run_id_tmp_path(path);
    std::fs::write(&tmp, "")
        .and_then(|()| std::fs::remove_file(&tmp))
        .map_err(|e| CliError::failed(format!("[gait] cannot write {}: {e}", path.display())))
}

/// Write `id` to `path` atomically (temp file + rename), so a reader never
/// sees a partial id; the temp file is removed if the rename fails.
fn write_run_id_file(path: &Path, id: &str) -> anyhow::Result<()> {
    let tmp = run_id_tmp_path(path);
    let result = std::fs::write(&tmp, id).and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        // The write may have failed before the temp file was created; absent is fine.
        if let Err(err) = std::fs::remove_file(&tmp) {
            if err.kind() != std::io::ErrorKind::NotFound {
                gait_core::err_line!("[gait] warning: could not remove {}: {err}", tmp.display());
            }
        }
    }
    result.map_err(|e| CliError::failed(format!("[gait] cannot write {}: {e}", path.display())))
}

/// `gait workflow run`, releasing the run's lock when the run has ended.
pub async fn cmd_workflow_run(argv: &[String], gait_dir: PathBuf) -> anyhow::Result<u8> {
    run_holding_lock(argv, gait_dir, &mut None).await
}

/// `gait workflow run`, leaving the lock of the ended run in `run_lock`.
async fn run_holding_lock(
    argv: &[String],
    gait_dir: PathBuf,
    run_lock: &mut Option<SessionLock>,
) -> anyhow::Result<u8> {
    let (options, argv) = extract_run_options(argv)?;
    let run_id_file = options.run_id_file;
    let name = match argv.first() {
        Some(n) => n.clone(),
        None => {
            return Err(CliError::usage(
                "[gait] usage: gait workflow run [--run-id-file PATH] [--lock-file PATH] <name> [args...]",
            ))
        }
    };
    let args: Vec<String> = argv[1..].to_vec();
    // Before the run exists and before the run id file is touched.
    if let Some(path) = &options.lock_file {
        if !take_run_lock(path)? {
            return Ok(RUN_LOCK_HELD_EXIT);
        }
    }
    // Fail before the run exists if the path is unwritable.
    if let Some(path) = &run_id_file {
        probe_run_id_file(path)?;
    }

    let mut sink = gait_core::embed::CliSink::stdio(false);
    let env = gait_workflow::launch::LaunchEnv {
        gait_dir: gait_dir.clone(),
        codebase: gait_dir.join("codebase"),
        started: &mut |run_id, wf_name| {
            gait_core::err_line!("[gait workflow] starting {wf_name} as session {run_id}");
            if let Some(path) = &run_id_file {
                if let Err(e) = write_run_id_file(path, run_id) {
                    gait_core::err_line!("{e}");
                }
            }
        },
        sink: &mut sink,
        observer: &mut CliObserver,
        exit_on_signal: true,
        ended_lock: Some(run_lock),
    };
    match gait_workflow::launch::run_named(&name, args, env).await {
        Ok((_run_id, outcome)) => Ok(outcome_exit(outcome)),
        Err((_run_id, e)) => Err(launch_error(e)),
    }
}

/// Map a `launch::LaunchError` to today's `CliError` classes.
fn launch_error(e: gait_workflow::launch::LaunchError) -> anyhow::Error {
    match e {
        gait_workflow::launch::LaunchError::Failed(e) => {
            CliError::failed_with("[gait workflow] error", e)
        }
        e => coded_error::into_anyhow(e),
    }
}

/// One per-run summary for `workflow_list_json`.
#[derive(Debug, PartialEq)]
struct RunSummary {
    run_id: String,
    name: String,
    status: String,
    /// An engine is running it now.
    live: bool,
}

/// The status of a live run whose log has no event yet.
const STARTING: &str = "starting";

fn collect_workflow_summaries(workflow_runs_dir: &Path) -> Vec<RunSummary> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(workflow_runs_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let Some(run_id) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        // Asked before the log is read: a run that ends in between then shows
        // its final status, never "running" with no engine.
        let live = SessionLock::is_running(&entry.path());
        let events = match WorkflowRunLog::open(workflow_runs_dir, &run_id) {
            Ok(log) => match log.read_events() {
                Ok(events) => events,
                // A run whose log cannot be read is skipped.
                Err(_) => continue,
            },
            Err(_) => Vec::new(),
        };
        let (name, status) = if !events.is_empty() {
            let state = reconstruct_state(&events);
            (
                state.workflow_name.clone(),
                state.workflow_status().to_string(),
            )
        } else if live {
            (String::new(), STARTING.to_string())
        } else {
            continue;
        };
        out.push(RunSummary {
            run_id,
            name,
            status,
            live,
        });
    }
    out
}

/// Why `open` failed for `workflow_id`: "not found".
fn open_failure(workflow_id: &str) -> anyhow::Error {
    CliError::not_found(format!(
        "[gait] no run log found for workflow {}",
        workflow_id
    ))
}

/// Why `read_events` failed for `workflow_id`: the read error itself (never
/// swallowed, nothing is written).
fn read_failure(workflow_id: &str, err: &anyhow::Error) -> anyhow::Error {
    CliError::failed(format!(
        "[gait] workflow {}: failed to read its run log: {}",
        workflow_id, err
    ))
}

pub fn cmd_workflow_list(_argv: &[String], gait_dir: PathBuf, pretty: bool) -> CliResult {
    let value = workflow_list_json(&gait_dir);
    gait_core::out_line!("{}", gait_ops::render_json(&value, pretty));
    Ok(())
}

/// Build the JSON value `cmd_workflow_list` prints: `{"runs": [...]}` with
/// one entry per live run or non-empty run log under `<gait_dir>/workflow-runs`.
pub fn workflow_list_json(gait_dir: &Path) -> serde_json::Value {
    let summaries = collect_workflow_summaries(&gait_dir.join(gait_core::workflow_runs::RUNS_DIR));
    let runs: Vec<serde_json::Value> = summaries
        .into_iter()
        .map(|summary| {
            serde_json::json!({
                "run_id": summary.run_id,
                "name": summary.name,
                "status": summary.status,
                "live": summary.live
            })
        })
        .collect();
    serde_json::json!({"runs": runs})
}

/// `gait workflow continue <run-id> [--force] [--force-rerun <step-id>]...`
#[derive(clap::Parser, Debug)]
#[command(no_binary_name = true)]
struct ContinueArgs {
    /// Workflow run id to resume.
    run_id: String,
    /// Resume the script saved in the run log even if the file on disk
    /// changed. Without this, an edited script is a hard error.
    #[arg(long)]
    force: bool,
    /// Accept re-running a step that was still running when this workflow was
    /// interrupted (its earlier side effects are not undone). Must name the
    /// exact step id reported by the error. Repeatable, once per step.
    #[arg(long)]
    force_rerun: Vec<String>,
}

/// clap's error without its final newline, which `report` adds.
#[derive(Debug)]
struct ArgumentError(clap::Error);

impl std::fmt::Display for ArgumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.to_string().trim_end_matches('\n'))
    }
}

impl std::error::Error for ArgumentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.0)
    }
}

/// `gait workflow continue`, releasing the run's lock when the run has ended.
pub async fn cmd_workflow_continue(argv: &[String], gait_dir: PathBuf) -> anyhow::Result<u8> {
    continue_holding_lock(argv, gait_dir, &mut None).await
}

/// `gait workflow continue`, leaving the lock of the ended run in `run_lock`.
async fn continue_holding_lock(
    argv: &[String],
    gait_dir: PathBuf,
    run_lock: &mut Option<SessionLock>,
) -> anyhow::Result<u8> {
    let parsed = ContinueArgs::try_parse_from(argv)
        .map_err(|e| CliError::usage_with("[gait] workflow continue", ArgumentError(e)))?;
    let workflow_id = parsed.run_id;

    // The log must be openable BEFORE the engine is chosen; the engine
    // decision lives in launch.rs.
    let run_log = match gait_workflow::run_log::WorkflowRunLog::open(
        &gait_dir.join(gait_core::workflow_runs::RUNS_DIR),
        &workflow_id,
    ) {
        Ok(l) => l,
        Err(_) => return Err(open_failure(&workflow_id)),
    };
    if let Err(e) = run_log.read_events() {
        return Err(read_failure(&workflow_id, &e));
    }

    let mut sink = gait_core::embed::CliSink::stdio(false);
    let env = gait_workflow::launch::LaunchEnv {
        gait_dir: gait_dir.clone(),
        codebase: gait_dir.join("codebase"),
        started: &mut |run_id, name| {
            gait_core::err_line!("[gait workflow] resuming {name} ({run_id})")
        },
        sink: &mut sink,
        observer: &mut CliObserver,
        exit_on_signal: true,
        ended_lock: Some(run_lock),
    };
    match gait_workflow::launch::continue_run(
        &workflow_id,
        parsed.force,
        parsed.force_rerun.clone(),
        env,
    )
    .await
    {
        Ok(outcome) => Ok(outcome_exit(outcome)),
        Err(e) => Err(launch_error(e)),
    }
}

/// How long `abort` waits for a live run to stop.
const ABORT_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The step that was running when the run ended: one the log leaves open, or the
/// one a stop cancelled last. Empty when there is none.
fn interrupted_step(events: &[WorkflowEvent]) -> String {
    if let Some(open) = reconstruct_state(events).open_node() {
        return open.to_string();
    }
    match events.last().and_then(|event| event.kind.as_ref()) {
        Some(Kind::NodeError(e)) if e.kind == NodeErrorKind::Cancelled as i32 => e.node_id.clone(),
        _ => String::new(),
    }
}

/// End the run: stop its engine if one is live (for up to `limit`), then record
/// the abort in the log, which makes the run "failed". A completed run stays as it
/// is. Returns what was done. The log is only touched under the run's lock.
fn abort_run(
    gait_dir: &Path,
    workflow_id: &str,
    limit: std::time::Duration,
) -> anyhow::Result<&'static str> {
    let runs_dir = gait_dir.join(gait_core::workflow_runs::RUNS_DIR);
    let run_dir = runs_dir.join(workflow_id);
    // A run id is one plain folder name.
    let is_plain_name =
        Path::new(workflow_id).file_name() == Some(std::ffi::OsStr::new(workflow_id));
    if !is_plain_name || !run_dir.is_dir() {
        return Err(CliError::not_found(format!(
            "[gait] no workflow run {workflow_id}"
        )));
    }
    let abort_failure =
        |e: anyhow::Error| CliError::failed(format!("[gait] cannot abort {workflow_id}: {e:#}"));
    let Some(_run_lock) =
        gait_workflow::run_stop::stop_and_lock(&run_dir, limit).map_err(abort_failure)?
    else {
        return Err(CliError::failed(format!(
            "[gait] workflow {workflow_id} is still running: it did not stop within {} s",
            limit.as_secs()
        )));
    };
    // The engine may have been stopped before it created its log.
    let run_log = if run_dir.join("log.jsonl").exists() {
        WorkflowRunLog::open(&runs_dir, workflow_id)
    } else {
        WorkflowRunLog::create(&runs_dir, workflow_id)
    }
    .map_err(abort_failure)?;
    let events = run_log
        .read_events()
        .map_err(|e| read_failure(workflow_id, &e))?;
    if events
        .iter()
        .any(|event| matches!(event.kind, Some(Kind::WorkflowComplete(_))))
    {
        return Ok("already_completed");
    }
    run_log
        .workflow_error(workflow_id, &interrupted_step(&events), "aborted by user")
        .map_err(abort_failure)?;
    Ok("aborted")
}

/// Refuse to abort a live run from one of its own commands: the stop would end
/// this process before it could record the abort. `own_run` is the `WORKFLOW_ID` of
/// this process, which gait gives to shell steps, hooks and record commands.
fn refuse_own_run(
    gait_dir: &Path,
    workflow_id: &str,
    own_run: Option<&std::ffi::OsStr>,
) -> CliResult {
    let run_dir = gait_dir
        .join(gait_core::workflow_runs::RUNS_DIR)
        .join(workflow_id);
    if own_run == Some(std::ffi::OsStr::new(workflow_id)) && SessionLock::is_running(&run_dir) {
        return Err(CliError::failed(format!(
            "[gait] cannot abort {workflow_id} from inside it: this command is part of that run \
             (WORKFLOW_ID). Fail the step instead, or abort from outside the run"
        )));
    }
    Ok(())
}

pub fn cmd_workflow_abort(argv: &[String], gait_dir: PathBuf, pretty: bool) -> CliResult {
    let workflow_id = match argv.first() {
        Some(id) => id.clone(),
        None => {
            return Err(CliError::usage(
                "[gait] usage: gait workflow abort <workflow-id>",
            ))
        }
    };

    refuse_own_run(
        &gait_dir,
        &workflow_id,
        std::env::var_os("WORKFLOW_ID").as_deref(),
    )?;
    let action = abort_run(&gait_dir, &workflow_id, ABORT_LIMIT)?;
    gait_core::out_line!(
        "{}",
        gait_ops::render_json(
            &serde_json::json!({"workflow_id": workflow_id, "action": action}),
            pretty
        )
    );
    Ok(())
}

pub fn cmd_workflow_log(argv: &[String], gait_dir: PathBuf) -> CliResult {
    let workflow_id = match argv.first() {
        Some(id) => id.clone(),
        None => {
            return Err(CliError::usage(
                "[gait] usage: gait workflow log <workflow-id>",
            ))
        }
    };
    let lines = workflow_log_lines(&gait_dir, &workflow_id);
    for line in &lines {
        gait_core::out_line!("{line}");
    }
    Ok(())
}

/// Produce the JSON lines `cmd_workflow_log` prints: one compact JSON
/// object per event in `<gait_dir>/workflow-runs/<run_id>/log.jsonl`.
pub fn workflow_log_lines(gait_dir: &Path, run_id: &str) -> Vec<String> {
    let workflow_runs_dir = gait_dir.join(gait_core::workflow_runs::RUNS_DIR);
    match gait_workflow::run_log::WorkflowRunLog::open(&workflow_runs_dir, run_id) {
        Ok(log) => log
            .read_events()
            .map(|ev| {
                ev.iter()
                    .map(|event| serde_json::to_string(event).unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod gait_dir_extraction_tests {
    use super::extract_gait_dir_from_rest;
    use std::path::PathBuf;

    #[test]
    fn finds_and_strips_a_space_separated_gait_dir() {
        let rest = vec![
            "somename".to_string(),
            "--gait-dir".to_string(),
            "/tmp/x".to_string(),
        ];
        let (found, remaining) = extract_gait_dir_from_rest(&rest);
        assert_eq!(found, Some(PathBuf::from("/tmp/x")));
        assert_eq!(remaining, vec!["somename".to_string()]);
    }

    #[test]
    fn finds_and_strips_an_equals_form_gait_dir() {
        let rest = vec!["somename".to_string(), "--gait-dir=/tmp/x".to_string()];
        let (found, remaining) = extract_gait_dir_from_rest(&rest);
        assert_eq!(found, Some(PathBuf::from("/tmp/x")));
        assert_eq!(remaining, vec!["somename".to_string()]);
    }

    #[test]
    fn leaves_rest_untouched_when_no_gait_dir_present() {
        let rest = vec!["somename".to_string(), "extra-arg".to_string()];
        let (found, remaining) = extract_gait_dir_from_rest(&rest);
        assert_eq!(found, None);
        assert_eq!(remaining, rest);
    }

    // -- gait_dir priority (bug: env-populated CLI field was winning over an
    // explicit --gait-dir recovered from `rest`) --

    #[test]
    fn rest_extracted_gait_dir_wins_over_env_populated_cli_field() {
        // Simulates `$GAIT_DIR` being set in the environment (so clap's
        // `env = "GAIT_DIR"` populates `WorkflowArgs.gait_dir` even though the
        // user never passed a leading --gait-dir) while the user ALSO typed
        // `--gait-dir <path>` after the action, where trailing_var_arg
        // swallows it into `rest` before `extract_gait_dir_from_rest` pulls
        // it back out. The explicit, recovered value must win.
        let cli_field_from_env = Some(PathBuf::from("/env/default"));
        let from_rest = Some(PathBuf::from("/explicit/from/rest"));
        assert_eq!(
            super::resolve_workflow_gait_dir(cli_field_from_env, from_rest),
            Some(PathBuf::from("/explicit/from/rest"))
        );
    }

    #[test]
    fn env_populated_cli_field_used_when_nothing_recovered_from_rest() {
        let cli_field_from_env = Some(PathBuf::from("/env/default"));
        assert_eq!(
            super::resolve_workflow_gait_dir(cli_field_from_env, None),
            Some(PathBuf::from("/env/default"))
        );
    }

    #[test]
    fn none_when_neither_source_has_a_value() {
        assert_eq!(super::resolve_workflow_gait_dir(None, None), None);
    }
}

#[cfg(test)]
mod continue_arg_tests {
    use super::ContinueArgs;
    use clap::Parser;
    #[test]
    fn continue_args_parse_force_flag() {
        let a = ContinueArgs::try_parse_from(["run-1", "--force"]).unwrap();
        assert_eq!(a.run_id, "run-1");
        assert!(a.force);
        let b = ContinueArgs::try_parse_from(["run-1"]).unwrap();
        assert!(!b.force);
    }

    #[test]
    fn continue_args_parse_force_rerun_repeatable() {
        let a = ContinueArgs::try_parse_from(["run-1"]).unwrap();
        assert!(a.force_rerun.is_empty());

        let b = ContinueArgs::try_parse_from(["run-1", "--force-rerun", "a"]).unwrap();
        assert_eq!(b.force_rerun, vec!["a".to_string()]);

        let c = ContinueArgs::try_parse_from(["run-1", "--force-rerun", "a", "--force-rerun", "b"])
            .unwrap();
        assert_eq!(c.force_rerun, vec!["a".to_string(), "b".to_string()]);
    }
}

#[cfg(test)]
mod abort_tests {
    use super::*;
    use gait_workflow::run_log::WorkflowRunLog;

    #[test]
    fn abort_folds_run_to_failed() {
        let td = tempfile::TempDir::new().unwrap();
        let gait_dir = td.path().to_path_buf();
        let runs = gait_dir.join("workflow-runs");
        // A run that is mid-flight: started, one node running, no terminal event.
        let log = WorkflowRunLog::create(&runs, "deploy-abort-1").unwrap();
        log.script_workflow_start("deploy-abort-1", "deploy", "wf.js", "deadbeef", "", &[])
            .unwrap();
        log.node_start("build", "shell", 1, "").unwrap();
        // Pre-condition: without the abort, the run folds to "running" (resumable).
        let before = reconstruct_state(
            &WorkflowRunLog::open(&runs, "deploy-abort-1")
                .unwrap()
                .read_events()
                .unwrap(),
        );
        assert_eq!(before.workflow_status(), "running");

        cmd_workflow_abort(&["deploy-abort-1".to_string()], gait_dir.clone(), false)
            .expect("abort of a mid-flight run succeeds");

        // Post-condition: abort wrote a terminal WorkflowError → folds to "failed",
        // so list/continue no longer treat it as resumable.
        let after = reconstruct_state(
            &WorkflowRunLog::open(&runs, "deploy-abort-1")
                .unwrap()
                .read_events()
                .unwrap(),
        );
        assert_eq!(after.workflow_status(), "failed");
        assert_eq!(after.failed_node.as_deref(), Some("build"));
    }

    fn started_run(runs: &Path, run_id: &str) -> WorkflowRunLog {
        let log = WorkflowRunLog::create(runs, run_id).unwrap();
        log.script_workflow_start(run_id, "deploy", "wf.js", "deadbeef", "", &[])
            .unwrap();
        log.node_start("build", "shell", 1, "").unwrap();
        log
    }

    #[test]
    fn abort_of_a_dead_run_names_the_step_its_stop_cancelled() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        let log = started_run(&runs, "deploy-1");
        log.node_cancelled("build", "the run was stopped", 1)
            .unwrap();
        // Left behind by an abort that was itself killed.
        std::fs::write(runs.join("deploy-1").join("stop_request"), "").unwrap();

        assert_eq!(
            abort_run(td.path(), "deploy-1", ABORT_LIMIT).unwrap(),
            "aborted"
        );

        let after = reconstruct_state(&log.read_events().unwrap());
        assert_eq!(after.workflow_status(), "failed");
        assert_eq!(after.failed_node.as_deref(), Some("build"));
        assert!(!runs.join("deploy-1").join("stop_request").exists());
    }

    #[test]
    fn abort_leaves_a_completed_run_alone() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        let log = started_run(&runs, "deploy-1");
        log.workflow_complete("deploy-1").unwrap();
        let log_path = runs.join("deploy-1").join("log.jsonl");
        let before = std::fs::read(&log_path).unwrap();

        assert_eq!(
            abort_run(td.path(), "deploy-1", ABORT_LIMIT).unwrap(),
            "already_completed"
        );
        assert_eq!(std::fs::read(&log_path).unwrap(), before);
    }

    #[test]
    fn abort_of_a_run_that_does_not_stop_changes_nothing() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        started_run(&runs, "deploy-1");
        let run_dir = runs.join("deploy-1");
        let before = std::fs::read(run_dir.join("log.jsonl")).unwrap();
        let _engine = SessionLock::acquire(&run_dir).unwrap();

        let err = abort_run(td.path(), "deploy-1", std::time::Duration::ZERO)
            .expect_err("the run is still live");

        assert!(format!("{err:#}").contains("still running"), "{err:#}");
        assert_eq!(std::fs::read(run_dir.join("log.jsonl")).unwrap(), before);
        assert!(!run_dir.join("stop_request").exists());
    }

    #[test]
    fn only_a_command_of_the_live_run_is_refused() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        started_run(&runs, "deploy-1");
        let own = Some(std::ffi::OsStr::new("deploy-1"));
        refuse_own_run(td.path(), "deploy-1", own).expect("the run is not live");

        let _engine = SessionLock::acquire(&runs.join("deploy-1")).unwrap();
        let err = refuse_own_run(td.path(), "deploy-1", own).expect_err("inside the live run");
        assert!(format!("{err:#}").contains("from inside it"), "{err:#}");
        for other in [None, Some(std::ffi::OsStr::new("deploy-2"))] {
            refuse_own_run(td.path(), "deploy-1", other).expect("not this run's command");
        }
    }

    #[test]
    fn abort_takes_only_a_plain_run_id() {
        let td = tempfile::TempDir::new().unwrap();
        started_run(&td.path().join("workflow-runs"), "deploy-1");
        for id in ["", ".", "..", "../workflow-runs", "deploy-1/", "deploy-1/."] {
            let err = abort_run(td.path(), id, ABORT_LIMIT).expect_err(id);
            assert!(
                matches!(
                    coded_error::downcast_ref::<CliError>(&err),
                    Some(CliError::NotFound(_))
                ),
                "{id:?}: {err:#}"
            );
        }
        assert!(!td.path().join("lock").exists());
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;
    use gait_workflow::run_log::WorkflowRunLog;

    #[test]
    fn summaries_derive_name_and_status_from_run_log() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        let log = WorkflowRunLog::create(&runs, "deploy-1-2-3").unwrap();
        log.script_workflow_start("deploy-1-2-3", "deploy", "wf.js", "deadbeef", "", &[])
            .unwrap();
        log.workflow_complete("deploy-1-2-3").unwrap();
        let out = collect_workflow_summaries(&runs);
        assert_eq!(
            out,
            vec![RunSummary {
                run_id: "deploy-1-2-3".to_string(),
                name: "deploy".to_string(),
                status: "done".to_string(),
                live: false,
            }]
        );
    }

    /// True once `list` shows `run_id` with this `live`. A released lock can read
    /// as held for a moment: a child forked by another test keeps a copy of the
    /// descriptor until its `exec`.
    fn becomes_live(gait_dir: &Path, run_id: &str, live: bool) -> bool {
        for _ in 0..500 {
            let runs = workflow_list_json(gait_dir);
            let found = runs["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["run_id"] == run_id && r["live"] == live);
            if found {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn live_says_whether_an_engine_holds_the_run() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        let log = WorkflowRunLog::create(&runs, "deploy-1").unwrap();
        log.script_workflow_start("deploy-1", "deploy", "wf.js", "deadbeef", "", &[])
            .unwrap();
        log.node_start("build", "shell", 1, "").unwrap();

        let engine = SessionLock::acquire(&runs.join("deploy-1")).unwrap();
        let listed = workflow_list_json(td.path());
        assert_eq!(
            listed["runs"],
            serde_json::json!([
                {"run_id": "deploy-1", "name": "deploy", "status": "running", "live": true}
            ])
        );

        drop(engine);
        assert!(becomes_live(td.path(), "deploy-1", false));
        assert_eq!(
            collect_workflow_summaries(&runs)[0].status,
            "running",
            "`live` does not change the status in the log"
        );
    }

    #[test]
    fn a_locked_run_without_events_is_starting() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        // One folder without a log, one with an empty log.
        std::fs::create_dir_all(runs.join("no-log")).unwrap();
        WorkflowRunLog::create(&runs, "empty-log").unwrap();
        assert!(collect_workflow_summaries(&runs).is_empty());

        for run_id in ["no-log", "empty-log"] {
            let _engine = SessionLock::acquire(&runs.join(run_id)).unwrap();
            let found = collect_workflow_summaries(&runs)
                .into_iter()
                .find(|summary| summary.run_id == run_id);
            assert_eq!(
                found,
                Some(RunSummary {
                    run_id: run_id.to_string(),
                    name: String::new(),
                    status: "starting".to_string(),
                    live: true,
                })
            );
        }
    }

    #[test]
    fn list_and_log_leave_a_torn_last_line_in_the_file() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        let log = WorkflowRunLog::create(&runs, "deploy-1").unwrap();
        log.script_workflow_start("deploy-1", "deploy", "wf.js", "deadbeef", "", &[])
            .unwrap();
        // The engine is in the middle of its next append.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap();
        file.write_all(br#"{"version":1,"id":"next","seq":2,"nodeSt"#)
            .unwrap();
        let before = std::fs::read(log.path()).unwrap();

        let summaries = collect_workflow_summaries(&runs);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].status, "running");
        assert_eq!(std::fs::read(log.path()).unwrap(), before, "after list");

        assert_eq!(workflow_log_lines(td.path(), "deploy-1").len(), 1);
        assert_eq!(std::fs::read(log.path()).unwrap(), before, "after log");
    }

    #[test]
    fn continue_gate_uses_run_log_name() {
        let td = tempfile::TempDir::new().unwrap();
        let runs = td.path().join("workflow-runs");
        let log = WorkflowRunLog::create(&runs, "deploy-9").unwrap();
        log.script_workflow_start("deploy-9", "deploy", "wf.js", "deadbeef", "", &[])
            .unwrap();
        let state = gait_workflow::state::reconstruct_state(
            &WorkflowRunLog::open(&runs, "deploy-9")
                .unwrap()
                .read_events()
                .unwrap(),
        );
        assert_eq!(state.workflow_name, "deploy");
        assert!(WorkflowRunLog::open(&runs, "missing").is_err());
    }
}

#[cfg(test)]
mod cli_error_tests {
    use super::*;

    #[tokio::test]
    async fn run_without_a_name_is_a_usage_error() {
        let td = tempfile::TempDir::new().unwrap();
        let err = cmd_workflow_run(&[], td.path().to_path_buf())
            .await
            .expect_err("missing name is an error");
        assert!(matches!(
            coded_error::downcast_ref::<CliError>(&err),
            Some(CliError::Usage(_))
        ));
    }

    #[tokio::test]
    async fn run_of_a_missing_workflow_is_a_not_found() {
        let td = tempfile::TempDir::new().unwrap();
        let err = cmd_workflow_run(&["nope".to_string()], td.path().to_path_buf())
            .await
            .expect_err("missing workflow file is an error");
        assert!(matches!(
            coded_error::downcast_ref::<gait_workflow::launch::LaunchError>(&err),
            Some(gait_workflow::launch::LaunchError::NotFound { .. })
        ));
        assert_eq!(
            coded_error::cli::exit_code_anyhow(&err),
            65,
            "LaunchError::NotFound maps to exit code 65"
        );
    }

    #[tokio::test]
    async fn continue_with_an_unknown_flag_is_a_usage_error() {
        let td = tempfile::TempDir::new().unwrap();
        let err = cmd_workflow_continue(
            &["run-1".to_string(), "--bogus".to_string()],
            td.path().to_path_buf(),
        )
        .await
        .expect_err("unknown flag is an error");
        assert!(matches!(
            coded_error::downcast_ref::<CliError>(&err),
            Some(CliError::Usage(_))
        ));
        let text = format!("{err:#}");
        assert!(text.contains("--bogus"), "{text}");
        assert!(!text.ends_with('\n'), "{text:?}");
        assert!(coded_error::downcast_ref::<ArgumentError>(&err).is_some());
    }

    #[tokio::test]
    async fn continue_of_a_missing_run_is_not_found() {
        let td = tempfile::TempDir::new().unwrap();
        let err = cmd_workflow_continue(&["no-such-run".to_string()], td.path().to_path_buf())
            .await
            .expect_err("missing run log is an error");
        assert!(matches!(
            coded_error::downcast_ref::<CliError>(&err),
            Some(CliError::NotFound(_))
        ));
    }

    #[test]
    fn abort_of_a_missing_run_is_not_found() {
        let td = tempfile::TempDir::new().unwrap();
        let err = cmd_workflow_abort(&["no-such-run".to_string()], td.path().to_path_buf(), false)
            .expect_err("missing run log is an error");
        assert!(matches!(
            coded_error::downcast_ref::<CliError>(&err),
            Some(CliError::NotFound(_))
        ));
    }

    #[test]
    fn abort_without_an_id_is_a_usage_error() {
        let td = tempfile::TempDir::new().unwrap();
        let err = cmd_workflow_abort(&[], td.path().to_path_buf(), false)
            .expect_err("missing id is an error");
        assert!(matches!(
            coded_error::downcast_ref::<CliError>(&err),
            Some(CliError::Usage(_))
        ));
    }

    #[test]
    fn log_without_an_id_is_a_usage_error() {
        let td = tempfile::TempDir::new().unwrap();
        let err =
            cmd_workflow_log(&[], td.path().to_path_buf()).expect_err("missing id is an error");
        assert!(matches!(
            coded_error::downcast_ref::<CliError>(&err),
            Some(CliError::Usage(_))
        ));
    }
}

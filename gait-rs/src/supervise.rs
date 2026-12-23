//! The supervisor of one detached command (`gait __supervise`). It runs outside
//! the sandbox: it starts the sealed hand that becomes the command, records the
//! run's start and end, and tells the parent session.
//!
//! Its whole reply to the caller is one line of JSON on stdout, `{"pid":N}` or
//! `{"error":"..."}`, after which stdout is closed.

use std::io::{Read as _, Write as _};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _};
use prost::Message as _;

use crate::git::Repos;
use crate::launch::SuperviseArgs;
use crate::proto::gait::log::v1 as pb;
use crate::session::completion::{deliver_notice, NotifyError, NotifyOutcome};
use crate::session::process_machine::State;
use crate::session::processes::{self, NotifiedOutcome};
use crate::session::supervise_dir::{
    lock_path, supervise_dir, try_lock, with_signer, SuperviseRequest, IMPULSE_FILE, LOG_FILE,
    REQUEST_FILE, RESPONSE_FILE,
};
use gait_proto::gait::sandbox::v1::{hand_response, HandResponse};

/// How often the registry is read for a stop request.
const STOP_CHECK_PAUSE: Duration = Duration::from_secs(1);
/// How long a command asked to stop has before its group is killed.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long a killed group may take to leave the process table before its end
/// is recorded anyway.
const KILL_WAIT: Duration = Duration::from_secs(5);
/// How long a hand that refused may take to exit by itself.
const REFUSAL_WAIT: Duration = Duration::from_secs(5);
const WAIT_PAUSE: Duration = Duration::from_millis(50);
const FIRST_NOTICE_PAUSE: Duration = Duration::from_millis(250);
const MAX_NOTICE_PAUSE: Duration = Duration::from_secs(30);

/// A command that is running and recorded.
struct Run {
    hand: Child,
    record: pb::ProcessStart,
}

/// Supervise the run `args` names to its end; returns the exit code of this
/// process, which is 0 unless the command was not started.
pub fn run_supervisor(args: &SuperviseArgs) -> i32 {
    let run_dir = supervise_dir(&args.gait_dir, &args.session, &args.id);
    // Looked up once, before anything can replace the file: on Linux the running
    // binary's path then ends in " (deleted)", and the file to run is the new
    // one at this path.
    let exe = match std::env::current_exe().context("find the gait binary") {
        Ok(exe) => exe,
        Err(e) => {
            reply(&serde_json::json!({ "error": format!("{e:#}") }));
            return 1;
        }
    };
    // Before the directory changes: the codebase is writable by commands.
    if let Some(dir) = gait_identity::absolute_identity_dir() {
        std::env::set_var(gait_identity::IDENTITY_DIR_ENV, dir);
    }
    let locked = try_lock(&lock_path(&args.gait_dir, &args.session, &args.id))
        .with_context(|| format!("supervise request {}", run_dir.display()))
        .and_then(|lock| {
            lock.ok_or_else(|| anyhow!("another supervisor holds {}", run_dir.display()))
        });
    let started = locked.and_then(|lock| Ok((start(args, &exe, &run_dir)?, lock)));
    // The lock is held until the end, so no reconcile takes the run over.
    let (run, _lock) = match started {
        Ok(started) => started,
        Err(e) => {
            reply(&serde_json::json!({ "error": format!("{e:#}") }));
            return 1;
        }
    };
    reply(&serde_json::json!({ "pid": run.record.pid }));
    finish(args, &exe, &run_dir, run)
}

/// Send the reply line and close stdout, so the caller sees its end while the
/// command runs. A caller that is gone changes nothing.
fn reply(line: &serde_json::Value) {
    let mut stdout = std::io::stdout();
    if let Err(e) = writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        crate::err_line!("[gait] supervise: reply to the caller: {e}");
    }
    if let Ok(null) = std::fs::OpenOptions::new().write(true).open("/dev/null") {
        // SAFETY: both descriptors are open; stdout now refers to /dev/null.
        unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), libc::STDOUT_FILENO) };
    }
}

/// Start the hand and record the run. The `start` line is written before the
/// hand is told what to run, so a command never runs unrecorded.
fn start(args: &SuperviseArgs, exe: &Path, run_dir: &Path) -> anyhow::Result<Run> {
    let read = |name: &str| {
        let path = run_dir.join(name);
        std::fs::read(&path).with_context(|| format!("read the request {}", path.display()))
    };
    let request: SuperviseRequest =
        serde_json::from_slice(&read(REQUEST_FILE)?).context("decode the request")?;
    let impulse = read(IMPULSE_FILE)?;
    // The wake finds its codebase from the working directory.
    std::env::set_current_dir(&args.codebase)
        .with_context(|| format!("enter {}", args.codebase.display()))?;

    let log = run_dir.join(LOG_FILE);
    let mut hand = hand_command(args, exe, &request, &log)
        .spawn()
        .context("start the hand")?;
    let pid = hand.id() as i32;
    let record = pb::ProcessStart {
        name: request.name,
        pid,
        pgid: pid,
        started_at: crate::process::proc_start_time(pid).unwrap_or_default(),
        cmd: request.cmd,
        cwd: request.cwd.to_string_lossy().into_owned(),
        log_path: log.to_string_lossy().into_owned(),
        session: args.session.clone(),
        traceparent: request.traceparent,
        tracestate: request.tracestate,
        baggage: request.baggage,
    };
    if let Err(e) = processes::append_start(&args.gait_dir, &record) {
        // Its stdin ends with no request, so it runs nothing.
        drop(hand.stdin.take());
        if let Err(wait) = hand.wait_with_output() {
            crate::err_line!("[gait] supervise: wait for the unused hand: {wait}");
        }
        return Err(e.into());
    }
    let mut run = Run { hand, record };
    match answer(&mut run.hand, &impulse, run_dir) {
        Ok(()) => Ok(run),
        Err(e) => {
            fail(args, run);
            Err(e)
        }
    }
}

fn hand_command(
    args: &SuperviseArgs,
    exe: &Path,
    request: &SuperviseRequest,
    log: &Path,
) -> Command {
    let mut command = Command::new(exe);
    command
        .arg("__run-tool")
        .arg("--gait-dir")
        .arg(&args.gait_dir)
        .arg("--codebase")
        .arg(&args.codebase)
        .args(["--session", &args.session, "--tool", "shell"])
        .args(["--seal", &request.seal.to_string()])
        .args(["--unix-connect", &request.unix_connect.to_string()])
        .arg("--detached-log")
        .arg(log)
        .env_clear()
        .envs(
            std::env::vars_os()
                .filter(|(key, _)| key.to_str().is_some_and(crate::env_passes_to_children)),
        )
        .env("TMPDIR", &request.tmpdir)
        .env(gait_identity::DENY_PATHS_ENV, &request.deny_paths)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(feature = "telemetry")]
    crate::launch::with_trace_env_from(
        &mut command,
        request.traceparent.clone(),
        request.baggage.clone(),
    );
    command
}

/// Give the hand its request, save its response and check that it is becoming
/// the command.
fn answer(hand: &mut Child, impulse: &[u8], run_dir: &Path) -> anyhow::Result<()> {
    let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) =
        (hand.stdin.take(), hand.stdout.take(), hand.stderr.take())
    else {
        return Err(anyhow!("the hand has no pipes"));
    };
    let errors = std::thread::spawn(move || {
        let mut errors = Vec::new();
        if let Err(e) = stderr.read_to_end(&mut errors) {
            crate::err_line!("[gait] supervise: read the hand's errors: {e}");
        }
        errors
    });
    // A hand that died early shows as a missing response.
    if let Err(e) = stdin.write_all(impulse) {
        crate::err_line!("[gait] supervise: send the hand its request: {e}");
    }
    drop(stdin);
    // Both pipes end when the hand becomes the command or exits.
    let mut response = Vec::new();
    stdout
        .read_to_end(&mut response)
        .context("read the hand's response")?;
    let errors = errors.join().unwrap_or_default();
    std::fs::write(run_dir.join(RESPONSE_FILE), &response).context("save the hand's response")?;
    match HandResponse::decode(response.as_slice()).map(|r| r.outcome) {
        Ok(Some(hand_response::Outcome::Feedback(_))) => Ok(()),
        Ok(Some(hand_response::Outcome::Error(e))) => Err(anyhow!(e.message)),
        _ => Err(anyhow!(
            "the hand gave no response: {}",
            String::from_utf8_lossy(&errors).trim()
        )),
    }
}

/// Record a run whose command never started. The caller is told in the reply,
/// so no notice is owed.
fn fail(args: &SuperviseArgs, mut run: Run) {
    let deadline = Instant::now() + REFUSAL_WAIT;
    while matches!(run.hand.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(WAIT_PAUSE);
    }
    signal_group(run.record.pgid, libc::SIGKILL);
    let code = run.hand.wait().map_or(processes::EXIT_UNKNOWN, exit_code);
    record_stop(args, &run.record, code);
    let id = processes::process_id(&run.record.name, run.record.started_at);
    if let Err(e) = processes::append_notified(&args.gait_dir, &id, NotifiedOutcome::NotStarted) {
        crate::err_line!("[gait] supervise: close {id}: {e}");
    }
}

fn finish(args: &SuperviseArgs, exe: &Path, run_dir: &Path, mut run: Run) -> i32 {
    let id = processes::process_id(&run.record.name, run.record.started_at);
    let code = wait(&args.gait_dir, &id, &mut run);
    record_stop(args, &run.record, code);
    notify(&args.gait_dir, exe, run_dir, &id);
    0
}

/// Wait for the command. One that was asked to stop is over only when its whole
/// group is, and the group is killed after the grace.
fn wait(gait_dir: &Path, id: &str, run: &mut Run) -> i32 {
    let group = run.record.pgid;
    let mut status = None;
    let mut kill_at: Option<Instant> = None;
    let mut looked: Option<Instant> = None;
    loop {
        let just_ended = status.is_none() && {
            status = match run.hand.try_wait() {
                Ok(status) => status,
                Err(e) => {
                    crate::err_line!("[gait] supervise: wait for {id}: {e}");
                    return processes::EXIT_UNKNOWN;
                }
            };
            status.is_some()
        };
        // Looked again at the end of the command: the stop that ended it may
        // be newer than the last look.
        if kill_at.is_none()
            && (just_ended || looked.is_none_or(|at| at.elapsed() >= STOP_CHECK_PAUSE))
        {
            looked = Some(Instant::now());
            if stop_asked(gait_dir, id) {
                kill_at = Some(Instant::now() + STOP_GRACE);
            }
        }
        if let Some(status) = status {
            match kill_at {
                Some(at) if group_alive(group) && at.elapsed() < KILL_WAIT => {}
                _ => return exit_code(status),
            }
        }
        if kill_at.is_some_and(|at| Instant::now() >= at) {
            signal_group(group, libc::SIGKILL);
        }
        std::thread::sleep(WAIT_PAUSE);
    }
}

fn stop_asked(gait_dir: &Path, id: &str) -> bool {
    let runs = processes::state_of(gait_dir).unwrap_or_default();
    runs.iter().any(|(rec, state, _)| {
        matches!(state, State::KillAsked(_))
            && processes::process_id(&rec.name, rec.started_at) == id
    })
}

fn signal_group(group: i32, signal: i32) {
    if group > 1 {
        // SAFETY: a plain signal to the group of this supervisor's own child.
        unsafe { libc::killpg(group, signal) };
    }
}

fn group_alive(group: i32) -> bool {
    // SAFETY: signal 0 only asks whether the group has a member.
    group > 1 && unsafe { libc::killpg(group, 0) } == 0
}

/// The exit code, or minus the signal that ended the process.
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
        .unwrap_or(processes::EXIT_UNKNOWN)
}

fn record_stop(args: &SuperviseArgs, record: &pb::ProcessStart, code: i32) {
    if let Err(e) =
        processes::append_stop_if_open(&args.gait_dir, &record.name, record.started_at, code)
    {
        crate::err_line!("[gait] supervise: record the end of {}: {e}", record.name);
    }
}

/// Deliver the notice, waiting out a busy parent, and wake the parent if the
/// delivery asks for it. Gives up only when the run's directory is gone.
fn notify(gait_dir: &Path, exe: &Path, run_dir: &Path, id: &str) {
    let repos = Repos::production();
    let mut pause = FIRST_NOTICE_PAUSE;
    loop {
        // The identity is loaded at each try, so one that is back is used.
        let outcome = with_signer(|signer| deliver_notice(gait_dir, &repos, id, signer))
            .unwrap_or_else(|e| NotifyOutcome::Failed(NotifyError::LoadIdentity(e)));
        match outcome {
            NotifyOutcome::Woke(wake) => return crate::launch::spawn_wake_with(exe, &wake),
            NotifyOutcome::ParentBusy => {}
            NotifyOutcome::Failed(why) => {
                crate::err_line!("[gait] supervise: notice for {id} not sent: {why}");
            }
            NotifyOutcome::NoParent | NotifyOutcome::AlreadySurfaced => return,
        }
        if !run_dir.exists() {
            return;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(MAX_NOTICE_PAUSE);
    }
}

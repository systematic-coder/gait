//! The directory of one supervised process, the lock that makes one writer of
//! its records, and the reconcile that finishes what a lost supervisor left.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gait_identity::IdentityContext;

use crate::git::Repos;
use crate::proto::gait::log::v1 as pb;
use crate::session::completion::{deliver_notice, NotifyOutcome, WakeRequest};
use crate::session::process_machine::State;
use crate::session::processes::{
    append_stop_if_open, is_alive, process_id, state_of, EXIT_UNKNOWN,
};

pub const SUPERVISE_DIR: &str = "supervise";
pub const IMPULSE_FILE: &str = "impulse.bin";
pub const REQUEST_FILE: &str = "request.json";
pub const LOCK_FILE: &str = "lock";
pub const LOG_FILE: &str = "output.log";
/// The supervisor's own diagnostics.
pub const SUPERVISOR_ERR_FILE: &str = "supervisor.err";
/// The response of the hand that became the command, as it sent it.
pub const RESPONSE_FILE: &str = "response.bin";

const MAX_NAME_BYTES: usize = 64;
const KILL_CHECKS: u32 = 40;
const KILL_CHECK_PAUSE: Duration = Duration::from_millis(50);
/// The exit code recorded for a command killed because its supervisor was lost.
const KILLED: i32 = -9;

/// `<gait_dir>/supervise/<session>`: the runs of one session.
pub fn session_runs_dir(gait_dir: &Path, session: &str) -> PathBuf {
    gait_dir.join(SUPERVISE_DIR).join(session)
}

/// `<gait_dir>/supervise/<session>/<request_id>`.
pub fn supervise_dir(gait_dir: &Path, session: &str, request_id: &str) -> PathBuf {
    session_runs_dir(gait_dir, session).join(request_id)
}

/// The already decided detached command, as the supervisor is to start it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SuperviseRequest {
    pub name: String,
    pub cwd: PathBuf,
    pub cmd: String,
    pub seal: bool,
    pub unix_connect: bool,
    pub traceparent: Option<String>,
    pub tracestate: Option<String>,
    pub baggage: Option<String>,
    /// The command's `TMPDIR`.
    pub tmpdir: PathBuf,
    /// The value of [`gait_identity::DENY_PATHS_ENV`] for the sealed hand.
    pub deny_paths: String,
}

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.state.supervise")]
pub enum NameError {
    #[error(
        "process name {name:?} is not allowed: use 1 to 64 of A-Z a-z 0-9 . _ - and no leading dot"
    )]
    #[coded(code = "invalid_process_name", class = Logical)]
    Invalid { name: String },
}

pub fn validate_process_name(name: &str) -> Result<(), NameError> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.starts_with('.')
        || !name.bytes().all(allowed)
    {
        return Err(NameError::Invalid {
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Held by the one writer of a process's records; released when dropped or
/// when its holder dies.
pub struct ProcessLock {
    file: File,
}

impl Drop for ProcessLock {
    /// Closing alone leaves the lock held while a child being started still has
    /// a copy of the file.
    fn drop(&mut self) {
        if let Err(e) = self.file.unlock() {
            crate::err_line!("[gait] release a process lock: {e}");
        }
    }
}

/// Take the lock of the process directory `dir`; `None` when it is held.
pub fn try_lock(dir: &Path) -> io::Result<Option<ProcessLock>> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(ProcessLock { file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Move every process that no one is looking after as far towards closed as it
/// can go now, and return the wakes its notices asked for. A process whose
/// parent is busy or whose notice failed is left for the next call.
pub fn reconcile(
    gait_dir: &Path,
    signer: Option<(&IdentityContext, &dyn Fn() -> i64)>,
) -> Vec<WakeRequest> {
    let runs = match state_of(gait_dir) {
        Ok(runs) => runs,
        Err(e) => {
            crate::err_line!("[gait] reconcile: read the process registry: {e}");
            return Vec::new();
        }
    };
    let repos = Repos::production();
    let mut wakes = Vec::new();
    for (rec, state, _) in runs {
        if matches!(state, State::Closed(_)) {
            continue;
        }
        let id = process_id(&rec.name, rec.started_at);
        match reconcile_run(gait_dir, &repos, &rec, &id, signer) {
            Ok(Some(NotifyOutcome::Woke(wake))) => {
                if !wakes.contains(&wake) {
                    wakes.push(wake);
                }
            }
            Ok(Some(NotifyOutcome::Failed(why))) => {
                crate::err_line!("[gait] reconcile: notice for {id} not sent: {why}");
            }
            Ok(_) => {}
            Err(e) => crate::err_line!("[gait] reconcile: process {id}: {e}"),
        }
    }
    wakes
}

/// The directory a supervised run's `log_path` is in; `None` for a run the old
/// exit hook started. Both sides are resolved, so another spelling of the gait
/// dir does not make a supervised run look like an old one.
fn directory_of(gait_dir: &Path, rec: &pb::ProcessStart) -> Option<PathBuf> {
    let dir = Path::new(&rec.log_path).parent()?;
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let under = dir.starts_with(gait_dir.join(SUPERVISE_DIR))
        || resolve(dir).starts_with(resolve(&gait_dir.join(SUPERVISE_DIR)));
    under.then(|| dir.to_path_buf())
}

/// One run of [`reconcile`]; `None` when there is nothing to send.
fn reconcile_run(
    gait_dir: &Path,
    repos: &Repos,
    rec: &pb::ProcessStart,
    id: &str,
    signer: Option<(&IdentityContext, &dyn Fn() -> i64)>,
) -> io::Result<Option<NotifyOutcome>> {
    let dir = directory_of(gait_dir, rec);
    let _lock = match &dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            match try_lock(dir)? {
                Some(lock) => Some(lock),
                None => return Ok(None),
            }
        }
        None => None,
    };
    // Read again: the holder of the lock before us may have moved this run.
    let Some((rec, state, exit)) = state_of(gait_dir)?
        .into_iter()
        .rev()
        .find(|run| process_id(&run.0.name, run.0.started_at) == id)
    else {
        return Ok(None);
    };
    match state {
        State::Running(_) | State::KillAsked(_) => {
            let code = if dir.is_some() {
                if is_alive(&rec) && !kill_group(&rec) {
                    return Ok(None);
                }
                KILLED
            } else {
                if is_alive(&rec) {
                    return Ok(None);
                }
                EXIT_UNKNOWN
            };
            append_stop_if_open(gait_dir, &rec.name, rec.started_at, code)?;
        }
        // An old run that was stopped by anything but a reconcile is history.
        State::Ended(_) if dir.is_none() && exit != Some(EXIT_UNKNOWN) => return Ok(None),
        State::Ended(_) => {}
        State::Starting(_) | State::Closed(_) => return Ok(None),
    }
    Ok(Some(deliver_notice(gait_dir, repos, id, signer)))
}

/// SIGKILL the command's group and report whether its leader is gone. The
/// caller has just checked the leader's identity with [`is_alive`].
fn kill_group(rec: &pb::ProcessStart) -> bool {
    if rec.pgid <= 1 {
        return false;
    }
    // SAFETY: a plain signal to a group whose leader's identity was checked.
    unsafe { libc::killpg(rec.pgid, libc::SIGKILL) };
    for _ in 0..KILL_CHECKS {
        if !is_alive(rec) {
            return true;
        }
        std::thread::sleep(KILL_CHECK_PAUSE);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::completion::{notify_parent_unsigned, process_completion, NotifyOutcome};
    use crate::session::process_machine::{Closed, Ended, Running, State};
    use crate::session::processes::{append_start, append_stop};
    use std::os::unix::process::CommandExt as _;
    use tempfile::TempDir;

    const PARENT: &str = "sparent";

    fn gait_dir_with_parent() -> TempDir {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(dir.path(), PARENT)).unwrap();
        dir
    }

    fn record(gait_dir: &Path, name: &str, pid: i32, supervised: bool) -> pb::ProcessStart {
        let log_path = if supervised {
            supervise_dir(gait_dir, PARENT, name).join(LOG_FILE)
        } else {
            gait_dir
                .join("processes")
                .join(PARENT)
                .join(format!("{name}.log"))
        };
        if supervised {
            std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        }
        pb::ProcessStart {
            name: name.to_owned(),
            pid,
            pgid: pid,
            started_at: crate::process::proc_start_time(pid).unwrap_or(1),
            log_path: log_path.to_string_lossy().into_owned(),
            session: PARENT.to_owned(),
            ..Default::default()
        }
    }

    /// A pid above the kernel's maximum: never alive.
    const GONE: i32 = i32::MAX - 1;

    fn notices(gait_dir: &Path) -> usize {
        std::fs::read_to_string(crate::session::live::log_path(gait_dir, PARENT))
            .map(|log| log.lines().filter(|l| l.contains("processUpdate")).count())
            .unwrap_or(0)
    }

    fn only_run(gait_dir: &Path) -> (State, Option<i32>) {
        let runs = state_of(gait_dir).unwrap();
        assert_eq!(runs.len(), 1);
        (runs[0].1.clone(), runs[0].2)
    }

    /// A child in its own group that a thread reaps, as init would.
    fn sleeper() -> (i32, std::thread::JoinHandle<()>) {
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        (pid, reaper)
    }

    #[test]
    fn names_that_could_leave_the_directory_are_refused() {
        let long = "a".repeat(65);
        for name in ["", "../x", ".x", "a/b", "a b", "a@1", long.as_str()] {
            assert!(validate_process_name(name).is_err(), "{name:?}");
        }
        let longest = "a".repeat(64);
        for name in ["x", "a.b_c-1", longest.as_str()] {
            assert!(validate_process_name(name).is_ok(), "{name:?}");
        }
    }

    #[test]
    fn the_directory_is_under_supervise_by_session_and_request() {
        assert_eq!(
            supervise_dir(Path::new("/g d:x"), "s1", "r1"),
            Path::new("/g d:x/supervise/s1/r1")
        );
    }

    #[test]
    fn a_dropped_lock_is_free_while_a_copy_of_its_file_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let held = try_lock(dir.path()).unwrap().expect("a free lock");
        let _copy = held.file.try_clone().unwrap();
        drop(held);
        assert!(try_lock(dir.path()).unwrap().is_some());
    }

    #[test]
    fn a_held_lock_is_skipped() {
        let dir = gait_dir_with_parent();
        let rec = record(dir.path(), "svc", GONE, true);
        append_start(dir.path(), &rec).unwrap();
        let run_dir = Path::new(&rec.log_path).parent().unwrap();

        let held = try_lock(run_dir).unwrap().expect("a free lock");
        assert!(try_lock(run_dir).unwrap().is_none());
        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(only_run(dir.path()), (State::Running(Running), None));
        assert_eq!(notices(dir.path()), 0);

        drop(held);
        assert_eq!(reconcile(dir.path(), None).len(), 1);
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(-9)));
        assert_eq!(notices(dir.path()), 1);
    }

    #[test]
    fn two_reconciles_at_once_send_one_notice() {
        for supervised in [true, false] {
            let dir = gait_dir_with_parent();
            append_start(dir.path(), &record(dir.path(), "svc", GONE, supervised)).unwrap();
            let barrier = std::sync::Barrier::new(2);
            let wakes: usize = std::thread::scope(|scope| {
                let both: Vec<_> = (0..2)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            reconcile(dir.path(), None).len()
                        })
                    })
                    .collect();
                both.into_iter().map(|t| t.join().unwrap()).sum()
            });
            reconcile(dir.path(), None);
            assert_eq!(wakes, 1, "supervised: {supervised}");
            assert_eq!(notices(dir.path()), 1, "supervised: {supervised}");
            assert_eq!(only_run(dir.path()).0, State::Closed(Closed));
            let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
            assert_eq!(raw.matches(r#""kind":"stop""#).count(), 1, "{raw}");
        }
    }

    #[test]
    fn notice_already_in_the_log_is_only_marked() {
        let dir = gait_dir_with_parent();
        let rec = record(dir.path(), "svc", GONE, true);
        append_start(dir.path(), &rec).unwrap();
        append_stop(dir.path(), "svc", 0).unwrap();
        let repos = crate::git::Repos::production();
        let sent = notify_parent_unsigned(dir.path(), &repos, PARENT, &process_completion(&rec, 0));
        assert!(matches!(sent, NotifyOutcome::Woke(_)), "{sent:?}");

        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(notices(dir.path()), 1);
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(0)));
    }

    #[test]
    fn a_failed_append_writes_no_notified_line() {
        use std::os::unix::fs::PermissionsExt as _;
        for (supervised, exit) in [(true, -9), (false, EXIT_UNKNOWN)] {
            let dir = gait_dir_with_parent();
            append_start(dir.path(), &record(dir.path(), "svc", GONE, supervised)).unwrap();
            let log = crate::session::live::log_path(dir.path(), PARENT);
            std::fs::create_dir_all(log.parent().unwrap()).unwrap();
            std::fs::write(&log, "").unwrap();
            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o400)).unwrap();

            assert!(reconcile(dir.path(), None).is_empty());
            assert_eq!(only_run(dir.path()), (State::Ended(Ended), Some(exit)));
            let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
            assert!(!raw.contains("notified"), "{raw}");

            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(reconcile(dir.path(), None).len(), 1);
            assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(exit)));
            assert_eq!(notices(dir.path()), 1);
        }
    }

    #[test]
    fn a_legacy_record_alive_is_left_and_dead_is_noticed_once() {
        let dir = gait_dir_with_parent();
        let old = record(dir.path(), "old", GONE, false);
        append_start(dir.path(), &old).unwrap();
        append_stop(dir.path(), "old", 0).unwrap();
        let (pid, reaper) = sleeper();
        append_start(dir.path(), &record(dir.path(), "live", pid, false)).unwrap();

        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(notices(dir.path()), 0);
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "a live legacy command is not killed"
        );

        unsafe { libc::killpg(pid, libc::SIGKILL) };
        reaper.join().unwrap();
        assert_eq!(reconcile(dir.path(), None).len(), 1);
        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(notices(dir.path()), 1);
        let runs = state_of(dir.path()).unwrap();
        assert_eq!(
            (runs[0].1.clone(), runs[0].2),
            (State::Ended(Ended), Some(0))
        );
        assert_eq!(
            (runs[1].1.clone(), runs[1].2),
            (State::Closed(Closed), Some(EXIT_UNKNOWN))
        );
    }

    #[test]
    fn a_lost_supervisors_running_command_is_killed_and_noticed() {
        let dir = gait_dir_with_parent();
        let (pid, reaper) = sleeper();
        append_start(dir.path(), &record(dir.path(), "svc", pid, true)).unwrap();

        assert_eq!(reconcile(dir.path(), None).len(), 1);
        reaper.join().unwrap();
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(-9)));
        assert_eq!(notices(dir.path()), 1);
    }

    #[test]
    fn a_missing_parent_closes_without_a_wake() {
        let dir = TempDir::new().unwrap();
        append_start(dir.path(), &record(dir.path(), "svc", GONE, true)).unwrap();

        assert!(reconcile(dir.path(), None).is_empty());
        assert_eq!(only_run(dir.path()).0, State::Closed(Closed));
        let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
        assert!(raw.contains(r#""outcome":"no_parent""#), "{raw}");
    }
}

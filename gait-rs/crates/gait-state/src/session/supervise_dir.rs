//! The directory of one supervised process, the lock that makes one writer of
//! its records (kept apart, where no sealed command can open it), and the reconcile that finishes what a lost supervisor left.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gait_identity::IdentityContext;

use crate::git::Repos;
use crate::proto::gait::log::v1 as pb;
use crate::session::completion::{deliver_notice, NotifyOutcome, WakeRequest};
use crate::session::process_machine::State;
use crate::session::processes::{
    append_stop_if_open, classify_exit, is_alive, process_id, signalable_group, state_of,
    EXIT_UNKNOWN,
};

pub const SUPERVISE_DIR: &str = "supervise";
/// The lock files, one per run. Locking a file needs only a read descriptor, so
/// every hand's floor read-denies this directory.
pub const LOCKS_DIR: &str = "supervise-locks";
pub const IMPULSE_FILE: &str = "impulse.bin";
pub const REQUEST_FILE: &str = "request.json";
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

/// `<gait_dir>/supervise-locks/<session>/<request_id>`.
pub fn lock_path(gait_dir: &Path, session: &str, request_id: &str) -> PathBuf {
    gait_dir.join(LOCKS_DIR).join(session).join(request_id)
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

/// Take the lock file at `path`, making it if need be; `None` when it is held.
pub fn try_lock(path: &Path) -> io::Result<Option<ProcessLock>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(ProcessLock { file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Whether someone holds the lock file at `path`. Writes nothing. A reader that
/// may not open it, as inside a sandbox, is told it is held, so no run is
/// called unreported on a guess.
fn lock_held(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(true),
        Err(e) => return Err(e),
    };
    match file.try_lock_shared() {
        Ok(()) => file.unlock().map(|()| false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Who signs a notice, and the time it is signed at. `None` only when no
/// identity is configured.
pub type Signer<'a> = Option<(&'a IdentityContext, &'a dyn Fn() -> i64)>;

/// Run `f` with the signer for notices: the configured identity, or `None` when
/// none is configured. A configured identity that cannot be loaded is an error
/// and `f` does not run, so no notice goes out unsigned in its place.
pub fn with_signer<T>(f: impl FnOnce(Signer<'_>) -> T) -> anyhow::Result<T> {
    let identity = IdentityContext::from_env()?;
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    };
    Ok(f(identity
        .as_ref()
        .map(|identity| (identity, &now as &dyn Fn() -> i64))))
}

pub const RUNNING: &str = "running";
pub const KILL_PENDING: &str = "kill pending";
/// The command is gone or its end is recorded, no one holds its lock, and the
/// parent has not been told.
pub const ENDED_UNREPORTED: &str = "ended-unreported";

/// One run of a process as a reader sees it.
#[derive(Debug, Clone)]
pub struct ProcessView {
    pub record: pb::ProcessStart,
    /// [`RUNNING`], [`KILL_PENDING`], [`ENDED_UNREPORTED`] or a
    /// [`classify_exit`] word.
    pub status: &'static str,
}

impl ProcessView {
    /// Whether something is still to happen to this run.
    pub fn is_open(&self) -> bool {
        [RUNNING, KILL_PENDING, ENDED_UNREPORTED].contains(&self.status)
    }
}

/// Every run in the order it started, without writing anything.
pub fn views(gait_dir: &Path) -> io::Result<Vec<ProcessView>> {
    state_of(gait_dir)?
        .into_iter()
        .map(|(record, state, exit)| {
            let lock = lock_of(gait_dir, &record);
            let held = || lock.as_deref().map_or(Ok(false), lock_held);
            let status = match state {
                State::Starting(_) | State::Running(_) | State::KillAsked(_) => {
                    if !held()? && !is_alive(&record) {
                        ENDED_UNREPORTED
                    } else if matches!(state, State::KillAsked(_)) {
                        KILL_PENDING
                    } else {
                        RUNNING
                    }
                }
                State::Ended(_) => {
                    let history = lock.is_none() && exit != Some(EXIT_UNKNOWN);
                    if history || held()? {
                        classify_exit(exit.unwrap_or(EXIT_UNKNOWN))
                    } else {
                        ENDED_UNREPORTED
                    }
                }
                State::Closed(_) => classify_exit(exit.unwrap_or(EXIT_UNKNOWN)),
            };
            Ok(ProcessView { record, status })
        })
        .collect()
}

/// What became of the notice of a run that [`reconcile`] moved on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Sent,
    NoParent,
    /// The parent is busy; its own turn records the notice.
    Pending,
    Failed,
}

impl Notice {
    pub fn as_str(self) -> &'static str {
        match self {
            Notice::Sent => "sent",
            Notice::NoParent => "no_parent",
            Notice::Pending => "pending",
            Notice::Failed => "failed",
        }
    }
}

/// One run that [`reconcile`] had something to do for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconciled {
    pub name: String,
    pub session: String,
    /// How the command ended, as [`classify_exit`] words it.
    pub status: &'static str,
    pub notice: Notice,
    /// The wake the caller is to spawn: at most one per parent in one call.
    pub wake: Option<WakeRequest>,
}

/// Move every process that no one is looking after as far towards closed as it
/// can go now. A process whose parent is busy or whose notice failed is left
/// for the next call. `Err` when the gait dir cannot be read.
pub fn reconcile(gait_dir: &Path, signer: Signer<'_>) -> io::Result<Vec<Reconciled>> {
    std::fs::read_dir(gait_dir)?;
    let repos = Repos::production();
    let mut done: Vec<Reconciled> = Vec::new();
    for (rec, state, _) in state_of(gait_dir)? {
        if matches!(state, State::Closed(_)) {
            continue;
        }
        let Some(mut run) = reconciled(gait_dir, &repos, &rec, signer) else {
            continue;
        };
        if done.iter().any(|other| other.wake == run.wake) {
            run.wake = None;
        }
        done.push(run);
    }
    Ok(done)
}

/// [`reconcile`] for the one process `id`; `None` when there is nothing to do.
pub fn reconcile_one(
    gait_dir: &Path,
    id: &str,
    signer: Signer<'_>,
) -> io::Result<Option<Reconciled>> {
    let repos = Repos::production();
    Ok(state_of(gait_dir)?
        .into_iter()
        .rev()
        .find(|run| process_id(&run.0.name, run.0.started_at) == id)
        .filter(|run| !matches!(run.1, State::Closed(_)))
        .and_then(|run| reconciled(gait_dir, &repos, &run.0, signer)))
}

fn reconciled(
    gait_dir: &Path,
    repos: &Repos,
    rec: &pb::ProcessStart,
    signer: Signer<'_>,
) -> Option<Reconciled> {
    let id = process_id(&rec.name, rec.started_at);
    let run = |status, notice, wake| {
        Some(Reconciled {
            name: rec.name.clone(),
            session: rec.session.clone(),
            status,
            notice,
            wake,
        })
    };
    let (exit, outcome) = match reconcile_run(gait_dir, repos, rec, &id, signer) {
        Ok(Some(moved)) => moved,
        Ok(None) => return None,
        Err(e) => {
            crate::err_line!("[gait] reconcile: process {id}: {e}");
            return run(ENDED_UNREPORTED, Notice::Failed, None);
        }
    };
    let status = classify_exit(exit);
    match outcome {
        NotifyOutcome::Woke(wake) => run(status, Notice::Sent, Some(wake)),
        NotifyOutcome::AlreadySurfaced => run(status, Notice::Sent, None),
        NotifyOutcome::NoParent => run(status, Notice::NoParent, None),
        NotifyOutcome::ParentBusy => run(status, Notice::Pending, None),
        NotifyOutcome::Failed(why) => {
            crate::err_line!("[gait] reconcile: notice for {id} not sent: {why}");
            run(status, Notice::Failed, None)
        }
    }
}

/// The lock file of a supervised run; `None` for any other record, among them
/// those of an older gait, which had no supervisor. Supervised means that
/// `log_path` is in exactly `<gait_dir>/supervise/<its session>/<run>`: the
/// registry's text names no other place to make or lock anything. The gait dir
/// is compared resolved, so another spelling of it does not make a supervised
/// run look like an old one.
fn lock_of(gait_dir: &Path, rec: &pb::ProcessStart) -> Option<PathBuf> {
    let run_dir = Path::new(&rec.log_path).parent()?;
    // `file_name` is `None` for a path that ends in `..`.
    let run = run_dir.file_name()?;
    let session_dir = run_dir.parent()?;
    let session = session_dir.file_name()?;
    let root = session_dir.parent()?;
    let resolve = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let expected = gait_dir.join(SUPERVISE_DIR);
    let ours = session == rec.session.as_str()
        && (root == expected || resolve(root) == resolve(&expected));
    ours.then(|| lock_path(gait_dir, &rec.session, &run.to_string_lossy()))
}

/// One run of [`reconcile`]: its exit code and what became of the notice;
/// `None` when there is nothing to send.
fn reconcile_run(
    gait_dir: &Path,
    repos: &Repos,
    rec: &pb::ProcessStart,
    id: &str,
    signer: Signer<'_>,
) -> io::Result<Option<(i32, NotifyOutcome)>> {
    let lock = lock_of(gait_dir, rec);
    let supervised = lock.is_some();
    let _lock = match &lock {
        Some(path) => match try_lock(path)? {
            Some(lock) => Some(lock),
            None => return Ok(None),
        },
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
    let ended = match state {
        State::Running(_) | State::KillAsked(_) => {
            let code = if supervised {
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
            code
        }
        // An old run that was stopped by anything but a reconcile is history.
        State::Ended(_) if !supervised && exit != Some(EXIT_UNKNOWN) => return Ok(None),
        State::Ended(_) => exit.unwrap_or(EXIT_UNKNOWN),
        State::Starting(_) | State::Closed(_) => return Ok(None),
    };
    Ok(Some((ended, deliver_notice(gait_dir, repos, id, signer))))
}

/// SIGKILL the command's group and report whether its leader is gone. The
/// caller has just checked the leader's identity with [`is_alive`].
fn kill_group(rec: &pb::ProcessStart) -> bool {
    let Some(group) = signalable_group(rec) else {
        return false;
    };
    // SAFETY: a plain signal to a group whose leader's identity was checked.
    unsafe { libc::killpg(group, libc::SIGKILL) };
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
    use crate::session::completion::{notify, process_completion, NotifyOutcome};
    use crate::session::process_machine::{Closed, Ended, Running, State};
    use crate::session::processes::{append_start, append_stop_if_open};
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

    /// The notices a reconcile reports, and the wakes it asks for.
    fn run(gait_dir: &Path) -> (Vec<Notice>, usize) {
        let done = reconcile(gait_dir, None).unwrap();
        let wakes = done.iter().filter(|r| r.wake.is_some()).count();
        (done.iter().map(|r| r.notice).collect(), wakes)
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
        let path = dir.path().join("lock");
        let held = try_lock(&path).unwrap().expect("a free lock");
        let _copy = held.file.try_clone().unwrap();
        drop(held);
        assert!(try_lock(&path).unwrap().is_some());
    }

    #[test]
    fn a_view_says_unreported_only_once_the_lock_is_free() {
        let dir = gait_dir_with_parent();
        let rec = record(dir.path(), "svc", GONE, true);
        append_start(dir.path(), &rec).unwrap();
        let lock = lock_path(dir.path(), PARENT, "svc");
        let status = || views(dir.path()).unwrap()[0].status;

        let held = try_lock(&lock).unwrap().expect("a free lock");
        assert_eq!(status(), RUNNING);
        append_stop_if_open(dir.path(), "svc", rec.started_at, 0).unwrap();
        assert_eq!(status(), "done");
        drop(held);
        assert_eq!(status(), ENDED_UNREPORTED);
        assert_eq!(notices(dir.path()), 0);
    }

    #[test]
    fn two_runs_of_one_parent_ask_for_one_wake() {
        let dir = gait_dir_with_parent();
        for name in ["a", "b"] {
            append_start(dir.path(), &record(dir.path(), name, GONE, true)).unwrap();
        }
        assert_eq!(run(dir.path()), (vec![Notice::Sent, Notice::Sent], 1));
    }

    #[test]
    fn a_gait_dir_that_cannot_be_read_is_an_error() {
        let dir = TempDir::new().unwrap();
        assert!(reconcile(&dir.path().join("absent"), None).is_err());
    }

    #[test]
    fn a_held_lock_is_skipped() {
        let dir = gait_dir_with_parent();
        let rec = record(dir.path(), "svc", GONE, true);
        append_start(dir.path(), &rec).unwrap();
        let lock = lock_path(dir.path(), PARENT, "svc");

        let held = try_lock(&lock).unwrap().expect("a free lock");
        assert!(try_lock(&lock).unwrap().is_none());
        assert_eq!(run(dir.path()), (vec![], 0));
        assert_eq!(only_run(dir.path()), (State::Running(Running), None));
        assert_eq!(notices(dir.path()), 0);

        drop(held);
        assert_eq!(run(dir.path()), (vec![Notice::Sent], 1));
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
                            run(dir.path()).1
                        })
                    })
                    .collect();
                both.into_iter().map(|t| t.join().unwrap()).sum()
            });
            run(dir.path());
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
        append_stop_if_open(dir.path(), "svc", rec.started_at, 0).unwrap();
        let repos = crate::git::Repos::production();
        let completion = process_completion(&rec, 0);
        let sent = notify(dir.path(), &repos, PARENT, &completion, None);
        assert!(matches!(sent, NotifyOutcome::Woke(_)), "{sent:?}");

        assert_eq!(run(dir.path()), (vec![Notice::Sent], 0));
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

            assert_eq!(run(dir.path()), (vec![Notice::Failed], 0));
            assert_eq!(only_run(dir.path()), (State::Ended(Ended), Some(exit)));
            let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
            assert!(!raw.contains("notified"), "{raw}");

            std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(run(dir.path()), (vec![Notice::Sent], 1));
            assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(exit)));
            assert_eq!(notices(dir.path()), 1);
        }
    }

    #[test]
    fn a_legacy_record_alive_is_left_and_dead_is_noticed_once() {
        let dir = gait_dir_with_parent();
        let old = record(dir.path(), "old", GONE, false);
        append_start(dir.path(), &old).unwrap();
        append_stop_if_open(dir.path(), "old", old.started_at, 0).unwrap();
        let (pid, reaper) = sleeper();
        append_start(dir.path(), &record(dir.path(), "live", pid, false)).unwrap();

        assert_eq!(run(dir.path()), (vec![], 0));
        assert_eq!(notices(dir.path()), 0);
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "a live legacy command is not killed"
        );

        unsafe { libc::killpg(pid, libc::SIGKILL) };
        reaper.join().unwrap();
        assert_eq!(run(dir.path()), (vec![Notice::Sent], 1));
        assert_eq!(run(dir.path()), (vec![], 0));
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

        assert_eq!(run(dir.path()), (vec![Notice::Sent], 1));
        reaper.join().unwrap();
        assert_eq!(only_run(dir.path()), (State::Closed(Closed), Some(-9)));
        assert_eq!(notices(dir.path()), 1);
    }

    #[test]
    fn a_missing_parent_closes_without_a_wake() {
        let dir = TempDir::new().unwrap();
        append_start(dir.path(), &record(dir.path(), "svc", GONE, true)).unwrap();

        assert_eq!(run(dir.path()), (vec![Notice::NoParent], 0));
        assert_eq!(only_run(dir.path()).0, State::Closed(Closed));
        let raw = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
        assert!(raw.contains(r#""outcome":"no_parent""#), "{raw}");
    }
}

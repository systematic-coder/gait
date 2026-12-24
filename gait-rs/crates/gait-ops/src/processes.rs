//! Process-registry verbs: `list`, `stop`, `reconcile`, over
//! `<gait_dir>/processes.jsonl`. `list` only reads. `stop` asks; the holder of
//! the process's lock records the end.

use crate::OpError;
use gait_state::session::processes::{
    active, append_kill_asked, is_alive, migrate_legacy_registry, process_id, signalable_group,
    state_of,
};
use gait_state::session::supervise_dir::{self, Reconciled, Signer};
use std::io;
use std::path::Path;

fn migrate(gait_dir: &Path) -> anyhow::Result<()> {
    migrate_legacy_registry(gait_dir).map_err(coded_error::into_anyhow)
}

//-----------------------------------------------------------------------------
// list
// -----------------------------------------------------------------------------

/// One process in the list output.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProcessRow {
    pub name: String,
    pub pid: i32,
    /// See [`supervise_dir::ProcessView`].
    pub status: String,
    pub log_path: String,
}

/// Outcome of `list`.
#[derive(Debug, serde::Serialize)]
pub struct ProcessListOutcome {
    pub rows: Vec<ProcessRow>,
}

impl ProcessListOutcome {
    /// The CLI's only rendering — no plain-text form exists.
    pub fn to_json(&self, pretty: bool) -> String {
        crate::render_json(&self.rows, pretty)
    }
}

/// The processes that are running or not yet reported; with `all`, also the
/// latest finished run of every name. Records nothing.
pub fn list(gait_dir: &Path, all: bool) -> anyhow::Result<ProcessListOutcome> {
    migrate(gait_dir)?;
    let views = supervise_dir::views(gait_dir)?;
    let rows = views
        .iter()
        .enumerate()
        .filter(|(i, view)| {
            let latest = || {
                !views[i + 1..]
                    .iter()
                    .any(|later| later.record.name == view.record.name)
            };
            view.is_open() || (all && latest())
        })
        .map(|(_, view)| ProcessRow {
            name: view.record.name.clone(),
            pid: view.record.pid,
            status: view.status.to_owned(),
            log_path: view.record.log_path.clone(),
        })
        .collect();

    Ok(ProcessListOutcome { rows })
}

// -----------------------------------------------------------------------------
// stop
// -----------------------------------------------------------------------------

/// The record of the process `name` that has no `stop` yet.
pub fn running(
    gait_dir: &Path,
    name: &str,
) -> anyhow::Result<gait_state::proto::gait::log::v1::ProcessStart> {
    migrate(gait_dir)?;
    if let Some(rec) = active(gait_dir)?.into_iter().find(|r| r.name == name) {
        return Ok(rec);
    }
    let why = if state_of(gait_dir)?.iter().any(|run| run.0.name == name) {
        format!("process '{name}' is not running")
    } else {
        format!("no process named '{name}'")
    };
    Err(coded_error::into_anyhow(OpError::NotFound(why)))
}

/// Outcome of `stop`: what happened when stopping a process.
#[derive(Debug, serde::Serialize)]
pub struct StopOutcome {
    /// The process name.
    pub id: String,
    /// The process ID of the process.
    pub pid: i32,
    /// Whether the process was reported alive before we signalled it.
    pub was_alive: bool,
    /// Whether we sent a SIGTERM to the process group (true only if was_alive).
    pub signalled: bool,
    /// What the reconcile of this process did, if it had anything to do.
    #[serde(skip)]
    pub reconciled: Option<Reconciled>,
}

impl StopOutcome {
    /// The CLI's only rendering — no plain-text form exists.
    pub fn to_json(&self, pretty: bool) -> String {
        crate::render_json(self, pretty)
    }
}

/// SIGTERM the group; one that is already gone is not an error.
fn signal_pgid(pgid: i32) -> io::Result<()> {
    // SAFETY: a plain signal to a group whose leader's identity was checked.
    if unsafe { libc::killpg(pgid, libc::SIGTERM) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(())
}

/// Ask the running process `name` to stop: record the request, SIGTERM its
/// group, then reconcile it in case no one else is looking after it. No `stop`
/// line is written while the command exists.
pub fn stop(gait_dir: &Path, name: &str, signer: Signer<'_>) -> anyhow::Result<StopOutcome> {
    let rec = running(gait_dir, name)?;
    let id = process_id(&rec.name, rec.started_at);
    let group = signalable_group(&rec).filter(|_| is_alive(&rec));
    if let Some(group) = group {
        append_kill_asked(gait_dir, &id)?;
        signal_pgid(group)?;
    }
    let was_alive = group.is_some();
    Ok(StopOutcome {
        id: name.to_string(),
        pid: rec.pid,
        was_alive,
        signalled: was_alive,
        reconciled: supervise_dir::reconcile_one(gait_dir, &id, signer)?,
    })
}

// -----------------------------------------------------------------------------
// reconcile
// -----------------------------------------------------------------------------

/// Finish what lost supervisors left; see [`supervise_dir::reconcile`].
pub fn reconcile(gait_dir: &Path, signer: Signer<'_>) -> anyhow::Result<Vec<Reconciled>> {
    migrate(gait_dir)?;
    Ok(supervise_dir::reconcile(gait_dir, signer)?)
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use gait_state::proto::gait::log::v1 as pb;
    use gait_state::session::processes::append_start;

    fn make_rec(name: &str, pid: i32) -> pb::ProcessStart {
        pb::ProcessStart {
            name: name.to_owned(),
            pid,
            pgid: pid,
            started_at: 12345,
            cmd: "echo hello".to_owned(),
            cwd: "/tmp".to_owned(),
            log_path: format!("/tmp/{}.log", name),
            session: String::new(),
            ..Default::default()
        }
    }

    /// A real process for the "alive" side: a made-up pid reads as dead.
    #[test]
    fn list_tells_a_running_process_from_an_unreported_one() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let dir = tempfile::TempDir::new().unwrap();

        let mut child = unsafe {
            Command::new("sleep")
                .arg("999")
                .pre_exec(|| {
                    libc::setsid();
                    Ok(())
                })
                .spawn()
                .expect("spawn sleep 999")
        };
        let pid = child.id() as i32;
        let started_at =
            gait_state::process::proc_start_time(pid).expect("proc_start_time for child");
        let alive = pb::ProcessStart {
            name: "alive-process".to_owned(),
            pid,
            pgid: pid,
            started_at,
            cmd: "sleep 999".to_owned(),
            cwd: "/tmp".to_owned(),
            log_path: "/tmp/alive-process.log".to_owned(),
            session: String::new(),
            ..Default::default()
        };
        append_start(dir.path(), &alive).unwrap();

        // A dead entry with no recorded Stop (fake pid, bogus started_at).
        let dead = pb::ProcessStart {
            name: "dead-process".to_owned(),
            pid: 999999,
            pgid: 999999,
            started_at: u64::MAX,
            cmd: "sleep 999".to_owned(),
            cwd: "/tmp".to_owned(),
            log_path: "/tmp/dead-process.log".to_owned(),
            session: String::new(),
            ..Default::default()
        };
        append_start(dir.path(), &dead).unwrap();

        let outcome = list(dir.path(), false).unwrap();
        assert_eq!(outcome.rows.len(), 2, "both are still open");

        // `--all` lists the same: the dead one is still unreported.
        let all = list(dir.path(), true).unwrap();
        let names_statuses: Vec<(&str, &str)> = all
            .rows
            .iter()
            .map(|r| (r.name.as_str(), r.status.as_str()))
            .collect();
        assert_eq!(
            names_statuses,
            vec![
                ("alive-process", "running"),
                ("dead-process", "ended-unreported")
            ]
        );

        let _ = child.kill();
        let _ = child.wait();
    }

    /// A record from a gait without supervisors that has a `stop` is history: `"done"` for exit
    /// code 0, and only under `--all`.
    #[test]
    fn list_all_classifies_clean_stop_as_done() {
        let dir = tempfile::TempDir::new().unwrap();
        let rec = make_rec("finished-process", 12345);
        append_start(dir.path(), &rec).unwrap();
        gait_state::session::processes::append_stop_if_open(
            dir.path(),
            "finished-process",
            12345,
            0,
        )
        .unwrap();

        let default_view = list(dir.path(), false).unwrap();
        assert!(
            default_view.rows.is_empty(),
            "done processes are hidden by default"
        );

        let all = list(dir.path(), true).unwrap();
        assert_eq!(all.rows.len(), 1);
        assert_eq!(all.rows[0].status, "done");
    }

    #[test]
    fn list_records_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        append_start(dir.path(), &make_rec("gone", i32::MAX - 1)).unwrap();
        let registry = dir.path().join("processes.jsonl");
        let before = std::fs::read(&registry).unwrap();
        assert_eq!(list(dir.path(), false).unwrap().rows.len(), 1);
        assert_eq!(list(dir.path(), true).unwrap().rows.len(), 1);
        assert_eq!(std::fs::read(&registry).unwrap(), before);
    }

    #[test]
    fn list_empty_when_no_processes() {
        let dir = tempfile::TempDir::new().unwrap();
        let outcome = list(dir.path(), false).unwrap();
        assert!(outcome.rows.is_empty());
        let outcome_all = list(dir.path(), true).unwrap();
        assert!(outcome_all.rows.is_empty());
    }

    #[test]
    fn stop_on_a_dead_process_signals_nothing_and_reconciles_it() {
        let dir = tempfile::TempDir::new().unwrap();
        append_start(dir.path(), &make_rec("dead-process", i32::MAX - 1)).unwrap();

        let outcome = stop(dir.path(), "dead-process", None).unwrap();

        assert_eq!(outcome.id, "dead-process");
        assert!(!outcome.was_alive);
        assert!(!outcome.signalled);
        assert!(
            outcome.reconciled.is_none(),
            "an unsupervised record is finished history: {:?}",
            outcome.reconciled
        );
        let registry = std::fs::read_to_string(dir.path().join("processes.jsonl")).unwrap();
        assert!(!registry.contains("kill_asked"), "{registry}");
        assert!(registry.contains(r#""kind":"stop""#), "{registry}");
        assert!(!registry.contains("notified"), "{registry}");
        let err = stop(dir.path(), "dead-process", None).unwrap_err();
        assert!(err.to_string().contains("is not running"), "{err}");
    }

    #[test]
    fn stop_not_found_returns_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let rec = make_rec("existing-process", 7777);
        append_start(dir.path(), &rec).unwrap();

        let err = stop(dir.path(), "nonexistent", None).unwrap_err();
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&err),
            Some(OpError::NotFound(_))
        ));
    }

    // -- JSON rendering (golden) --

    #[test]
    fn process_list_outcome_to_json_golden() {
        let out = ProcessListOutcome {
            rows: vec![ProcessRow {
                name: "build".to_string(),
                pid: 1234,
                status: "running".to_string(),
                log_path: "/tmp/build.log".to_string(),
            }],
        };
        assert_eq!(
            out.to_json(false),
            "[{\"name\":\"build\",\"pid\":1234,\"status\":\"running\",\"log_path\":\"/tmp/build.log\"}]"
        );
    }

    #[test]
    fn process_list_outcome_to_json_empty() {
        let out = ProcessListOutcome { rows: vec![] };
        assert_eq!(out.to_json(false), "[]");
    }

    #[test]
    fn stop_outcome_to_json_golden() {
        let out = StopOutcome {
            id: "build".to_string(),
            pid: 1234,
            was_alive: true,
            signalled: true,
            reconciled: None,
        };
        assert_eq!(
            out.to_json(false),
            "{\"id\":\"build\",\"pid\":1234,\"was_alive\":true,\"signalled\":true}"
        );
    }
}

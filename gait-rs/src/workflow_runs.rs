//! Reading a workflow run's append-only event log.
//!
//! The on-disk layout is `{RUNS_DIR}/{run_id}/{LOG_FILE}`: one
//! [`WorkflowEvent`] per line (JSON via pbjson, camelCase). The writer lives in
//! `gait-workflow`; this is the one reader, kept here so that crates below
//! `gait-workflow` can read run logs too.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::proto::gait::workflow::v1::{workflow_event::Kind, WorkflowEvent};

/// The directory under the gait dir that holds one subdirectory per run.
pub const RUNS_DIR: &str = "workflow-runs";

/// The event log file inside a run's directory.
pub const LOG_FILE: &str = "log.jsonl";

/// Why [`belongs_to_a_step`] cannot tell: a file it must read cannot be read, or
/// a log above the session is missing (the session was persisted or discarded)
/// and some run names a session, so what spawned it is not known.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.wake")]
pub enum StepUnknown {
    #[error("{}: {cause}", path.display())]
    #[coded(code = "step_unknown", class = Infrastructure)]
    Unreadable {
        path: PathBuf,
        #[source]
        cause: anyhow::Error,
    },
}

/// Whether `session_id` belongs to a workflow step: a session a step ran in, or
/// one spawned from a step, followed up its `assigned_by` chain. A step is named
/// by a `NodeStart` in a run log. No runs dir, and no run log in a gait dir where
/// no step ever ran, is no step; any other failure to read is an error naming the
/// file, since then it is not known. So is a missing log above `session_id` once
/// some run names a session: a persisted or discarded session has no log left,
/// and what spawned it cannot be told, so it is not woken.
pub fn belongs_to_a_step(gait_dir: &Path, session_id: &str) -> Result<bool, StepUnknown> {
    let (candidates, cut) = candidates(gait_dir, session_id)?;
    let runs = gait_dir.join(RUNS_DIR);
    let entries = match std::fs::read_dir(&runs) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(unreadable(&runs, e.into())),
    };
    let mut belongs = false;
    let mut names_a_session = false;
    for entry in entries {
        let dir = match entry {
            Ok(entry) => entry.path(),
            Err(e) => return Err(unreadable(&runs, e.into())),
        };
        match std::fs::metadata(&dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(&dir, e.into())),
        }
        let log = dir.join(LOG_FILE);
        let (events, _) = read_log(&log).map_err(|cause| unreadable(&log, cause))?;
        for ev in &events {
            belongs |= names_a_candidate(ev, &candidates);
            names_a_session |= names_a_session_event(ev);
        }
    }
    if belongs {
        return Ok(true);
    }
    if let Some(cut) = cut {
        if names_a_session {
            let cause = anyhow::anyhow!(
                "no log: that session was persisted or discarded, so what spawned it is not known"
            );
            return Err(unreadable(&cut, cause));
        }
    }
    Ok(false)
}

/// `session_id` and each session above it through `assigned_by`, once each, and
/// the log path at which the walk stopped for want of a session's log: the first
/// session above `session_id` whose log is missing, since a persisted or
/// discarded session has none left. `session_id`'s own missing log is no cut.
fn candidates(
    gait_dir: &Path,
    session_id: &str,
) -> Result<(HashSet<String>, Option<PathBuf>), StepUnknown> {
    let mut seen = HashSet::new();
    let mut cut = None;
    let mut next = Some(session_id.to_string());
    while let Some(id) = next.take() {
        if !seen.insert(id.clone()) {
            break;
        }
        let path = crate::session::live::log_path(gait_dir, &id);
        match std::fs::metadata(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if id != session_id {
                    cut = Some(path);
                }
                break;
            }
            Err(e) => return Err(unreadable(&path, e.into())),
        }
        let meta = crate::session::session_meta::read_session_meta(gait_dir, &id)
            .map_err(|cause| unreadable(&path, cause))?;
        next = meta.assigned_by;
    }
    Ok((seen, cut))
}

/// Whether `ev` is a `NodeStart` naming one of `candidates`.
fn names_a_candidate(ev: &WorkflowEvent, candidates: &HashSet<String>) -> bool {
    matches!(
        &ev.kind,
        Some(Kind::NodeStart(start))
            if !start.session_id.is_empty() && candidates.contains(&start.session_id)
    )
}

/// Whether `ev` is a `NodeStart` naming any session.
fn names_a_session_event(ev: &WorkflowEvent) -> bool {
    matches!(
        &ev.kind,
        Some(Kind::NodeStart(start)) if !start.session_id.is_empty()
    )
}

fn unreadable(path: &Path, cause: anyhow::Error) -> StepUnknown {
    StepUnknown::Unreadable {
        path: path.to_path_buf(),
        cause,
    }
}

/// The events in the log at `path`, and whether the file ends with a complete
/// line, so that a line can be appended to it as it is. A missing log has no
/// events.
pub fn read_log(path: &Path) -> anyhow::Result<(Vec<WorkflowEvent>, bool)> {
    // Bytes, not a string: a torn line can end inside a character.
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), true)),
        Err(e) => anyhow::bail!("cannot read workflow run log {}: {e}", path.display()),
    };
    let mut ends_complete = bytes.is_empty() || bytes.ends_with(b"\n");
    let lines: Vec<&[u8]> = bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .collect();
    let mut events = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        match serde_json::from_slice::<WorkflowEvent>(line) {
            Ok(ev) => events.push(ev),
            Err(_)
                if i == lines.len() - 1
                    && serde_json::from_slice::<serde_json::Value>(line).is_err() =>
            {
                ends_complete = false;
            }
            Err(e) => {
                anyhow::bail!(
                    "corrupt workflow run log at {} (line {} of {}): {}",
                    path.display(),
                    i + 1,
                    lines.len(),
                    e
                );
            }
        }
    }
    Ok((events, ends_complete))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::gait::workflow::v1::{workflow_event::Kind, NodeStart};
    use crate::session::log::{init_session, InitSessionOpts};

    /// A run's log, written as `body`.
    fn write_log(gait_dir: &Path, run: &str, body: &str) {
        let dir = gait_dir.join(RUNS_DIR).join(run);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(LOG_FILE), body).unwrap();
    }

    /// One line of a run log: a `NodeStart` of a turn naming `session_id`.
    fn node_start(session_id: &str) -> String {
        let kind = Kind::NodeStart(NodeStart {
            node_id: "t".into(),
            node_type: "turn".into(),
            attempt: 1,
            session_id: session_id.into(),
        });
        let ev = crate::proto::workflow_envelope::mint(1, kind, None);
        format!("{}\n", serde_json::to_string(&ev).unwrap())
    }

    /// Session `id`, spawned by `parent`.
    fn spawned_by(gait_dir: &Path, id: &str, parent: &str) {
        let log_path = crate::session::live::log_path(gait_dir, id);
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        init_session(InitSessionOpts {
            log_path,
            id: id.to_string(),
            model: String::new(),
            codebase_hash: String::new(),
            codebase_dirty: false,
            assigned_by: Some(parent.to_string()),
            codebase_path: None,
            notify_done: false,
        })
        .unwrap();
    }

    #[test]
    fn a_session_named_by_a_turn_step_or_spawned_by_one_belongs_to_a_step() {
        let dir = tempfile::TempDir::new().unwrap();
        let gait = dir.path();
        assert!(!belongs_to_a_step(gait, "sstep").unwrap(), "no runs dir");

        write_log(gait, "run-a", &node_start("sstep"));
        spawned_by(gait, "schild", "sstep");
        assert!(belongs_to_a_step(gait, "sstep").unwrap());
        assert!(!belongs_to_a_step(gait, "sother").unwrap());
        assert!(belongs_to_a_step(gait, "schild").unwrap());

        write_log(gait, "run-b", "{}\nnot json\n{}\n");
        let err = belongs_to_a_step(gait, "sother").unwrap_err();
        assert!(err.to_string().contains("run-b"), "{err}");
    }

    #[test]
    fn a_missing_ancestor_log_is_not_taken_for_the_end_of_the_chain() {
        let dir = tempfile::TempDir::new().unwrap();
        let gait = dir.path();
        spawned_by(gait, "schild", "sgone");
        assert!(!belongs_to_a_step(gait, "schild").unwrap());

        write_log(gait, "run-a", &node_start("sstep"));
        let err = belongs_to_a_step(gait, "schild").unwrap_err();
        assert!(err.to_string().contains("sgone"), "{err}");

        spawned_by(gait, "sgrand", "schild");
        let err = belongs_to_a_step(gait, "sgrand").unwrap_err();
        assert!(err.to_string().contains("sgone"), "{err}");

        spawned_by(gait, "sunder", "sstep");
        assert!(belongs_to_a_step(gait, "sunder").unwrap());

        assert!(!belongs_to_a_step(gait, "sother").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_run_dir_that_cannot_be_examined_is_not_skipped() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::TempDir::new().unwrap();
        let gait = dir.path();
        let runs = gait.join(RUNS_DIR);
        std::fs::create_dir_all(&runs).unwrap();
        std::fs::write(runs.join("note"), "a plain file").unwrap();
        symlink("nowhere", runs.join("gone")).unwrap();
        assert!(!belongs_to_a_step(gait, "sother").unwrap());

        symlink("loop", runs.join("loop")).unwrap();
        let err = belongs_to_a_step(gait, "sother").unwrap_err();
        assert!(err.to_string().contains("loop"), "{err}");
    }
}

//! Append-only pbjson event log for a single workflow run.
//!
//! File layout: one [`WorkflowEvent`] per line in
//! `{workflow_runs_dir}/{run_id}/log.jsonl` (JSON via pbjson, camelCase).
//! Single-writer, append-only. State for a run is reconstructed by replaying
//! events.
//!
//! Each line is an enveloped [`WorkflowEvent`] (`id`/`seq`/`parents`/
//! `content_hash`) minted via `workflow_envelope::mint`; hashes are recorded,
//! not verified on read (matches the session log).
//!
//! Appends are serialized by an advisory lock on a dedicated sibling lock
//! file (`log.jsonl.lock`), so separate handles — and separate processes —
//! can never mint the same `seq` or interleave torn writes.

use std::io::Write;
use std::path::{Path, PathBuf};

use gait_core::proto::gait::workflow::v1::{
    NodeComplete, NodeError, NodeErrorKind, NodeStart, WorkflowComplete, WorkflowError,
    WorkflowEvent, WorkflowGate, WorkflowStart,
};

/// Current format generation for the workflow run log. Mirrors the contract
/// used by `gait.log.v1` (bump on breaking schema changes).
pub const WORKFLOW_LOG_VERSION: u32 = 1;

/// A handle to an open workflow-run log file. Use [`WorkflowRunLog::create`]
/// to start a new run, or [`WorkflowRunLog::open`] to attach to an existing
/// run (e.g. on resume after a gate pause).
#[derive(Debug)]
pub struct WorkflowRunLog {
    path: PathBuf,
}

impl WorkflowRunLog {
    /// Create a new workflow-run log at `{workflow_runs_dir}/{run_id}/log.jsonl`.
    /// The run directory is created if it does not exist; the log file itself
    /// is created exclusively (`O_CREAT | O_EXCL`) — if it already exists,
    /// this returns an error rather than truncating a live run.
    pub fn create(workflow_runs_dir: &Path, run_id: &str) -> anyhow::Result<Self> {
        let run_dir = workflow_runs_dir.join(run_id);
        std::fs::create_dir_all(&run_dir)?;
        let path = run_dir.join("log.jsonl");
        // O_EXCL: fail loudly rather than truncating a live run on ID collision.
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| {
                anyhow::anyhow!(
                    "workflow run log already exists at {}: {}",
                    path.display(),
                    e
                )
            })?;
        Ok(Self { path })
    }

    /// Open an existing workflow-run log at `{workflow_runs_dir}/{run_id}/log.jsonl`
    /// for append-only writes. The file must already exist; use [`create`] to
    /// start a new run.
    pub fn open(workflow_runs_dir: &Path, run_id: &str) -> anyhow::Result<Self> {
        let path = workflow_runs_dir.join(run_id).join("log.jsonl");
        if !path.exists() {
            anyhow::bail!("workflow run log not found: {}", path.display());
        }
        Ok(Self { path })
    }

    /// Path to the underlying log file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read all events from the log. Blank lines are skipped. Never writes: a
    /// reader needs no lock, also while another process appends.
    ///
    /// Tail-tolerant: because writes are append-only, a crash mid-`writeln!`, or an
    /// append still under way, can only ever tear the LAST line. If the last
    /// non-blank line is not JSON at all it is left out of the result; the next
    /// append removes it from the file. A last line that IS valid JSON but does
    /// not parse as a [`WorkflowEvent`], or a parse failure on any EARLIER line,
    /// is real corruption, not a torn write, and hard-errors.
    pub fn read_events(&self) -> anyhow::Result<Vec<WorkflowEvent>> {
        Ok(self.read_with_tail()?.0)
    }

    /// The events, and whether the file ends with a complete line, so that a line
    /// can be appended to it as it is.
    fn read_with_tail(&self) -> anyhow::Result<(Vec<WorkflowEvent>, bool)> {
        if !self.path.exists() {
            return Ok((Vec::new(), true));
        }
        // Bytes, not a string: a torn line can end inside a character.
        let bytes = std::fs::read(&self.path)?;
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
                        self.path.display(),
                        i + 1,
                        lines.len(),
                        e
                    );
                }
            }
        }
        Ok((events, ends_complete))
    }

    /// Path to the advisory lock file guarding append-serialization, sibling
    /// to the log: `{...}/log.jsonl.lock`. It is never read as a run (only
    /// `log.jsonl` is).
    fn lock_path(&self) -> PathBuf {
        let mut p = self.path.clone().into_os_string();
        p.push(".lock");
        PathBuf::from(p)
    }

    /// Rewrite the log file to contain exactly `events`, one JSON line each.
    /// Used by an append, under the append lock, to take a torn trailing write
    /// off disk first.
    ///
    /// Crash-atomic: writes to a sibling temp file in the same directory,
    /// then renames it over the real path. Rename is atomic on the same
    /// filesystem, so a crash mid-rewrite leaves either the old (torn-tail)
    /// file or the fully-written new (clean) file — never a half-written
    /// one. Using `std::fs::write` directly on `self.path` would `O_TRUNC`
    /// the file first, and a crash between truncation and write completing
    /// would lose the ENTIRE log, not just the already-dropped torn tail.
    fn rewrite_clean(&self, events: &[WorkflowEvent]) -> anyhow::Result<()> {
        let mut buf = String::new();
        for ev in events {
            buf.push_str(&serde_json::to_string(ev)?);
            buf.push('\n');
        }
        let tmp_path = self.path.with_extension("jsonl.tmp");
        std::fs::write(&tmp_path, buf)?;
        std::fs::rename(&tmp_path, &self.path)?;
        Ok(())
    }

    // -- writers ------------------------------------------------------------

    /// Append a workflow start event for a script (JS) workflow. The script's
    /// path, sha256, and full source text are recorded so the run log is
    /// self-describing.
    pub fn script_workflow_start(
        &self,
        run_id: &str,
        workflow: &str,
        script_path: &str,
        script_sha256: &str,
        script_source: &str,
        args: &[String],
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::WorkflowStart(WorkflowStart {
            run_id: run_id.to_string(),
            workflow: workflow.to_string(),
            args: args.to_vec(),
            script_path: script_path.to_string(),
            script_sha256: script_sha256.to_string(),
            script_source: script_source.to_string(),
        }))
    }

    /// Append a node start event.
    pub fn node_start(
        &self,
        node_id: &str,
        node_type: &str,
        attempt: u32,
        session_id: &str,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::NodeStart(NodeStart {
            node_id: node_id.to_string(),
            node_type: node_type.to_string(),
            attempt,
            session_id: session_id.to_string(),
        }))
    }

    /// Append a node complete event.
    pub fn node_complete(
        &self,
        node_id: &str,
        session_id: &str,
        output: &str,
        exit_code: Option<i32>,
        json_output: &str,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::NodeComplete(NodeComplete {
            node_id: node_id.to_string(),
            session_id: session_id.to_string(),
            output: output.to_string(),
            exit_code,
            json_output: json_output.to_string(),
        }))
    }

    /// Append a node error event.
    pub fn node_error(
        &self,
        node_id: &str,
        error: &str,
        attempt: u32,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::NodeError(NodeError {
            node_id: node_id.to_string(),
            error: error.to_string(),
            attempt,
            ..Default::default()
        }))
    }

    /// Append a node error event with an explicit kind (e.g. CONTINUED for a
    /// step whose `onFail: "continue"` resolved its failure to the script).
    pub fn node_error_kind(
        &self,
        node_id: &str,
        error: &str,
        attempt: u32,
        kind: NodeErrorKind,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::NodeError(NodeError {
            node_id: node_id.to_string(),
            error: error.to_string(),
            attempt,
            kind: kind as i32,
        }))
    }

    /// Append a node error event with kind CANCELLED (an in-flight step that
    /// was cancelled, e.g. by a sibling failure or an interrupted run).
    pub fn node_cancelled(
        &self,
        node_id: &str,
        reason: &str,
        attempt: u32,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::NodeError(NodeError {
            node_id: node_id.to_string(),
            error: reason.to_string(),
            attempt,
            kind: NodeErrorKind::Cancelled as i32,
        }))
    }

    /// Append a workflow gate pause event.
    pub fn workflow_gate(&self, node_id: &str, message: &str) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::WorkflowGate(WorkflowGate {
            node_id: node_id.to_string(),
            message: message.to_string(),
        }))
    }

    /// Append a workflow complete event.
    pub fn workflow_complete(&self, run_id: &str) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::WorkflowComplete(WorkflowComplete {
            run_id: run_id.to_string(),
        }))
    }

    /// Append a workflow error event (terminal failure).
    pub fn workflow_error(
        &self,
        run_id: &str,
        failed_node: &str,
        error: &str,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        self.emit(Kind::WorkflowError(WorkflowError {
            run_id: run_id.to_string(),
            failed_node: failed_node.to_string(),
            error: error.to_string(),
        }))
    }

    /// Append a hook-run event (before/after node hook execution).
    pub fn hook_run(
        &self,
        node_id: &str,
        hook_type: &str,
        command: &str,
        exit_code: i32,
    ) -> anyhow::Result<WorkflowEvent> {
        use gait_core::proto::gait::workflow::v1::{workflow_event::Kind, WorkflowHookRun};
        self.emit(Kind::HookRun(WorkflowHookRun {
            node_id: node_id.to_string(),
            hook_type: hook_type.to_string(),
            command: command.to_string(),
            exit_code,
        }))
    }

    /// Mint an enveloped WorkflowEvent for `kind` (chained after the current
    /// tail) and append it as one JSON line. Hashes are RECORDED, not verified
    /// on read — mirrors the session log.
    ///
    /// The whole read-tail → mint → append sequence is serialized by an
    /// advisory exclusive lock on a dedicated sibling lock file
    /// (`log.jsonl.lock`, via stable `File::lock`), so separate handles and
    /// separate processes can never read the same tail and mint the same
    /// `seq`, nor interleave torn writes. The lock is held across the
    /// `read_events()` call — including if it errors —
    /// and released when the lock file handle drops.
    fn emit(
        &self,
        kind: gait_core::proto::gait::workflow::v1::workflow_event::Kind,
    ) -> anyhow::Result<WorkflowEvent> {
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.lock_path())?;
        lock.lock()?;

        let result = self.emit_locked(kind);

        drop(lock);
        result
    }

    /// The read-tail → mint → append body of [`emit`], run while the lock
    /// file is held. Separated out so the lock covers the whole sequence and
    /// is released on every return path.
    fn emit_locked(
        &self,
        kind: gait_core::proto::gait::workflow::v1::workflow_event::Kind,
    ) -> anyhow::Result<WorkflowEvent> {
        let (mut events, ends_complete) = self.read_with_tail()?;
        if !ends_complete {
            gait_core::err_line!(
                "[gait workflow] {}: repairing the last line (torn write from a mid-write crash)",
                self.path.display()
            );
            self.rewrite_clean(&events)?;
        }
        let prev = events.pop();
        let ev =
            gait_core::proto::workflow_envelope::mint(WORKFLOW_LOG_VERSION, kind, prev.as_ref());
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{}", serde_json::to_string(&ev)?)?;
        Ok(ev)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn script_workflow_start_writes_and_reads_back_script_fields() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-script").unwrap();
        let args = vec!["--flag".to_string(), "x".to_string()];
        log.script_workflow_start(
            "run-script",
            "my-script-wf",
            "scripts/wf.js",
            "deadbeef",
            "export default async () => {}",
            &args,
        )
        .unwrap();

        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        let events = log.read_events().unwrap();
        assert_eq!(events.len(), 1);
        let Kind::WorkflowStart(start) = &events[0].kind.as_ref().unwrap() else {
            panic!("expected a WorkflowStart event");
        };
        assert_eq!(start.run_id, "run-script");
        assert_eq!(start.workflow, "my-script-wf");
        assert_eq!(start.script_path, "scripts/wf.js");
        assert_eq!(start.script_sha256, "deadbeef");
        assert_eq!(start.script_source, "export default async () => {}");
        assert_eq!(start.args, args);
    }

    #[test]
    fn log_roundtrips_workflow_start() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "test-run-20260616-120000").unwrap();
        log.script_workflow_start(
            "test-run-20260616-120000",
            "test-workflow",
            "workflows/test.js",
            "deadbeef",
            "export default async () => {}",
            &[],
        )
        .unwrap(); // return value (WorkflowEvent) is intentionally discarded in tests
        let events = log.read_events().unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].kind.is_some());
    }

    #[test]
    fn workflow_event_has_envelope_fields() {
        let ev = gait_core::proto::gait::workflow::v1::WorkflowEvent {
            version: WORKFLOW_LOG_VERSION,
            id: "abc".into(),
            seq: 1,
            ts: 0,
            content_hash: String::new(),
            parents: vec![],
            kind: None,
        };
        assert_eq!(ev.seq, 1);
        assert_eq!(ev.id, "abc");
    }

    #[test]
    fn appended_events_carry_monotonic_envelope() {
        use gait_core::proto::hash::content_hash;
        use gait_core::proto::workflow_envelope::body_json;
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-x").unwrap();
        log.node_start("a", "shell", 1, "sa").unwrap();
        log.node_complete("a", "sa", "ok", Some(0), "{}").unwrap();
        let evs = log.read_events().unwrap();
        assert_eq!(evs[0].seq, 1);
        assert!(evs[0].parents.is_empty());
        assert_eq!(evs[1].seq, 2);
        assert_eq!(evs[1].parents, vec![evs[0].id.clone()]);
        assert!(!evs[0].id.is_empty() && evs[0].id != evs[1].id);
        for e in &evs {
            assert_eq!(e.content_hash, content_hash(e.version, &body_json(e)));
        }
    }

    #[test]
    fn hook_run_writer_records_typed_event() {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-h").unwrap();
        log.hook_run("n", "before", "echo hi", 0).unwrap();
        let evs = log.read_events().unwrap();
        assert!(matches!(evs[0].kind, Some(Kind::HookRun(_))));
    }

    #[test]
    fn hook_run_is_a_typed_kind() {
        use gait_core::proto::gait::workflow::v1::{workflow_event::Kind, WorkflowHookRun};
        let k = Kind::HookRun(WorkflowHookRun {
            node_id: "n".into(),
            hook_type: "before".into(),
            command: "echo hi".into(),
            exit_code: 0,
        });
        assert!(matches!(k, Kind::HookRun(_)));
    }

    #[test]
    fn node_cancelled_writes_a_cancelled_kind_node_error() {
        use gait_core::proto::gait::workflow::v1::workflow_event::Kind;
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-cancel").unwrap();
        log.node_start("a", "shell", 1, "").unwrap();
        log.node_cancelled("a", "workflow run interrupted", 1)
            .unwrap();
        let evs = log.read_events().unwrap();
        assert_eq!(evs.len(), 2);
        let Kind::NodeError(ne) = &evs[1].kind.as_ref().unwrap() else {
            panic!("expected a NodeError event");
        };
        assert_eq!(ne.node_id, "a");
        assert_eq!(ne.error, "workflow run interrupted");
        assert_eq!(ne.attempt, 1);
        assert_eq!(ne.kind, NodeErrorKind::Cancelled as i32);
    }

    #[test]
    fn a_torn_last_line_is_skipped_by_readers_and_removed_by_the_next_append() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-torn").unwrap();
        log.node_start("a", "shell", 1, "sa").unwrap();
        log.node_complete("a", "sa", "ok", Some(0), "{}").unwrap();

        // Simulate a crash mid-writeln!: append a truncated, unparseable line
        // directly to the file (no trailing newline, matches a torn write).
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            write!(
                f,
                r#"{{"version":1,"id":"broken","seq":3,"kind":{{"nodeStart"#
            )
            .unwrap();
        }

        let torn = std::fs::read(log.path()).unwrap();
        let events = log.read_events().unwrap();
        assert_eq!(
            events.len(),
            2,
            "the torn trailing line must be dropped, not fail the whole read"
        );
        assert_eq!(
            std::fs::read(log.path()).unwrap(),
            torn,
            "a read must not write"
        );

        log.workflow_complete("run-torn").unwrap();
        assert_eq!(log.read_events().unwrap().len(), 3);
        let raw = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            !raw.contains("broken"),
            "the torn line's bytes must be gone from disk after an append, got: {raw}"
        );
    }

    #[test]
    fn a_line_torn_inside_a_character_is_skipped() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-char").unwrap();
        log.node_start("a", "shell", 1, "sa").unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(log.path())
            .unwrap();
        // The first byte of a two-byte character.
        f.write_all(b"{\"id\":\"\xc3").unwrap();

        assert_eq!(log.read_events().unwrap().len(), 1);
        log.node_complete("a", "sa", "ok", Some(0), "{}").unwrap();
        assert_eq!(log.read_events().unwrap().len(), 2);
    }

    #[test]
    fn an_append_after_a_last_line_without_its_newline_starts_a_new_line() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-newline").unwrap();
        log.node_start("a", "shell", 1, "sa").unwrap();
        // A crash after the event was written, before its newline.
        let bytes = std::fs::read(log.path()).unwrap();
        std::fs::write(log.path(), &bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(log.read_events().unwrap().len(), 1);

        log.node_complete("a", "sa", "ok", Some(0), "{}").unwrap();
        assert_eq!(log.read_events().unwrap().len(), 2);
    }

    #[test]
    fn a_log_with_only_a_torn_line_reads_as_empty() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-only-line-torn").unwrap();

        // No complete events written yet — simulate a crash during the very
        // first writeln!, before any event ever completed.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            write!(
                f,
                r#"{{"version":1,"id":"broken","seq":1,"kind":{{"workflowStart"#
            )
            .unwrap();
        }

        let events = log.read_events().unwrap();
        assert_eq!(
            events.len(),
            0,
            "a torn-only-line log must read as empty, not error"
        );
    }

    #[test]
    fn an_append_after_a_torn_line_chains_onto_the_last_good_event() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-resume").unwrap();
        let first = log.node_start("a", "shell", 1, "sa").unwrap();

        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            write!(
                f,
                r#"{{"version":1,"id":"broken","seq":2,"kind":{{"nodeCom"#
            )
            .unwrap();
        }

        // A normal write after the crash must succeed and chain onto `first`,
        // not the dropped torn line — this is the "resume after crash" case.
        let second = log.node_complete("a", "sa", "ok", Some(0), "{}").unwrap();
        assert_eq!(second.parents, vec![first.id.clone()]);

        let events = log.read_events().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].id, first.id);
        assert_eq!(events[1].id, second.id);
    }

    #[test]
    fn read_events_hard_errors_on_non_last_line_corruption() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-mid-corrupt").unwrap();
        log.node_start("a", "shell", 1, "sa").unwrap();
        log.node_complete("a", "sa", "ok", Some(0), "{}").unwrap();

        // Garbage in the MIDDLE (a valid-looking line follows it), not the tail.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            writeln!(f, "not json at all").unwrap();
            writeln!(
                f,
                r#"{{"version":1,"id":"c","seq":4,"ts":0,"contentHash":"","parents":[],"kind":null}}"#
            )
            .unwrap();
        }

        let result = log.read_events();
        assert!(
            result.is_err(),
            "corruption that is NOT the last line must hard-error"
        );
    }

    #[test]
    fn schema_mismatch_last_line_is_an_error_and_file_is_untouched() {
        let dir = TempDir::new().unwrap();
        let log = WorkflowRunLog::create(dir.path(), "run-schema-mismatch").unwrap();
        log.node_start("a", "shell", 1, "sa").unwrap();

        // Append a complete, valid JSON line with an unknown field: it parses
        // as JSON but NOT as a WorkflowEvent. That is corruption, not a torn
        // write — read_events must hard-error and leave the file untouched.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(log.path())
                .unwrap();
            writeln!(
                f,
                r#"{{"version":1,"id":"b","seq":2,"ts":0,"contentHash":"","parents":[],"totallyUnknownField":true}}"#
            )
            .unwrap();
        }

        let before = std::fs::read(log.path()).unwrap();
        let err = log
            .read_events()
            .expect_err("a valid-JSON last line that is not a WorkflowEvent must hard-error");
        let message = format!("{err:#}");
        assert!(
            message.contains("corrupt workflow run log"),
            "error must name corruption, got: {message}"
        );
        assert_eq!(
            std::fs::read(log.path()).unwrap(),
            before,
            "the corrupt log file must be left byte-identical"
        );
    }
}

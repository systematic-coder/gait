//! Reading a workflow run's append-only event log.
//!
//! The on-disk layout is `{RUNS_DIR}/{run_id}/{LOG_FILE}`: one
//! [`WorkflowEvent`] per line (JSON via pbjson, camelCase). The writer lives in
//! `gait-workflow`; this is the one reader, kept here so that crates below
//! `gait-workflow` can read run logs too.

use std::path::Path;

use crate::proto::gait::workflow::v1::WorkflowEvent;

/// The directory under the gait dir that holds one subdirectory per run.
pub const RUNS_DIR: &str = "workflow-runs";

/// The event log file inside a run's directory.
pub const LOG_FILE: &str = "log.jsonl";

/// The events in the log at `path`, and whether the file ends with a complete
/// line, so that a line can be appended to it as it is.
pub fn read_log(path: &Path) -> anyhow::Result<(Vec<WorkflowEvent>, bool)> {
    if !path.exists() {
        return Ok((Vec::new(), true));
    }
    // Bytes, not a string: a torn line can end inside a character.
    let bytes = std::fs::read(path)?;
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

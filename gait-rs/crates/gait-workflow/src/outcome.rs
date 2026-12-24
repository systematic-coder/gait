//! Outcomes of a workflow engine run.

/// How a workflow engine run ended without an error.
#[derive(Debug, PartialEq)]
pub enum WorkflowOutcome {
    /// All work completed successfully.
    Completed,
    /// Workflow paused at a gate node, awaiting external input to resume.
    GatePaused,
    /// The run was stopped by a signal or by `gait workflow abort`. Its log has no
    /// final event.
    Stopped,
}

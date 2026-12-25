//! The gait-acp integration tests that set env vars the code reads from the
//! environment, or capture process-wide telemetry, so they cannot share the
//! `tests` program's process. Every test is `#[serial]`.

mod cancel;
mod clarify_inform_unlock;
mod fs_delegate;
mod lifecycle;
mod permission;
mod prompt;
mod prompt_idempotency;
mod prompt_provenance;
mod signin_stop;
mod trace;
mod trace_carrier;
mod workflow_timeout_reap;

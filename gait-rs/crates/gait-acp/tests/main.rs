//! One gait-acp test program instead of many: one link. Each module is a
//! former standalone `tests/*.rs` target, unmodified.
//!
//! The integration tests that change process state are in
//! `tests/process_env/`, the other gait-acp test program.

mod config_refusal;
mod error_kind;
mod fs_read_fails;
mod load;
mod mode;
mod role_dispatch_identity;
mod run_tool_hand;
mod skeleton;

//! One gait-acp test program instead of many: one link. Each module is a
//! former standalone `tests/*.rs` target, unmodified.
//!
//! The integration tests that cannot share this process keep their own
//! [[test]] target, listed in Cargo.toml with their reasons.

mod config_refusal;
mod error_kind;
mod fs_read_fails;
mod lifecycle;
mod load;
mod mode;
mod role_dispatch_identity;
mod run_tool_hand;
mod signin_stop;
mod skeleton;

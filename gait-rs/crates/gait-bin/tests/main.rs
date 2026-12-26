//! One gait-bin test program instead of many: one dependency compile and one
//! link. Each module is a former standalone `tests/*.rs` target, unmodified.
//!
//! The integration tests that cannot share this process keep their own
//! [[test]] target, listed in Cargo.toml with their reasons.

mod admin_ops;
mod auth_models;
mod bad_config;
mod closed_pipe;
mod code_mode_failures;
mod config;
mod config_command;
mod config_strict_hand;
mod detached_hand;
mod detached_run;
mod detached_shell_rule;
mod exit_codes;
mod failed_tool_hand;
mod gait_dir_floor;
mod gait_min_doc_smoke;
mod min_composition;
mod no_daemon_wire;
mod output_capture;
mod providers;
mod reply;
mod retired_event_kind;
mod run_lock;
mod run_tool_hand;
mod sessions_and_log;
mod signin_stop;
mod socket_deny_hand;
mod stop_run;
mod subagent_run;
mod supervise;
mod turn_fallback;
mod unlock;
mod workflow_abort;
mod workflow_gait_dir_order;
mod workspace;

#[cfg(target_os = "linux")]
mod write_executable {
    include!("../../../tests/common/write_executable.rs");
}

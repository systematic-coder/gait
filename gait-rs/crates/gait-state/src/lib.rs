//! gait-state — the persisted workspace state and deterministic operations over it
//! (git, session log, permissions, config resolution, registry, auth, processes, and
//! the proto event facade). No model turn ever runs here. See
//! docs/plans/2026-07-09-state-engine-split-design.md.

// Base-leaf re-exports so moved modules' `crate::config` / `crate::proto` /
// `crate::process` / `crate::types` / `crate::diagnostic` paths keep resolving
// with no edits (mirrors the re-exports gait-core historically provided).
pub use gait_proto::{envelope, gait, hash, wire, workflow_envelope};
pub use gait_sandbox::{process, sandbox};
pub use gait_types::{config, diagnostic, sandbox_grant, types};
// `auth.rs` / `models_meta.rs` reach `gait_provider::providers::lookup` via the
// extern crate path; re-export the provider surface too so any `crate::provider`
// / `crate::providers` reference inside moved modules keeps resolving.
pub use gait_provider::{anthropic, factory, openai, provider, providers, strict, transport};

pub mod agent_frontmatter;
pub mod auth;
pub mod auth_file;
pub mod auth_store;
#[cfg(test)]
mod auth_test_support;
pub mod command_runner;
pub mod config_hook;
pub mod gait_dir;
pub mod gait_home;
pub mod git;
pub mod hook_runner; // reclassified to state (only config_hook uses it; no turn dep)
pub mod inferences;
pub mod mcp;
pub mod models;
pub mod models_meta;
pub mod modes;
pub mod names;
pub mod permissions;
pub mod proto; // the facade: events, emitter (Recorder), error
pub mod registry;
pub mod session;
pub mod skills;
// input-subset / harness: add here ONLY if the isolation build proves
// gait-state needs them.

/// `eprintln!` that never panics. The std one panics when stderr is a pipe whose reader went away
/// (EPIPE: Rust ignores SIGPIPE), which ended a whole workflow run over a progress line. A line that
/// cannot be written is dropped.
#[macro_export]
macro_rules! err_line {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stderr(), $($arg)*);
    }};
}

/// `println!` that never panics: see [`err_line!`].
#[macro_export]
macro_rules! out_line {
    ($($arg:tt)*) => {{
        use ::std::io::Write as _;
        let _ = ::std::writeln!(::std::io::stdout(), $($arg)*);
    }};
}

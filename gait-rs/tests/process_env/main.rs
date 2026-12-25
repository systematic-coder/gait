//! The gait-core tests that set env vars the code only reads from the
//! environment; each module is a former standalone target.

#[path = "../common/mod.rs"]
mod common;

mod integration_workflow;
mod repl_live_render;
mod self_id_render;
mod spine_watchdog;

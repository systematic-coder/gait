pub mod harness;
pub mod scheduler;
pub mod tools;
// `run_turn` (and everything under it, sealed-brain or in-process) must never
// touch the terminal directly — see docs/architecture.md's "The Turn I/O
// Boundary": all output is proto events over the log/Nerve channel, consumed
// by an adapter (StdioSink/JsonSink/the REPL). Existing violations are
// individually `#[allow]`ed with a tracked-debt comment (see
// docs/superpowers/plans/2026-07-05-repl-stderr-race-fix.md); no new one may
// land without the same explicit acknowledgement.
#[deny(clippy::print_stderr)]
pub mod turn;
pub use gait_provider::{anthropic, factory, openai, provider, providers, strict, transport};
pub use gait_sandbox::{process, sandbox};
pub use gait_types::{config, diagnostic, sandbox_grant, types};
pub mod embed;
pub mod launch;
#[cfg(unix)]
mod supervise;

/// The telemetry settings gait's own processes export with. A command the model
/// starts gets them unless the config's `command_telemetry` is false.
pub(crate) const GAIT_TELEMETRY_ENV: [&str; 3] = [
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_RESOURCE_ATTRIBUTES",
];

/// For a command that inherits the whole environment (a config-defined tool):
/// whether this variable is taken out. Headers always are, per-signal ones
/// included.
pub(crate) fn is_kept_from_commands(key: &str, command_telemetry: bool) -> bool {
    let exporter = key.starts_with("OTEL_EXPORTER_OTLP_");
    if command_telemetry {
        exporter && key.ends_with("_HEADERS")
    } else {
        exporter || GAIT_TELEMETRY_ENV.contains(&key)
    }
}

/// The environment a command the model starts inherits.
pub(crate) fn env_passes_to_model_commands(key: &str, command_telemetry: bool) -> bool {
    env_passes_to_children(key) && (command_telemetry || !GAIT_TELEMETRY_ENV.contains(&key))
}

/// The environment a child gait process (a hand, the exit hook) inherits
/// (everything else is cleared). `TRACEPARENT` and `BAGGAGE` carry the trace;
/// [`GAIT_TELEMETRY_ENV`] lets the child export its spans.
/// `OTEL_EXPORTER_OTLP_HEADERS` is left out on purpose: it can carry auth
/// tokens.
pub(crate) fn env_passes_to_children(key: &str) -> bool {
    GAIT_TELEMETRY_ENV.contains(&key)
        || matches!(
            key,
            "PATH"
            | "HOME"
            | "USER"
            | "SHELL"
            | "TERM"
            | "LANG"
            | "LC_ALL"
            | "TMPDIR"
            | "TRACEPARENT"
            | "BAGGAGE"
            // per-call phase timing (debug aid): spine → hand
            | "GAIT_TOOL_TIMING"
        )
}
pub mod modes;
pub mod port;
// Printing that cannot panic on a closed pipe; defined in gait-state, which the crates below gait-core need too.
pub use gait_state::{err_line, out_line};
pub mod profile;
pub mod telemetry;

// State modules extracted into `gait-state`; re-exported here so every internal
// `crate::<state module>` path and every external `gait_core::<state module>`
// path keeps resolving unchanged (the strangler shimper task 6).
pub use gait_state::inferences;
pub use gait_state::{
    agent_frontmatter, auth, config_hook, gait_dir, git, hook_runner, models, models_meta,
    permissions, process_exit, proto, registry, session, skills,
};

// Shared CLI/REPL input machinery (item 12). The four submodules were
// moved from `gait-rs/src/{expand,shell_history,pty,text}.rs` into
// `gait-rs/src/input/` so both `gait "task"` and the REPL call one
// documented expansion pipeline (`crate::input::expand_input`). The
// `pub use` and `pub mod` re-exports at the bottom of this file keep
// the historical `crate::expand::*` / `crate::shell_history::*` /
// `crate::pty::*` / `crate::text::*` paths resolving unchanged for
// external consumers, so the move is zero-diff for them.
mod input;

// anthropic / transport are pub for integration tests (AnthropicProvider, TransportConfig)
pub(crate) mod mcp;
#[cfg(test)]
mod permissions_invariant_tests;
pub(crate) mod prompt;
pub use prompt::{install_self_identity, SelfIdentity};
pub mod send;
#[cfg(test)]
mod test_utils;
pub(crate) mod trace;
pub(crate) mod wasm_plugins;
pub use types::{
    AssistantContent, AssistantPart, ContentPart, ExecutionMode, ExecutionSignal, Hook, HookAction,
    HookContext, Message, MessageContent, OutputCaptureMode, OutputFilter, PermissionRequest,
    StepFinish, Tool, ToolCall, ToolDef, ToolPermission, ToolResult, ToolResultKind, Usage,
};

pub use crate::factory::load_provider;
pub use harness::{HarnessBackend, NativeHarnessBackend, NoopHarnessBackend, NotifyPayload};
pub use profile::{Profile, ResolvedProfile};
pub use proto::Recorder;
pub use scheduler::{Action, NativeScheduler, Scheduler, TurnEnded};
pub use session::Ingestor;
pub use session::{new_session_id, Session};
pub use tools::builtin_tools;

// Path-stable re-exports for the moved input modules (item 12). External
// consumers historically imported via `use crate::expand::...`,
// `use crate::shell_history::...`, `use crate::pty::...`, `use crate::text::...`.
// The `pub use` lines below keep the top-level convenience paths resolving;
// the `pub mod` re-export blocks right after keep the original module paths
// resolving too. The single documented expansion entry point both the CLI
// and the REPL call is `crate::input::expand_input`.
pub use input::expand::{expand_input, ExpandCtx};
pub use input::pty::{run_and_capture_pty_raw, CaptureResult};
pub use input::shell_history::{
    append as shell_history_append, recall as shell_history_recall, ShellEntry,
};
pub use input::text::split_into_blocks;

// Module-path re-exports so `crate::expand::...`, `crate::shell_history::...`,
// `crate::pty::...`, and `crate::text::...` still resolve for external
// consumers after the move into `input/` (item 12). These keep the move
// zero-diff: callers can continue using the old paths while new code calls
// `crate::input::expand_input` directly.
pub mod expand {
    pub use crate::input::expand::*;
}
pub mod shell_history {
    pub use crate::input::shell_history::*;
}
pub mod pty {
    pub use crate::input::pty::*;
}
pub mod text {
    pub use crate::input::text::*;
}

/// The built-in harness preamble, embedded from `prompts/gait-harness.md`.
/// Wrapped in the `<harness>` layer of the composed system prompt.
pub const GAIT_HARNESS_PROMPT: &str = include_str!("../prompts/gait-harness.md");

/// Git hash of the gait binary at compile time. Used for system prompt attribution.
pub const GAIT_BUILD_GIT_HASH: &str = env!("GAIT_BUILD_GIT_HASH");

// ── Role dispatch (gait-bin-only by convention) ───────────────────────────────

/// Returns true when `argv[0]` is the `__brain` role subcommand. Lets gait-cli
/// decide whether to construct the workflow runner without naming the role token.
pub fn is_brain_argv(argv: &[String]) -> bool {
    argv.first().map(|s| s.as_str()) == Some("__brain")
}

/// Returns true when `argv[0]` is a hidden role subcommand (`__brain` or `__run-tool`).
/// Pure function — testable without spawning a real provider.
pub fn is_role_argv(argv: &[String]) -> bool {
    matches!(
        argv.first().map(|s| s.as_str()),
        Some("__brain") | Some("__run-tool") | Some("__process-exit") | Some("__supervise")
    )
}

/// Returns true when `argv[0]` is the `run` role token — how a spine self-spawns
/// another `gait` process (`launch::RunLaunch::to_process_argv`, used by
/// `launch_child`/`spawn_wake`/`spawn_agent`) rather than calling `cmd_run`
/// in-process. `gait-bin`'s `Cli` has no `run` subcommand (task is a bare
/// positional), so an un-intercepted `run` token would bind to `task` as a
/// literal string instead of routing to `cmd_run`/`RunArgs`.
///
/// Pure function — testable without spawning a real process. This guards the
/// exact regression fixed alongside spec-00-footguns.md item 4: a prior
/// cli-redesign silently dropped this pre-check, so every self-spawned
/// `gait run ...` (subagents, wake, detached agents) crashed on a clap parse
/// error the moment it started.
pub fn is_run_argv(argv: &[String]) -> bool {
    argv.first().map(|s| s.as_str()) == Some("run")
}

/// Hidden entry point that runs the appropriate role for the given argv.
///
/// # Panics
/// Exits the process on unrecognised role argv (should not happen if `is_role_argv` gates).
#[doc(hidden)]
pub async fn __dispatch_role(argv: &[String]) {
    use clap::Parser as _;
    use turn::brain::{run_brain, BrainConfig};
    use turn::hand::{run_hand, HandConfig};

    match argv.first().map(|s| s.as_str()) {
        Some("__brain") => {
            // Resolve gait_dir and codebase from argv.
            fn extract(args: &[String], flag: &str) -> Option<std::path::PathBuf> {
                args.windows(2)
                    .find(|w| w[0] == flag)
                    .map(|w| std::path::PathBuf::from(&w[1]))
            }
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let gait_dir = crate::gait_dir::resolve(extract(argv, "--gait-dir"), &cwd)
                .unwrap_or_else(|error| {
                    crate::err_line!("[gait] {error}");
                    std::process::exit(1);
                });
            let codebase = extract(argv, "--codebase").unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            });

            // `BrainArgs` lives in `launch.rs` (hoisted out of this match arm
            // so `launch::BrainLaunch`'s round-trip test can call it).
            let args = crate::launch::BrainArgs::parse_from(&argv[1..]);
            if let Some(agent_id) = args.self_id.clone() {
                crate::prompt::install_self_identity(crate::prompt::SelfIdentity {
                    agent_id,
                    name: args.self_name.clone(),
                    reply_instructions: args.reply_instructions.clone(),
                });
            }
            if args.send_message {
                crate::send::install_offered();
            }
            let config = BrainConfig {
                session_id: args.session_id,
                auto: args.auto,
                allow: args.allow,
                deny: args.deny,
                max_iter: args.max_iter,
                sandbox_locked: args.sandbox_locked,
                no_sandbox: args.no_sandbox,
                sandbox: args.sandbox,
            };
            run_brain(config, gait_dir, codebase).await;
        }
        Some("__run-tool") => {
            #[derive(clap::Parser)]
            #[command(no_binary_name = true)]
            struct RunToolArgs {
                #[arg(long)]
                gait_dir: std::path::PathBuf,
                #[arg(long)]
                codebase: std::path::PathBuf,
                #[arg(long)]
                session: String,
                #[arg(long)]
                tool: String,
                #[arg(long)]
                output_spool: Option<std::path::PathBuf>,
                #[arg(long, default_value = "true")]
                seal: String,
                /// Set by the spine when the matched whitelist entry carries
                /// the `sockets` grant: the hand drops its connect deny for
                /// this call only. Missing = false.
                #[arg(long, default_value = "false")]
                unix_connect: String,
                /// The command of a detached shell call: the hand answers, then
                /// becomes the command with its output on this new file.
                #[arg(long)]
                detached_log: Option<std::path::PathBuf>,
                /// Passed by the spine on Linux (`Containment::configure_enrolled`)
                /// so this hand joins the brain's cascade group before it runs.
                #[arg(long = "cascade-group", hide = true)]
                cascade_group: Option<String>,
            }
            let a = RunToolArgs::parse_from(&argv[1..]);
            if let Some(group) = a.cascade_group.as_deref() {
                // A miss is harmless (the spine still reaps this hand); the note
                // reaches the spine's stderr capture only if the hand later dies.
                if crate::process::join_cascade_group(group).is_err() {
                    let _ = std::io::Write::write_fmt(
                        &mut std::io::stderr(),
                        format_args!("[gait] __run-tool: could not join the cascade group\n"),
                    );
                }
            }
            let config = HandConfig {
                gait_dir: a.gait_dir,
                codebase: a.codebase,
                session: a.session,
                tool: a.tool,
                output_spool: a.output_spool,
                seal: a.seal != "false",
                unix_connect: a.unix_connect != "false",
                detached_log: a.detached_log,
            };
            run_hand(config).await;
        }
        Some("__supervise") => {
            #[cfg(unix)]
            {
                let args = crate::launch::SuperviseArgs::parse_from(&argv[1..]);
                crate::trace::exit(supervise::run_supervisor(&args));
            }
            #[cfg(not(unix))]
            {
                crate::err_line!("[gait] a detached command needs a unix system");
                std::process::exit(1);
            }
        }
        Some("__process-exit") => {
            use crate::process_exit::{cmd_process_exit, ProcessExitArgs};
            let a = ProcessExitArgs::parse_from(&argv[1..]);
            match cmd_process_exit(a) {
                Ok(Some(req)) => crate::launch::spawn_wake(&req),
                Ok(None) => {}
                Err(e) => {
                    crate::err_line!("[gait] __process-exit: {e:#}");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            crate::err_line!(
                "[gait] __dispatch_role: unrecognised argv[0]: {:?}",
                argv.first()
            );
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod role_dispatch_tests {
    use super::*;

    #[test]
    fn dispatch_role_recognizes_hidden_subcommands() {
        assert!(is_role_argv(&["__brain".into()]));
        assert!(is_role_argv(&["__run-tool".into()])); // the hand subcommand
        assert!(is_role_argv(&["__supervise".into()]));
        assert!(!is_role_argv(&["run".into()]));
    }

    /// Regression test for the cli-redesign bug fixed alongside
    /// spec-00-footguns.md item 4: `gait-bin`'s `main()` must intercept the
    /// `run` role token *before* `Cli::parse()`, or a self-spawned
    /// `gait run --auto --session <id> ...` (from `launch_child`/
    /// `spawn_wake`/`spawn_agent`) binds `"run"` to the bare-positional
    /// `task` field and fails to parse the flags that follow.
    #[test]
    fn is_run_argv_recognizes_the_run_role_token_and_only_that() {
        assert!(is_run_argv(&["run".into()]));
        assert!(is_run_argv(&[
            "run".into(),
            "--auto".into(),
            "--session".into(),
            "s1".into()
        ]));
        assert!(!is_run_argv(&[])); // empty argv must not panic or match
        assert!(!is_run_argv(&["__brain".into()]));
        assert!(!is_run_argv(&["__run-tool".into()])); // must not collide with the hand role
        assert!(!is_run_argv(&["explain this code".into()])); // a real task string
        assert!(!is_run_argv(&["running low on time".into()])); // starts with "run" as a substring, not equal
    }
}

//! Typed self-invocation argv builders (spec-00-footguns.md item 4).
//!
//! The `gait` binary launches itself in several places, each of which used to
//! hand-assemble a `Vec<String>` of `gait …` flags. Any one of those sites
//! could drift from what the corresponding parser actually reads and the
//! mismatch would only surface at *runtime*, inside a spawned (often sealed)
//! child process. This module centralizes argv construction into one typed
//! builder per role, with a `to_argv()` that a round-trip test (`build →
//! to_argv → parse → assert-equal`) can check against the real parser — so a
//! renamed/added flag becomes a compile or test failure instead.
//!
//! Two parsers live outside this crate (`RunArgs` in `gait-cli`, since
//! gait-core cannot depend on gait-cli — see [`crate::is_role_argv`]'s doc
//! comment for the same DAG rule). [`RunLaunch`] is therefore verified by a
//! round-trip test in `gait-cli` (`crates/gait-cli/src/cli/run.rs`), not
//! here; [`BrainLaunch`] round-trips against a parser that *does* live in
//! gait-core ([`BrainArgs`] below), so those tests live in this file.
//!
//! Note: [`BrainLaunch`] here is distinct from [`crate::embed::BrainLaunch`],
//! which is a higher-level "what the driver needs to spawn a turn" struct
//! that eventually calls [`BrainLaunch::to_argv`] (via `brain_argv()` in
//! `turn/spine.rs`) to get the wire argv. Neither module glob-imports the
//! other, so the shared name does not collide in practice.

use std::path::PathBuf;

/// The environment variable a child `gait` or hand reads its parent trace from
/// (the same name `concord_telemetry::propagation::TRACEPARENT_ENV` carries).
#[cfg(any(feature = "telemetry", test))]
pub(crate) const TRACEPARENT_ENV: &str = "TRACEPARENT";
/// The W3C baggage variable: the domain ids (action, delivery, turn...) that
/// ride beside the trace.
#[cfg(any(feature = "telemetry", test))]
pub(crate) const BAGGAGE_ENV: &str = "BAGGAGE";

#[cfg(any(feature = "telemetry", test))]
pub(crate) fn with_trace_env_from(
    cmd: &mut std::process::Command,
    traceparent: Option<String>,
    baggage: Option<String>,
) {
    // TRACEPARENT is only forwarded when present. BAGGAGE is forwarded when
    // present *and removed* when absent: a child inherits this process's
    // environment, so without the removal a child started while the carrier
    // carries no baggage would keep whatever stale BAGGAGE the gait process
    // itself was started with.
    if let Some(tp) = traceparent {
        cmd.env(TRACEPARENT_ENV, tp);
    }
    match baggage {
        Some(bag) => {
            cmd.env(BAGGAGE_ENV, bag);
        }
        None => {
            cmd.env_remove(BAGGAGE_ENV);
        }
    }
}

pub(crate) fn with_trace_env(cmd: &mut std::process::Command) {
    #[cfg(feature = "telemetry")]
    {
        let carrier = concord_telemetry::carrier::capture();
        with_trace_env_from(cmd, carrier.traceparent, carrier.baggage);
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = cmd;
}

// ── RunLaunch (sites 1, 3, 4, 5 — `RunArgs` in gait-cli) ────────────────────

/// Flags for `gait run` / the bare-positional `gait "task"` entry, parsed by
/// `RunArgs` (`crates/gait-cli/src/cli/run.rs`).
///
/// `to_argv()` produces exactly the flags `RunArgs::parse_from` expects
/// (`#[command(no_binary_name = true)]` — no leading `"run"` token). Site 1
/// (`gait-bin/src/main.rs`, the bare-positional path) calls `cmd_run`
/// in-process with `to_argv()` directly. Sites 3/4/5 spawn a brand-new `gait`
/// process, so they need the `"run"` role token that `main.rs` strips before
/// forwarding to `cmd_run` — use [`RunLaunch::to_process_argv`] for that.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunLaunch {
    pub session: Option<String>,
    pub task: Option<String>,
    pub auto: bool,
    /// A wake: run on the model the session ran on (`--wake`), not the default.
    pub wake: bool,
    pub inference: Option<String>,
    pub agent_name: Option<String>,
    pub result_schema_path: Option<String>,
    pub result_schema_json: Option<String>,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    pub unlock: Vec<String>,
    pub max_iter: Option<usize>,
    pub sandbox: bool,
    pub no_sandbox: bool,
    pub sandbox_locked: bool,
    pub cascade_group: Option<String>,
    pub gait_dir: Option<PathBuf>,
    pub codebase: Option<PathBuf>,
    /// Override for the in-tree safety guard (design §7 / Task 5), sourced from
    /// `--allow-intree`. Never sourced from config — see `embed::BrainLaunch::allow_intree`.
    pub allow_intree: bool,
}

impl RunLaunch {
    /// Flags only — what `RunArgs::parse_from` expects. Order is irrelevant
    /// to clap (named flags, not positionals) so this does not attempt to
    /// match any one call site's historical ordering.
    pub fn to_argv(&self) -> Vec<String> {
        let mut a = Vec::new();
        if let Some(t) = &self.task {
            a.extend(["--task".to_string(), t.clone()]);
        }
        if let Some(s) = &self.session {
            a.extend(["--session".to_string(), s.clone()]);
        }
        if self.auto {
            a.push("--auto".to_string());
        }
        if self.wake {
            a.push("--wake".to_string());
        }
        if let Some(inference) = &self.inference {
            a.extend(["--inference".to_string(), inference.clone()]);
        }
        if let Some(ag) = &self.agent_name {
            a.extend(["--agent".to_string(), ag.clone()]);
        }
        for p in &self.allow {
            a.extend(["--allow".to_string(), p.clone()]);
        }
        for p in &self.deny {
            a.extend(["--deny".to_string(), p.clone()]);
        }
        for p in &self.unlock {
            a.extend(["--unlock".to_string(), p.clone()]);
        }
        if let Some(n) = self.max_iter {
            a.extend(["--max-iter".to_string(), n.to_string()]);
        }
        if let Some(rs) = &self.result_schema_path {
            a.extend(["--result-schema".to_string(), rs.clone()]);
        }
        if let Some(rs) = &self.result_schema_json {
            a.extend(["--result-schema-json".to_string(), rs.clone()]);
        }
        if self.sandbox {
            a.push("--sandbox".to_string());
        }
        if self.no_sandbox {
            a.push("--no-sandbox".to_string());
        }
        if self.sandbox_locked {
            a.push("--sandbox-locked".to_string());
        }
        if let Some(cg) = &self.cascade_group {
            a.extend(["--cascade-group".to_string(), cg.clone()]);
        }
        if let Some(g) = &self.gait_dir {
            a.extend(["--gait-dir".to_string(), g.to_string_lossy().into_owned()]);
        }
        if let Some(c) = &self.codebase {
            a.extend(["--codebase".to_string(), c.to_string_lossy().into_owned()]);
        }
        if self.allow_intree {
            a.push("--allow-intree".to_string());
        }
        a
    }

    /// argv for spawning a brand-new `gait` process: `["run", ...to_argv()]`.
    /// `main.rs` strips the `"run"` role token and hands the rest to
    /// `cmd_run`/`RunArgs::parse_from`.
    pub fn to_process_argv(&self) -> Vec<String> {
        let mut a = vec!["run".to_string()];
        a.extend(self.to_argv());
        a
    }
}

// ── WakeLaunch (site 4 — `session/completion.rs::spawn_wake`) ──────────────

/// Thin convenience over [`RunLaunch`] for `spawn_wake`'s
/// `gait run --auto --session <parent> --gait-dir <dir>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeLaunch {
    pub gait_dir: PathBuf,
    pub parent_session: String,
    pub allow_intree: bool,
}

impl WakeLaunch {
    fn as_run_launch(&self) -> RunLaunch {
        RunLaunch {
            session: Some(self.parent_session.clone()),
            auto: true,
            wake: true,
            gait_dir: Some(self.gait_dir.clone()),
            allow_intree: self.allow_intree,
            ..Default::default()
        }
    }

    pub fn to_argv(&self) -> Vec<String> {
        self.as_run_launch().to_argv()
    }

    pub fn to_process_argv(&self) -> Vec<String> {
        self.as_run_launch().to_process_argv()
    }
}

/// Spawn a fresh `gait run --auto` for `req.parent_session`. Best-effort:
/// a spawn failure is logged as a diagnostic warn — a missed wake must never
/// silently disappear.
///
/// This is the engine side of the `spawn_wake` split: `session::completion`
/// returns a pure-data [`WakeRequest`][crate::session::completion::WakeRequest]
/// (state), and the engine builds the [`WakeLaunch`] + spawns here, so
/// `session/` never names the engine `launch` module.
pub fn spawn_wake(req: &crate::session::completion::WakeRequest, allow_intree: bool) {
    let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("gait"));
    spawn_wake_with(&exe, req, allow_intree);
}

/// [`spawn_wake`] running the gait binary at `exe`. Returns whether a wake was
/// started: a session that records no model is not woken.
pub fn spawn_wake_with(
    exe: &std::path::Path,
    req: &crate::session::completion::WakeRequest,
    allow_intree: bool,
) -> bool {
    // A turn takes its codebase from its cwd, and ours may be anywhere.
    let gait_dir = std::path::absolute(&req.gait_dir).unwrap_or_else(|_| req.gait_dir.clone());
    // A workflow step's session is never woken. One that cannot be told apart
    // from one is not woken either: an unreadable run log silences every wake.
    match crate::workflow_runs::belongs_to_a_step(&gait_dir, &req.parent_session) {
        Ok(false) => {}
        Ok(true) => {
            crate::err_line!(
                "[gait] not waking session {}: it belongs to a workflow step",
                req.parent_session
            );
            return false;
        }
        Err(e) => {
            crate::err_line!(
                "[gait] not waking session {}: cannot tell whether it belongs to a workflow step: {e}",
                req.parent_session
            );
            #[cfg(feature = "telemetry")]
            {
                let crate::workflow_runs::StepUnknown::Unreadable { path, .. } = &e;
                let path = path.clone();
                let e = coded_error::into_anyhow(e);
                concord_telemetry::error_anyhow!(
                    &e,
                    source = "gait.wake",
                    gait_session_id = %req.parent_session,
                    path = %path.display()
                );
            }
            return false;
        }
    }
    let recorded = crate::session::ingestor::Ingestor::from_session(&gait_dir, &req.parent_session)
        .events()
        .ok()
        .and_then(|events| crate::session::retrace::session_inference(&events));
    if recorded.is_none() {
        crate::err_line!(
            "[gait] not waking session {}: it records no model",
            req.parent_session
        );
        return false;
    }
    let codebase = crate::session::session_meta::read_session_meta(&gait_dir, &req.parent_session)
        .ok()
        .and_then(|meta| meta.codebase_path)
        .filter(|path| std::path::Path::new(path).is_dir());
    let argv = WakeLaunch {
        gait_dir,
        parent_session: req.parent_session.clone(),
        allow_intree,
    }
    .to_process_argv();
    let mut cmd = std::process::Command::new(exe);
    with_trace_env(&mut cmd);
    cmd.args(&argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(codebase) = codebase {
        cmd.current_dir(codebase);
    }
    if let Err(e) = cmd.spawn() {
        // Diagnostic warn: a failed wake is invisible to the parent, so we
        // surface it via the diagnostic module + stderr. The next process
        // exit will retry, and the processes.jsonl registry is the durable
        // fallback until then.
        let rec = crate::diagnostic::DiagRecord::terminal(
            &req.parent_session,
            crate::diagnostic::Phase::Unknown,
            &format!("notify_parent wake spawn failed: {e}"),
        );
        crate::err_line!("[gait] {}", rec.to_json_line());
        return false;
    }
    true
}

// ── SuperviseLaunch (the supervisor of a detached command) ─────────────────

/// Argv of `gait __supervise`. The command itself is in the run's directory,
/// which `session` and `id` name; see
/// [`crate::session::supervise_dir::SuperviseRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuperviseLaunch {
    pub gait_dir: PathBuf,
    pub codebase: PathBuf,
    pub session: String,
    pub id: String,
    pub allow_intree: bool,
}

impl SuperviseLaunch {
    /// `["__supervise", ...]`, paths as they are.
    pub fn to_process_argv(&self) -> Vec<std::ffi::OsString> {
        let mut argv: Vec<std::ffi::OsString> = vec![
            "__supervise".into(),
            "--gait-dir".into(),
            self.gait_dir.clone().into(),
            "--codebase".into(),
            self.codebase.clone().into(),
            "--session".into(),
            self.session.clone().into(),
            "--id".into(),
            self.id.clone().into(),
        ];
        if self.allow_intree {
            argv.push("--allow-intree".into());
        }
        argv
    }
}

/// Parse side for `__supervise` argv (`argv[1..]`).
#[derive(clap::Parser, Debug, PartialEq, Eq)]
#[command(no_binary_name = true)]
pub struct SuperviseArgs {
    #[arg(long)]
    pub gait_dir: PathBuf,
    #[arg(long)]
    pub codebase: PathBuf,
    #[arg(long)]
    pub session: String,
    #[arg(long)]
    pub id: String,
    #[arg(long)]
    pub allow_intree: bool,
}

// ── BrainLaunch (sites 2, 3 — the local `BrainArgs` clap struct below) ──────

/// Build the argv passed to `gait __brain` — the single source of truth for
/// the brain's command line. The `"__brain"` role token itself is prepended
/// by the caller's spawn (`relay_brain_turn` in `turn/spine.rs`); no consumer
/// constructs any of this by hand.
///
/// Only flags the brain actually reads from argv are emitted: `--gait-dir`,
/// `--codebase`, `--session`, `--auto`, `--max-iter`, `--allow`, `--deny`,
/// and the sandbox flag. The profile (model/agent/result-schema) reaches the
/// brain via the `BrainInit` frame, not argv — see `brain_argv`'s original
/// doc comment in `turn/spine.rs`, preserved there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrainLaunch {
    pub gait_dir: PathBuf,
    pub codebase: PathBuf,
    pub session_id: String,
    pub auto: bool,
    pub max_iter: Option<usize>,
    pub sandbox_on: bool,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

impl BrainLaunch {
    /// Order matches the pre-refactor `brain_argv()` exactly: `--gait-dir`,
    /// `--codebase`, `--session` come first (a caller-side test asserts on
    /// `argv[0]`/`argv[1]` positionally), then `--auto`, `--max-iter`,
    /// `--allow`*, `--deny`*, and finally the sandbox flag.
    pub fn to_argv(&self) -> Vec<String> {
        let mut a = vec![
            "--gait-dir".to_string(),
            self.gait_dir.to_string_lossy().into_owned(),
            "--codebase".to_string(),
            self.codebase.to_string_lossy().into_owned(),
            "--session".to_string(),
            self.session_id.clone(),
        ];
        if self.auto {
            a.push("--auto".to_string());
        }
        if let Some(n) = self.max_iter {
            a.push("--max-iter".to_string());
            a.push(n.to_string());
        }
        for p in &self.allow {
            a.push("--allow".to_string());
            a.push(p.clone());
        }
        for p in &self.deny {
            a.push("--deny".to_string());
            a.push(p.clone());
        }
        // Sealed spine ⇒ sealed brain (and vice versa); the brain never
        // escapes a sandboxed parent and is never sandboxed under an
        // unsandboxed parent.
        a.push(
            if self.sandbox_on {
                "--sandbox-locked"
            } else {
                "--no-sandbox"
            }
            .to_string(),
        );
        a
    }
}

/// Parse side for `__brain` argv (`argv[1..]` when `argv[0] == "__brain"`).
/// Hoisted out of `__dispatch_role`'s match arm (was a function-local struct)
/// so [`BrainLaunch`]'s round-trip test can call it directly; behavior is
/// unchanged — same fields, same flags, still `no_binary_name = true`.
#[derive(clap::Parser, Debug, PartialEq, Eq)]
#[command(no_binary_name = true)]
pub struct BrainArgs {
    #[arg(long = "session")]
    pub session_id: Option<String>,
    #[arg(long)]
    pub auto: bool,
    #[arg(long = "model")]
    pub model_override: Option<String>,
    #[arg(long = "agent")]
    pub agent_name: Option<String>,
    #[arg(long, action = clap::ArgAction::Append)]
    pub allow: Vec<String>,
    #[arg(long, action = clap::ArgAction::Append)]
    pub deny: Vec<String>,
    #[arg(long)]
    pub max_iter: Option<usize>,
    #[arg(long)]
    pub sandbox: bool,
    #[arg(long = "no-sandbox")]
    pub no_sandbox: bool,
    #[arg(long = "sandbox-locked", hide = true)]
    pub sandbox_locked: bool,
    #[arg(long, hide = true)]
    pub gait_dir: Option<PathBuf>,
    #[arg(long, hide = true)]
    pub codebase: Option<PathBuf>,
    #[arg(long, hide = true)]
    pub task: Option<String>,
    #[arg(long = "result-schema", hide = true)]
    pub result_schema_path: Option<String>,
    #[arg(long = "cascade-group", hide = true)]
    pub cascade_group: Option<String>,
    /// The agent's own principal, for the self-identity block (public).
    #[arg(long = "self-id", hide = true)]
    pub self_id: Option<String>,
    #[arg(long = "self-name", hide = true, allow_hyphen_values = true)]
    pub self_name: Option<String>,
    #[arg(long = "reply-instructions", hide = true, allow_hyphen_values = true)]
    pub reply_instructions: Option<String>,
    /// The spine has a send command configured: offer `send_message`.
    #[arg(long = "send-message", hide = true)]
    pub send_message: bool,
}

// ── Round-trip tests ─────────────────────────────────────────────────────
//
// The safety-critical part: for each role, `build → to_argv → parse via the
// real parser → assert fields equal`. This is what converts a future flag
// rename from a runtime failure in a spawned (often sealed) role into a
// compile or test failure. `RunLaunch`'s round-trip lives in
// `crates/gait-cli/src/cli/run.rs` — `RunArgs` is defined there and
// gait-core cannot depend on gait-cli.

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    #[test]
    fn supervise_argv_round_trips() {
        use clap::Parser as _;
        let launch = SuperviseLaunch {
            gait_dir: PathBuf::from("/a b:c/gd"),
            codebase: PathBuf::from("/code dir"),
            session: "s1".into(),
            id: "r1".into(),
            allow_intree: true,
        };
        let argv = launch.to_process_argv();
        assert_eq!(argv[0], "__supervise");
        assert_eq!(
            SuperviseArgs::parse_from(&argv[1..]),
            SuperviseArgs {
                gait_dir: launch.gait_dir,
                codebase: launch.codebase,
                session: launch.session,
                id: launch.id,
                allow_intree: launch.allow_intree,
            }
        );
    }

    #[test]
    fn with_trace_env_adds_nothing_without_a_trace() {
        let mut cmd = std::process::Command::new("gait");
        with_trace_env_from(&mut cmd, None, None);
        assert!(cmd.get_envs().all(|(key, _)| key != "TRACEPARENT"));
        let baggage = cmd
            .get_envs()
            .find(|(key, _)| *key == "BAGGAGE")
            .and_then(|(_, value)| value);
        assert_eq!(
            baggage, None,
            "an inherited BAGGAGE must be removed when the carrier has none"
        );
    }

    #[test]
    fn with_trace_env_removes_inherited_baggage_when_the_carrier_has_none() {
        let mut cmd = std::process::Command::new("gait");
        cmd.env("BAGGAGE", "action_id=OLD");
        with_trace_env_from(&mut cmd, None, None);
        let baggage = cmd
            .get_envs()
            .find(|(key, _)| *key == "BAGGAGE")
            .and_then(|(_, value)| value);
        assert_eq!(baggage, None, "stale inherited BAGGAGE must be removed");

        let mut cmd = std::process::Command::new("gait");
        cmd.env("BAGGAGE", "action_id=OLD");
        with_trace_env_from(&mut cmd, None, Some("action_id=NEW".to_string()));
        let baggage = cmd
            .get_envs()
            .find(|(key, _)| *key == "BAGGAGE")
            .and_then(|(_, value)| value)
            .and_then(|value| value.to_str());
        assert_eq!(
            baggage,
            Some("action_id=NEW"),
            "a carrier baggage must replace the inherited one"
        );
    }

    #[test]
    fn with_trace_env_sets_traceparent_when_present() {
        let value = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let mut cmd = std::process::Command::new("gait");
        with_trace_env_from(
            &mut cmd,
            Some(value.to_string()),
            Some("action_id=A1".to_string()),
        );
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == "TRACEPARENT")
                .and_then(|(_, value)| value)
                .and_then(|value| value.to_str()),
            Some(value)
        );
        assert_eq!(
            cmd.get_envs()
                .find(|(key, _)| *key == "BAGGAGE")
                .and_then(|(_, value)| value)
                .and_then(|value| value.to_str()),
            Some("action_id=A1")
        );
    }

    #[cfg(feature = "telemetry")]
    #[test]
    #[serial_test::serial]
    fn with_trace_env_inside_a_parented_span_sends_that_trace() {
        let _capture = concord_telemetry::testing::capture();
        let span = tracing::info_span!("launch.trace_probe");
        concord_telemetry::propagation::set_parent(&span, |key| {
            (key == "traceparent")
                .then(|| "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_string())
        });
        let mut cmd = std::process::Command::new("gait");
        span.in_scope(|| with_trace_env(&mut cmd));
        let value = cmd
            .get_envs()
            .find(|(key, _)| *key == "TRACEPARENT")
            .and_then(|(_, value)| value)
            .and_then(|value| value.to_str())
            .expect("TRACEPARENT is set");
        assert!(value.starts_with("00-0af7651916cd43dd8448eb211c80319c-"));
    }

    #[cfg(feature = "telemetry")]
    #[test]
    #[serial_test::serial]
    fn with_trace_env_sends_the_current_turns_baggage_not_a_stale_one() {
        let _capture = concord_telemetry::testing::capture();

        let turn1 = tracing::info_span!("launch.trace_probe.turn1");
        concord_telemetry::propagation::set_parent(&turn1, |key| match key {
            "traceparent" => {
                Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".to_string())
            }
            "baggage" => Some("action_id=A1,turn_id=T1".to_string()),
            _ => None,
        });

        let turn2 = tracing::info_span!("launch.trace_probe.turn2");
        concord_telemetry::propagation::set_parent(&turn2, |key| match key {
            "traceparent" => {
                Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_string())
            }
            "baggage" => Some("action_id=A2,turn_id=T2".to_string()),
            _ => None,
        });

        let baggage_of = |cmd: &std::process::Command| {
            cmd.get_envs()
                .find(|(key, _)| *key == "BAGGAGE")
                .and_then(|(_, value)| value)
                .and_then(|value| value.to_str())
                .expect("BAGGAGE is set")
                .to_string()
        };

        let mut cmd1 = std::process::Command::new("gait");
        cmd1.env("BAGGAGE", "action_id=STALE");
        turn1.in_scope(|| with_trace_env(&mut cmd1));
        let baggage1 = baggage_of(&cmd1);
        assert!(
            baggage1.contains("action_id=A1") && baggage1.contains("turn_id=T1"),
            "turn 1 baggage must be sent, got: {baggage1}"
        );
        assert!(
            !baggage1.contains("STALE"),
            "stale baggage must be replaced, got: {baggage1}"
        );

        let mut cmd2 = std::process::Command::new("gait");
        cmd2.env("BAGGAGE", "action_id=STALE");
        turn2.in_scope(|| with_trace_env(&mut cmd2));
        let baggage2 = baggage_of(&cmd2);
        assert!(
            baggage2.contains("action_id=A2") && baggage2.contains("turn_id=T2"),
            "turn 2 baggage must be sent, got: {baggage2}"
        );
        assert!(
            !baggage2.contains("A1") && !baggage2.contains("T1") && !baggage2.contains("STALE"),
            "stale or previous-turn baggage must not leak, got: {baggage2}"
        );
    }

    #[test]
    fn traceparent_is_the_only_new_env_var_passed() {
        assert!(crate::env_passes_to_children("TRACEPARENT"));
        assert!(crate::env_passes_to_children("BAGGAGE"));
        assert!(crate::env_passes_to_children("OTEL_EXPORTER_OTLP_ENDPOINT"));
        assert!(crate::env_passes_to_children("OTEL_EXPORTER_OTLP_PROTOCOL"));
        assert!(crate::env_passes_to_children("OTEL_RESOURCE_ATTRIBUTES"));
        assert!(!crate::env_passes_to_children("OTEL_EXPORTER_OTLP_HEADERS"));
        assert!(!crate::env_passes_to_children(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS"
        ));
        assert!(!crate::env_passes_to_children("AWS_SECRET_ACCESS_KEY"));
        assert!(!crate::env_passes_to_children("GAIT_IDENTITY_DIR"));
        assert!(!crate::env_passes_to_children("OPENAI_API_KEY"));
    }

    #[test]
    fn brain_args_accept_hyphen_leading_name_and_instructions() {
        let argv: Vec<String> = [
            "--self-name",
            "-Ada",
            "--reply-instructions",
            "- reply via send_message",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = BrainArgs::try_parse_from(&argv).unwrap();
        assert_eq!(parsed.self_name.as_deref(), Some("-Ada"));
        assert_eq!(
            parsed.reply_instructions.as_deref(),
            Some("- reply via send_message")
        );
    }

    #[test]
    fn brain_launch_round_trips_through_brain_args() {
        let launch = BrainLaunch {
            gait_dir: PathBuf::from("/g"),
            codebase: PathBuf::from("/c"),
            session_id: "s123".to_string(),
            auto: true,
            max_iter: Some(7),
            sandbox_on: true,
            allow: vec!["Bash".to_string()],
            deny: vec!["Net".to_string()],
        };
        let argv = launch.to_argv();
        // The role token is added by the spawn, never by the builder.
        assert!(!argv.iter().any(|a| a == "__brain"));

        let parsed = BrainArgs::parse_from(&argv);
        assert_eq!(parsed.session_id.as_deref(), Some("s123"));
        assert!(parsed.auto);
        assert_eq!(parsed.max_iter, Some(7));
        assert_eq!(parsed.allow, vec!["Bash".to_string()]);
        assert_eq!(parsed.deny, vec!["Net".to_string()]);
        assert!(parsed.sandbox_locked);
        assert!(!parsed.no_sandbox);
        // model/agent/result-schema flow via BrainInit, NOT argv.
        assert_eq!(parsed.model_override, None);
        assert_eq!(parsed.agent_name, None);
    }

    #[test]
    fn brain_launch_unsandboxed_emits_no_sandbox() {
        let launch = BrainLaunch {
            gait_dir: PathBuf::from("/g"),
            codebase: PathBuf::from("/c"),
            session_id: "s".to_string(),
            auto: false,
            max_iter: None,
            sandbox_on: false,
            allow: vec![],
            deny: vec![],
        };
        let argv = launch.to_argv();
        assert!(argv.iter().any(|a| a == "--no-sandbox"));
        assert!(!argv.iter().any(|a| a == "--sandbox-locked"));
        assert!(!argv.iter().any(|a| a == "--auto"));
        assert!(!argv.iter().any(|a| a == "--max-iter"));

        let parsed = BrainArgs::parse_from(&argv);
        assert!(parsed.no_sandbox);
        assert!(!parsed.sandbox_locked);
        assert!(!parsed.auto);
        assert_eq!(parsed.max_iter, None);
    }

    #[test]
    fn brain_launch_argv_is_canonically_ordered() {
        // A caller-side test in turn/spine.rs asserts on argv[0]/argv[1]
        // positionally; pin that ordering here too so a reorder is caught
        // in both places.
        let launch = BrainLaunch {
            gait_dir: PathBuf::from("/g"),
            codebase: PathBuf::from("/c"),
            session_id: "s".to_string(),
            auto: false,
            max_iter: None,
            sandbox_on: false,
            allow: vec![],
            deny: vec![],
        };
        let argv = launch.to_argv();
        assert_eq!(argv[0], "--gait-dir");
        assert_eq!(argv[1], "/g");
    }

    #[test]
    fn a_session_with_no_recorded_model_is_not_woken() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        let req = crate::session::completion::WakeRequest {
            gait_dir: gait_dir.path().to_path_buf(),
            parent_session: "parent".to_string(),
        };
        let exe = std::path::Path::new("/bin/true");
        assert!(!spawn_wake_with(exe, &req, false));

        record_model(gait_dir.path(), "parent");
        assert!(spawn_wake_with(exe, &req, false));
    }

    #[test]
    fn a_wake_carries_allow_intree() {
        let launch = WakeLaunch {
            gait_dir: PathBuf::from("/g"),
            parent_session: "p".to_string(),
            allow_intree: true,
        };
        assert!(launch
            .to_process_argv()
            .contains(&"--allow-intree".to_string()));
        let plain = WakeLaunch {
            allow_intree: false,
            ..launch
        };
        assert!(!plain
            .to_process_argv()
            .contains(&"--allow-intree".to_string()));
    }

    /// Records a model for `session`, so that a wake would have one to run on.
    fn record_model(gait_dir: &std::path::Path, session: &str) {
        use crate::proto::gait::log::v1 as pb;
        let log = crate::session::live::log_path(gait_dir, session);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        crate::proto::wire::append(
            &log,
            crate::proto::wire::body(pb::payload::Kind::Agent(pb::Agent {
                inference: Some(pb::Inference {
                    name: "fake".to_string(),
                    model: "ollama/fake".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        )
        .unwrap();
    }

    #[test]
    fn a_step_session_or_an_unreadable_run_log_is_not_woken() {
        use crate::proto::gait::workflow::v1::{workflow_event::Kind, NodeStart};
        use crate::workflow_runs::{LOG_FILE, RUNS_DIR};
        let gait_dir = tempfile::TempDir::new().unwrap();
        let gait = gait_dir.path();
        let exe = std::path::Path::new("/bin/true");
        let wake = |session: &str| crate::session::completion::WakeRequest {
            gait_dir: gait.to_path_buf(),
            parent_session: session.to_string(),
        };
        for session in ["sstep", "sother", "parent"] {
            record_model(gait, session);
        }
        let run_a = gait.join(RUNS_DIR).join("run-a");
        std::fs::create_dir_all(&run_a).unwrap();
        let kind = Kind::NodeStart(NodeStart {
            node_id: "t".into(),
            node_type: "turn".into(),
            attempt: 1,
            session_id: "sstep".into(),
        });
        let ev = crate::proto::workflow_envelope::mint(1, kind, None);
        std::fs::write(
            run_a.join(LOG_FILE),
            format!("{}\n", serde_json::to_string(&ev).unwrap()),
        )
        .unwrap();
        assert!(
            !spawn_wake_with(exe, &wake("sstep"), false),
            "a step's session"
        );
        assert!(
            spawn_wake_with(exe, &wake("parent"), false),
            "an ordinary session"
        );

        #[cfg(feature = "telemetry")]
        let capture = concord_telemetry::testing::capture_exclusive();
        let run_b = gait.join(RUNS_DIR).join("run-b");
        std::fs::create_dir_all(&run_b).unwrap();
        std::fs::write(run_b.join(LOG_FILE), "{}\nnot json\n{}\n").unwrap();
        assert!(
            !spawn_wake_with(exe, &wake("sother"), false),
            "an unreadable run log"
        );

        #[cfg(feature = "telemetry")]
        {
            let errors = capture.errors_where(|record| record.code == "gait.wake.step_unknown");
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert_eq!(errors[0].level, "ERROR");
            let path = run_b.join(LOG_FILE).display().to_string();
            let named = format!("{:?}", errors[0].fields.get("path"));
            assert!(named.contains(&path), "{named}");
        }
    }
}

//! Embedding API — drive gait in-process by implementing the I/O ports
//! (`TurnSource`/`TurnSink`/`TurnDriver`) and calling [`run_loop`]. The CLI and
//! REPL are themselves embedders built on this surface. Output is pbjson (the
//! protobuf→JSON gait uses everywhere) via [`JsonSink`], so an FFI-style consumer
//! (Serverpod/Flutter) parses it with a model generated from the same `.proto`.
//! (Phase 5 — the in-process boundary the whole turn-I/O track was shaped for.)
//!
//! The unified run-loop runs one `run_turn` per `TurnSource` yield and routes its
//! live stream through a `TurnSink`.

// One-`use` embedding facade: re-export the port surface so a consumer needs only
// `use gait_ai::embed::*`.
pub use crate::config::{load_config, GaitConfig};
pub use crate::git::Repos;
pub use crate::port::input::{InputEnvelope, TurnSource, TurnStart};
pub use crate::port::output::{CliSink, Diag, RecordingSink, SinkFrame, TurnSink};
pub use crate::profile::ResolvedProfile;
pub use crate::proto::gait::log::v1::{RunResult, StreamItem};
pub use crate::session::Session;
pub use crate::turn::spine::{strip_task_from_args, TurnMode};
pub use crate::turn::{TurnInput, TurnResult};
pub use crate::Recorder;
pub use cascade::CascadeKillHandle;

use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

/// Per-turn config the loop can't infer — sourced from `config`/CLI flags/node,
/// NOT from `caps`. `auto` gates permissions in `run_turn`, so it must be honored
/// (never forced true).
pub struct LoopConfig {
    pub auto: bool,
    pub max_iter: Option<usize>,
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    pub preview_policy: crate::config::PreviewPolicy,
    pub sandbox_on: bool,
    pub sandbox_cfg: crate::config::SandboxConfig,
    pub relay: Option<crate::turn::nerve::NerveWriter>,
    pub initial_git: Option<crate::turn::GitSnapshot>,
    pub processes: Vec<(String, i32, bool, String)>,
}
/// Embedder-supplied bridge to an editor's live buffers (ACP `fs/read_text_file`
/// / `fs/write_text_file`). Injected via [`BrainLaunch::fs_delegate`]; `None`
/// (CLI/REPL default) means "no delegation — tools use real disk".
///
/// Defined here (the embed surface), NOT in `turn::spine`, so embedders never
/// name the sealed mechanism (`no_spine_in_repl` boundary).
// the must_use comes from the async_trait expansion
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait FsDelegate: Send + Sync {
    /// Live buffer for `path`. `Ok(None)` = no buffer/file (a new file) — benign,
    /// never fails the tool. `Err` = transport/editor failure — fails the tool.
    async fn read_text_file(&self, path: &std::path::Path) -> anyhow::Result<Option<String>>;
    /// Apply `content` to `path`'s buffer (create if absent) and persist. Returns
    /// only after the editor saved to disk (keeps gait's checkpoint correct).
    async fn write_text_file(&self, path: &std::path::Path, content: &str) -> anyhow::Result<()>;
}

/// All driver-supplied args that `relay_brain_turn` needs for one brain spawn.
/// Returned by `TurnDriver::brain_launch()`; consumed by `run_loop`.
///
/// Fields match `relay_brain_turn`'s real signature (spine.rs:123); `gait_dir`,
/// `session_id`, `sink`, and `signal_slot` come from `run_loop`'s own params.
/// The easy one to forget: `codebase` (PathBuf, not just cli args).
pub struct BrainLaunch {
    /// Absolute path to the codebase root (required by relay_brain_turn).
    pub codebase: std::path::PathBuf,
    /// Absolute path to the gait binary (current_exe or resolved path).
    pub gait_bin: std::path::PathBuf,
    /// Sandbox configuration to apply to the brain process.
    pub sandbox_cfg: crate::config::SandboxConfig,
    /// Whether the sandbox is active for this turn (drives the brain's seal flag).
    pub sandbox_on: bool,
    /// Whether the brain runs non-interactively (`--auto`).
    pub auto: bool,
    /// Per-turn iteration cap (`--max-iter`), if any.
    pub max_iter: Option<usize>,
    /// Profile-level inputs forwarded to BrainInit (agent/model/allow/deny/result_schema).
    pub profile_inputs: crate::turn::spine::ProfileInputs,
    /// Optional cascade group handle string (pgid or cgroup path) from a parent spine.
    pub cascade_group_arg: Option<String>,
    /// Editor fs bridge for delegated read/write/edit. `None` = disk (CLI/REPL).
    pub fs_delegate: Option<std::sync::Arc<dyn FsDelegate>>,
    /// Launcher-set override for the in-tree safety guard (design §7). Sourced
    /// ONLY from the `--allow-intree` CLI flag — never from config/`gait.jsonc`,
    /// since that file lives in the (potentially in-tree, model-writable)
    /// gait-dir. Default `false` everywhere (REPL, ACP adapter, CLI without the flag).
    pub allow_intree: bool,
}
impl BrainLaunch {
    /// Construct a `BrainLaunch` without naming `ProfileInputs` in the call site.
    /// `gait-repl` uses this so it doesn't import the sealed `turn::spine` type.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        codebase: std::path::PathBuf,
        gait_bin: std::path::PathBuf,
        sandbox_cfg: crate::config::SandboxConfig,
        sandbox_on: bool,
        auto: bool,
        max_iter: Option<usize>,
        cascade_group_arg: Option<String>,
        agent_name: Option<String>,
        inference_override: Option<String>,
        explicit_inference_override: bool,
        allow: Vec<String>,
        deny: Vec<String>,
        result_schema: Option<serde_json::Value>,
    ) -> Self {
        Self {
            codebase,
            gait_bin,
            sandbox_cfg,
            sandbox_on,
            auto,
            max_iter,
            cascade_group_arg,
            fs_delegate: None,
            allow_intree: false,
            profile_inputs: crate::turn::spine::ProfileInputs {
                verified_goal: None,
                status_block: None,
                agent_name,
                inference_override,
                resolved_inference: None,
                explicit_inference_override,
                allow,
                deny,
                result_schema,
                hands_free: false,
            },
        }
    }
}

/// Per-turn machinery the loop can't own generically. `?Send`: the driver runs on
/// the loop's own task (only the brain spawn is async), and a REPL driver/sink holds
/// non-`Send` view state.
/// Post-Task-2: `resolve_profile` and `make_recorder` have been REMOVED — the brain
/// resolves its own profile from `BrainInit`. The only public method is `brain_launch()`,
/// which supplies the data `relay_brain_turn` needs to spawn a sealed brain.
/// The `?Send` here is a deliberate contract mirrored on [`TurnSource`]: the loop
/// is awaited inline, never spawned across threads. Do not `tokio::spawn` a
/// driver.
// the must_use comes from the async_trait expansion
#[allow(clippy::double_must_use)]
#[async_trait::async_trait(?Send)]
pub trait TurnDriver {
    /// All data needed to spawn `gait __brain` for one turn.
    fn brain_launch(&self, session_id: &str, config: &GaitConfig) -> anyhow::Result<BrainLaunch>;
    /// Adjust the freshly loaded config for this run only (e.g. `--unlock`
    /// paths). Runs before `brain_launch`; nothing it changes is saved.
    fn adjust_config(&self, _config: &mut GaitConfig) -> anyhow::Result<()> {
        Ok(())
    }
    /// After-turn policy (CLI: Scheduler/Harness; REPL: none). Runs on success only.
    async fn after_turn(&mut self, _sink: &mut dyn TurnSink, _result: &RunResult) {}
    /// Turn error/panic policy. CLI → `diagnostic` + `Break` (the post-loop
    /// `if sink.failed { exit(1) }` then fires); REPL → `eprintln` + `Continue`
    /// (return to the prompt). On error, `result`/`after_turn` do NOT run.
    fn on_turn_error(&mut self, sink: &mut dyn TurnSink, e: anyhow::Error) -> ControlFlow<()>;
}

/// Build a `user_turn` body carrying the same turn-time `UserTurnContext`
/// `run_turn` computes internally (codebase head hash + dirty files) — so the
/// input adapter, not `run_turn`, owns it (Phase 4 Option A).
pub fn user_turn_events(
    repos: &crate::git::Repos,
    codebase: &Path,
    task: String,
) -> Vec<crate::proto::gait::log::v1::event::Body> {
    let codebase_hash = repos.codebase.head_hash(codebase).unwrap_or_default();
    let dirty_files = repos.codebase.dirty_files(codebase);
    let codebase = crate::proto::gait::log::v1::CodebaseState {
        dirty: !dirty_files.is_empty(),
        hash: codebase_hash,
        dirty_files,
    };
    vec![
        crate::proto::events::user_text(task),
        crate::proto::events::context_status(Some(codebase), vec![]),
    ]
}

/// Refuse a gait dir inside the codebase (whatever the sandbox state), unless
/// `allow_intree`. "Inside" compares component-wise on three forms of each path:
/// as written (absolute, `..` removed lexically), its resolved form (links
/// followed, then `..` removed), and the resolution of the path before `..` is
/// removed (links followed, then `..` applied as the OS does). A missing tail is
/// appended to the nearest existing parent's resolution.
pub(crate) fn refuse_gait_dir_in_codebase(
    gait_dir: &Path,
    codebase: &Path,
    allow_intree: bool,
) -> anyhow::Result<()> {
    if allow_intree {
        return Ok(());
    }
    let forms = |p: &Path| -> Vec<std::path::PathBuf> {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        let lexical = gait_sandbox::sandbox::normalize_lexical(&abs);
        let mut out = vec![lexical.clone()];
        if let Some(resolved) = gait_sandbox::sandbox::resolve_links(&lexical) {
            out.push(resolved);
        }
        if let Some(resolved) = gait_sandbox::sandbox::resolve_links(&abs) {
            out.push(resolved);
        }
        out
    };
    let gd_forms = forms(gait_dir);
    let cb_forms = forms(codebase);
    let inside = gd_forms
        .iter()
        .any(|g| cb_forms.iter().any(|c| g.starts_with(c)));
    if inside {
        return Err(coded_error::into_anyhow(
            gait_state::gait_dir::GaitDirError::AgentWritable {
                path: gait_dir.display().to_string(),
                codebase: codebase.display().to_string(),
            },
        ));
    }
    Ok(())
}

/// Persist session-control bodies through core's sole-writer boundary.
///
/// Worktree creation must happen before any path below `.active/<session>` is
/// created. Keeping that ordering here prevents frontends from producing a
/// plain directory that libgit2 can no longer attach as a worktree.
pub fn record_session_update(
    repos: &crate::git::Repos,
    gait_dir: &Path,
    session_id: &str,
    bodies: Vec<crate::proto::gait::log::v1::event::Body>,
) -> anyhow::Result<()> {
    if bodies.is_empty() {
        return Ok(());
    }
    repos.traces.create_session_worktree(gait_dir, session_id)?;
    let worktree = crate::session::live::worktree_dir(gait_dir, session_id);
    let _lock = crate::session::SessionLock::acquire(&worktree)?;
    let log_path = crate::session::live::log_path(gait_dir, session_id);
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    for body in bodies {
        crate::proto::wire::append(&log_path, body)?;
    }
    Ok(())
}

/// Run turns until the source is exhausted — one sealed `gait __brain` per
/// `Input` or `Resume`. `SessionUpdate` persists without spawning a brain.
///
/// `run_loop` is the **spine loop**: per `TurnSource::next()` it calls
/// `relay_brain_turn` (spawn sealed brain, relay Nerve, serve tools, write log).
/// The brain runs `run_turn` in-process; the spine relays events to `sink`.
///
/// `Input` and `SessionUpdate` bodies are pre-written by the spine, the sole
/// runtime writer. A session update then continues directly to the next source
/// item; it is not a model turn.
/// `cascade` is an optional process-lifetime `SignalSlot` for the top-level kill
/// handle; `run_loop` stores the group per turn and clears it after each turn.
pub async fn run_loop(
    mut source: impl TurnSource,
    sink: &mut impl TurnSink,
    session: Arc<crate::session::Session>,
    gait_dir: &Path,
    session_id: &str,
    driver: &mut impl TurnDriver,
    cascade: Option<&CascadeKillHandle>,
) -> anyhow::Result<()> {
    while let Some(start) = source.next().await {
        let (trigger, on_durable) = match start {
            TurnStart::SessionUpdate(bodies) => {
                // Takes the session lock, whose busy-lock retry sleeps: not on the runtime.
                let (session, dir, id) = (
                    session.clone(),
                    gait_dir.to_path_buf(),
                    session_id.to_owned(),
                );
                tokio::task::spawn_blocking(move || {
                    record_session_update(&session.repos, &dir, &id, bodies)
                })
                .await
                .map_err(|e| anyhow::anyhow!("session update thread: {e}"))??;
                continue;
            }
            TurnStart::Input { bodies, on_durable } => (bodies, on_durable),
            TurnStart::Resume => (Vec::new(), None),
        };
        // This is the one strict gait.jsonc load for this turn. It must precede
        // launch and every session write, hook, tool, or model request.
        let launch = match crate::config::load_config_with(
            gait_dir,
            crate::config::ConfigLoadPolicy::Strict,
        )
        .and_then(|mut config| {
            driver.adjust_config(&mut config)?;
            driver
                .brain_launch(session_id, &config)
                .map(|launch| (config, launch))
        }) {
            Ok(pair) => pair,
            Err(e) => {
                if driver.on_turn_error(sink, e).is_break() {
                    break;
                }
                continue;
            }
        };
        let (config, launch) = launch;
        // Safety invariant (design §7): the gait-dir holds the agent's own config,
        // permissions, and audit log. If it is inside the codebase it is inside the
        // writable sandbox scope, so the model could rewrite its permissions /
        // disable its sandbox / edit its audit trail. Refuse here — spine-side,
        // before the sealed brain spawns, so `allow_intree` never crosses the seal.
        refuse_gait_dir_in_codebase(gait_dir, &launch.codebase, launch.allow_intree)?;
        let failed = crate::turn::spine::relay_brain_turn(
            gait_dir,
            &launch.codebase,
            session_id,
            &launch.gait_bin,
            &launch.sandbox_cfg,
            &config,
            launch.sandbox_on,
            launch.allow_intree,
            launch.auto,
            launch.max_iter,
            &launch.profile_inputs,
            sink,
            launch.cascade_group_arg,
            cascade.map(|h| &h.0),
            &session.repos,
            &mut crate::turn::spine::TurnMode::Persistent {
                trigger,
                on_durable,
            },
            launch.fs_delegate.clone(),
        )
        .await;
        // Clear the cascade slot after each turn (parity with spine.rs:248).
        if let Some(handle) = cascade {
            handle.0.lock().unwrap().group = None;
        }
        match failed {
            Ok(result)
                if matches!(
                    result.state,
                    Some(crate::proto::gait::log::v1::run_result::State::Failed(_))
                ) =>
            {
                if driver
                    .on_turn_error(sink, anyhow::anyhow!("brain turn failed"))
                    .is_break()
                {
                    break;
                }
            }
            Ok(result) => {
                driver.after_turn(sink, &result).await;
            }
            Err(e) => {
                if driver.on_turn_error(sink, e).is_break() {
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Resolve a live profile for embedders that already hold a typed credential.
/// Raw API keys are represented only as `ResolvedCredential::ApiKey`; callers
/// cannot accidentally bypass subscription-aware provider construction.
/// Embedders supplying an `openai-signin` credential must call the same
/// `ensure_fresh` preparation used by the spine before calling this function;
/// this API does not access the credential store or refresh credentials.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_profile(
    config: &crate::config::GaitConfig,
    gait_dir: &Path,
    codebase: &Path,
    session_id: &str,
    agent_path: Option<&Path>,
    inference_override: Option<String>,
    repos: &crate::git::Repos,
    credential: Option<gait_auth::ResolvedCredential>,
) -> anyhow::Result<crate::profile::ResolvedProfile> {
    let profile = crate::profile::Profile::from_config_and_agent(
        config,
        gait_dir,
        Some(codebase),
        agent_path,
        inference_override,
    );
    let identity = gait_identity::IdentityContext::from_env()?.map(std::sync::Arc::new);
    let commands = std::sync::Arc::new(crate::turn::command_runner::LocalCommandRunner {
        codebase: codebase.to_path_buf(),
        gait_dir: gait_dir.to_path_buf(),
        command_telemetry: profile.command_telemetry,
    });
    profile
        .resolve(
            codebase.to_path_buf(),
            session_id.to_string(),
            gait_dir.to_path_buf(),
            repos.clone(),
            credential,
            identity,
            commands,
        )
        .await
}

// ── CascadeKillHandle ────────────────────────────────────────────────────────

mod cascade {
    use crate::turn::spine::SignalSlot;

    /// Opaque handle whose `kill` asks the active cascade group to stop: SIGTERM
    /// to every enrolled process, then SIGKILL about 300 ms later. It blocks for
    /// that escalation; detached processes survive, and it is a no-op when no
    /// turn is running. The spine, not this handle, records the turn as cancelled.
    ///
    /// Stops are sticky: a stop also cancels a brain not yet spawned and every
    /// later turn using this slot. Construct a fresh handle for each new run.
    /// Hand a clone to the signal handler and pass `Some(&handle)` to [`run_loop`].
    #[derive(Clone)]
    pub struct CascadeKillHandle(pub(super) SignalSlot);

    impl CascadeKillHandle {
        /// Create a handle backed by an empty slot (no group enrolled yet).
        pub fn new() -> Self {
            Self(std::sync::Arc::new(std::sync::Mutex::new(
                crate::turn::spine::StopSlot::default(),
            )))
        }

        /// Ask the active cascade group to stop: SIGTERM to every enrolled
        /// process, then SIGKILL about 300 ms later. Blocks through that
        /// escalation so a caller that exits right after cannot lose SIGKILL;
        /// detached processes survive. The stop is remembered even when no
        /// turn is running. The slot lock is never held while stopping.
        pub fn kill(&self) {
            let group = self.record_stop();
            if let Some(group) = group {
                Self::stop_group(group);
            }
        }

        /// Record the stop and return at once; the caller must join the
        /// returned thread before the process exits, or the SIGKILL can be
        /// lost.
        pub fn kill_in_background(&self) -> Option<std::thread::JoinHandle<()>> {
            let group = self.record_stop()?;
            let thread_group = std::sync::Arc::clone(&group);
            match std::thread::Builder::new()
                .name("gait-stop".to_owned())
                .spawn(move || Self::stop_group(thread_group))
            {
                Ok(handle) => Some(handle),
                Err(_) => {
                    Self::stop_group(group);
                    None
                }
            }
        }

        fn record_stop(&self) -> Option<std::sync::Arc<dyn crate::process::Containment>> {
            let mut slot = self.0.lock().unwrap();
            slot.stop_requested = true;
            slot.group.clone()
        }

        fn stop_group(group: std::sync::Arc<dyn crate::process::Containment>) {
            let _ = group.stop();
        }
    }

    impl Default for CascadeKillHandle {
        fn default() -> Self {
            Self::new()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(target_os = "linux")]
        fn spawn_script(
            group: &std::sync::Arc<dyn crate::process::Containment>,
            script: &str,
            ready: &std::path::Path,
            mark: Option<&std::path::Path>,
        ) -> std::io::Result<std::process::Child> {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c")
                .arg(script)
                .env("READY", ready)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(mark) = mark {
                cmd.env("MARK", mark);
            }
            group.configure_enrolled(&mut cmd)?;
            let child = cmd.spawn()?;
            group.register_pid(child.id() as i32);
            Ok(child)
        }

        #[cfg(target_os = "linux")]
        fn wait_ready(path: &std::path::Path) -> bool {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if path.exists() {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            path.exists()
        }

        #[cfg(target_os = "linux")]
        fn wait_child(
            child: &mut std::process::Child,
            timeout: std::time::Duration,
        ) -> Option<std::process::ExitStatus> {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return Some(status),
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Ok(None) | Err(_) => return None,
                }
            }
        }

        #[cfg(target_os = "linux")]
        fn kill_and_wait(child: &mut std::process::Child) {
            let _ = child.kill();
            let _ = wait_child(child, std::time::Duration::from_secs(2));
        }

        /// Enrolled child is killed; detached peer survives — through the opaque handle.
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        #[test]
        fn cascade_kill_handle_kills_enrolled_spares_detached() {
            let handle = CascadeKillHandle::new();
            let group = crate::process::establish(None);

            // Store the group into the slot (mirrors relay_brain_turn).
            handle.0.lock().unwrap().group = Some(std::sync::Arc::clone(&group));

            // Enrolled child.
            let mut enrolled_cmd = std::process::Command::new("sleep");
            enrolled_cmd
                .arg("60")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let mut enrolled = group.spawn_enrolled(enrolled_cmd).expect("spawn enrolled");

            // Detached peer.
            let mut peer_cmd = std::process::Command::new("sleep");
            peer_cmd
                .arg("60")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let (mut peer, _) = group.spawn_detached(peer_cmd).expect("spawn detached");

            let enrolled_running = matches!(enrolled.try_wait(), Ok(None));
            let peer_running = matches!(peer.try_wait(), Ok(None));

            // Kill via the opaque handle.
            handle.kill();
            let enrolled_gone = {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                loop {
                    match enrolled.try_wait() {
                        Ok(Some(_)) | Err(_) => break true,
                        Ok(None) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Ok(None) => break false,
                    }
                }
            };
            std::thread::sleep(std::time::Duration::from_millis(300));
            let peer_survives = matches!(peer.try_wait(), Ok(None));

            let _ = enrolled.kill();
            let _ = enrolled.wait();
            let _ = peer.kill();
            let _ = peer.wait();

            assert!(
                enrolled_running,
                "enrolled child should be running before handle.kill()"
            );
            assert!(
                peer_running,
                "detached peer should be running before handle.kill()"
            );
            assert!(
                enrolled_gone,
                "enrolled child should be gone after handle.kill()"
            );
            assert!(peer_survives, "detached peer should survive handle.kill()");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn cascade_kill_sends_sigterm_first() {
            let handle = CascadeKillHandle::new();
            let group = crate::process::establish(None);
            handle.0.lock().unwrap().group = Some(std::sync::Arc::clone(&group));
            let mode = group.handle().unwrap_or_default();
            eprintln!(
                "cascade mode: {}",
                if mode.starts_with("/sys/fs/cgroup") {
                    "cgroup"
                } else {
                    "process-group"
                }
            );

            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let mark = dir.path().join("mark");
            let script = "trap 'echo got > \"$MARK\"; exit 0' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut child = spawn_script(&group, script, &ready, Some(&mark)).unwrap();
            let ready_ok = wait_ready(&ready);
            handle.kill();
            let status = wait_child(&mut child, std::time::Duration::from_secs(2));
            if status.is_none() {
                kill_and_wait(&mut child);
            }
            assert!(ready_ok, "child did not report ready");
            assert!(mark.exists(), "SIGTERM trap did not run");
            assert!(status.unwrap().success(), "child was not exited by SIGTERM");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn cascade_kill_sigkills_what_ignores_sigterm() {
            use std::os::unix::process::ExitStatusExt;

            let handle = CascadeKillHandle::new();
            let group = crate::process::establish(None);
            handle.0.lock().unwrap().group = Some(std::sync::Arc::clone(&group));
            let mode = group.handle().unwrap_or_default();
            eprintln!(
                "cascade mode: {}",
                if mode.starts_with("/sys/fs/cgroup") {
                    "cgroup"
                } else {
                    "process-group"
                }
            );

            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let script = "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut child = spawn_script(&group, script, &ready, None).unwrap();
            let ready_ok = wait_ready(&ready);
            let before_kill = std::time::Instant::now();
            handle.kill();
            let status = wait_child(&mut child, std::time::Duration::from_secs(2));
            let elapsed = before_kill.elapsed();
            if status.is_none() {
                kill_and_wait(&mut child);
            }
            assert!(ready_ok, "child did not report ready");
            let status = status.expect("SIGKILL did not arrive within 2 seconds");
            assert!(elapsed <= std::time::Duration::from_secs(2));
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn kill_in_background_returns_before_the_grace_and_still_kills() {
            use std::os::unix::process::ExitStatusExt;

            let handle = CascadeKillHandle::new();
            let group = crate::process::establish(None);
            handle.0.lock().unwrap().group = Some(std::sync::Arc::clone(&group));
            let mode = group.handle().unwrap_or_default();
            eprintln!(
                "cascade mode: {}",
                if mode.starts_with("/sys/fs/cgroup") {
                    "cgroup"
                } else {
                    "process-group"
                }
            );

            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let script = "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut child = spawn_script(&group, script, &ready, None).unwrap();
            let ready_ok = wait_ready(&ready);
            let before_kill = std::time::Instant::now();
            let stop_thread = handle.kill_in_background();
            let elapsed = before_kill.elapsed();
            assert!(ready_ok, "child did not report ready");
            assert!(elapsed < std::time::Duration::from_millis(150));
            let stop_thread = stop_thread.expect("background stop thread was not started");
            stop_thread.join().unwrap();

            let status = wait_child(&mut child, std::time::Duration::from_secs(2));
            if status.is_none() {
                kill_and_wait(&mut child);
            }
            let status = status.expect("child survived background kill");
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        }

        #[test]
        fn kill_in_background_without_a_group_records_the_stop() {
            let handle = CascadeKillHandle::new();
            assert!(handle.kill_in_background().is_none());
            assert!(handle.0.lock().unwrap().stop_requested);
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn cascade_kill_leaves_the_group_in_the_slot_for_a_second_kill() {
            let handle = CascadeKillHandle::new();
            let group = crate::process::establish(None);
            handle.0.lock().unwrap().group = Some(std::sync::Arc::clone(&group));
            let mode = group.handle().unwrap_or_default();
            eprintln!(
                "cascade mode: {}",
                if mode.starts_with("/sys/fs/cgroup") {
                    "cgroup"
                } else {
                    "process-group"
                }
            );

            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let script = "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut child = spawn_script(&group, script, &ready, None).unwrap();
            let ready_ok = wait_ready(&ready);
            handle.kill();
            assert!(handle.0.lock().unwrap().group.is_some());
            let before_second_kill = std::time::Instant::now();
            handle.kill();
            assert!(before_second_kill.elapsed() >= std::time::Duration::from_millis(250));
            let status = wait_child(&mut child, std::time::Duration::from_secs(2));
            if status.is_none() {
                kill_and_wait(&mut child);
            }
            assert!(ready_ok, "child did not report ready");
            assert!(status.is_some(), "child survived both kills");
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn cascade_kill_spares_a_live_detached_peer() {
            let handle = CascadeKillHandle::new();
            let group = crate::process::establish(None);
            handle.0.lock().unwrap().group = Some(std::sync::Arc::clone(&group));
            let mode = group.handle().unwrap_or_default();
            eprintln!(
                "cascade mode: {}",
                if mode.starts_with("/sys/fs/cgroup") {
                    "cgroup"
                } else {
                    "process-group"
                }
            );

            let dir = tempfile::tempdir().unwrap();
            let enrolled_ready = dir.path().join("enrolled-ready");
            let peer_ready = dir.path().join("peer-ready");
            let enrolled_script = "trap '' TERM; : > \"$READY\"; i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            let mut enrolled =
                spawn_script(&group, enrolled_script, &enrolled_ready, None).unwrap();

            let peer_script = ": > \"$READY\"; exec sleep 60";
            let mut peer_cmd = std::process::Command::new("sh");
            peer_cmd
                .arg("-c")
                .arg(peer_script)
                .env("READY", &peer_ready)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let (mut peer, _) = group.spawn_detached(peer_cmd).unwrap();

            let enrolled_ready_ok = wait_ready(&enrolled_ready);
            let peer_ready_ok = wait_ready(&peer_ready);
            let peer_running = matches!(peer.try_wait(), Ok(None));
            handle.kill();
            let enrolled_status = wait_child(&mut enrolled, std::time::Duration::from_secs(2));
            if enrolled_status.is_none() {
                kill_and_wait(&mut enrolled);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            let peer_alive = peer.try_wait().unwrap().is_none();
            kill_and_wait(&mut peer);

            assert!(enrolled_ready_ok, "enrolled child did not report ready");
            assert!(peer_ready_ok, "detached peer did not report ready");
            assert!(enrolled_status.is_some(), "enrolled child survived kill");
            assert!(peer_running, "detached peer was not running before kill");
            assert!(peer_alive, "detached peer did not survive kill");
        }
    }
}

/// A frame handed to a [`JsonSink`] callback. Strings are pbjson (canonical
/// protobuf-JSON) the consumer parses with classes generated from the `.proto`.
/// Owns `String` (no borrowed lifetime — a borrowed `&str` would force a
/// higher-ranked `FnMut` bound bare closures fail to infer; the consumer copies
/// the string out anyway).
pub enum JsonFrame {
    /// pbjson `StreamItem` — a Trace/Error event or a text delta.
    Item(String),
    /// pbjson `RunResult` — `{message, result, changes}`.
    Result(String),
    Diagnostic(Diag, String),
}

/// A [`TurnSink`] that serializes each frame to pbjson exactly as the CLI's
/// `CliSink` serializes a frame, and hands the string to a callback. The
/// FFI-ready output sink: drive a turn, get pbjson out — a thin C-ABI shim maps an
/// `extern "C"` fn pointer + opaque ctx to this closure, and the consumer
/// (Serverpod/Flutter) parses the JSON with a model generated from the same
/// hands the consumer every item; the consumer classifies on its side. `failed`
/// is set on an error diagnostic (exit-code parity).
pub struct JsonSink<F: FnMut(JsonFrame)> {
    pub f: F,
    pub failed: bool,
}
impl<F: FnMut(JsonFrame)> JsonSink<F> {
    pub fn new(f: F) -> Self {
        Self { f, failed: false }
    }
}
impl<F: FnMut(JsonFrame)> TurnSink for JsonSink<F> {
    fn item(&mut self, item: &StreamItem) {
        if let Ok(j) = serde_json::to_string(item) {
            (self.f)(JsonFrame::Item(j));
        }
    }
    fn result(&mut self, r: &RunResult) {
        if let Ok(j) = serde_json::to_string(r) {
            (self.f)(JsonFrame::Result(j));
        }
    }
    fn session_id(&mut self, _id: &str) {} // embedder supplies the id to run_loop; nothing to emit
    fn diagnostic(&mut self, level: Diag, msg: &str) {
        if level == Diag::Error {
            self.failed = true;
        }
        (self.f)(JsonFrame::Diagnostic(level, msg.to_string()));
    }
}

/// Run ONE brain turn with no persistence (the `gait -e` one-off). Builds the
/// user-input event in memory, drives the shared `relay_brain_turn` with
/// `TurnMode::Ephemeral` + a hands-free profile, and returns the captured
/// `{cmd|output}` result from the brain's Terminated signal via a RecordingSink.
#[allow(clippy::too_many_arguments)]
pub async fn run_one_off_turn(
    codebase: &std::path::Path,
    exe: &std::path::Path,
    sandbox_cfg: &crate::config::SandboxConfig,
    sandbox_on: bool,
    inference: crate::proto::gait::log::v1::Inference,
    input_text: String,
    schema: serde_json::Value,
    providers: &[crate::config::ProviderConfig],
    gait_dir: &std::path::Path,
    allow_intree: bool,
) -> anyhow::Result<RunResult> {
    refuse_gait_dir_in_codebase(gait_dir, codebase, allow_intree)?;
    // The brain requires a --gait-dir; a scratch tempdir is never written to
    // durably (no session, no `gait sessions` visibility, no commit). Under
    // GAIT_DEBUG, the turn's own diagnostic.jsonl still lands in this scratch
    // dir — leak it (skip the TempDir auto-cleanup) so it survives the run
    // and print its path, instead of letting it vanish on drop before anyone
    // can read it. Ephemeral-ness (no persistence, no session log) is
    // unaffected; only whether the scratch dir itself is deleted changes.
    let scratch = tempfile::tempdir()?;
    let debug_mode = std::env::var_os("GAIT_DEBUG").is_some();
    let scratch_path = if debug_mode {
        scratch.keep()
    } else {
        scratch.path().to_path_buf()
    };
    let session_id = "ephemeral";
    if debug_mode {
        eprintln!(
            "[gait] GAIT_DEBUG: ephemeral scratch dir preserved at {}",
            scratch_path.display()
        );
        eprintln!(
            "[gait] GAIT_DEBUG: diagnostic.jsonl at {}",
            crate::session::live::diagnostic_path(&scratch_path, session_id).display()
        );
    }

    // Seed the in-memory transcript with the user input event.
    let body = crate::proto::events::user_text(input_text);
    let input = vec![crate::proto::envelope::mint(
        body,
        None,
        crate::proto::envelope::EventScope::Session,
    )];

    let profile_inputs = crate::turn::spine::ProfileInputs {
        verified_goal: None,
        status_block: None,
        agent_name: None,
        inference_override: None,
        resolved_inference: Some(inference),
        explicit_inference_override: true,
        allow: vec![],
        deny: vec![],
        result_schema: Some(schema),
        hands_free: true,
    };
    // The brain installs its providers from the config the spine sends it, so
    // the user's `providers` must ride along or an override is lost.
    let config = crate::config::GaitConfig {
        providers: providers.to_vec(),
        ..crate::config::GaitConfig::default()
    };

    let mut sink = RecordingSink::default();
    crate::turn::spine::relay_brain_turn(
        &scratch_path,
        codebase,
        session_id,
        exe,
        sandbox_cfg,
        &config,
        sandbox_on,
        /* allow_intree */ false,
        /* auto */ true,
        /* max_iter */ Some(2),
        &profile_inputs,
        &mut sink,
        /* cascade_group_arg */ None,
        /* signal_slot */ None,
        &crate::git::Repos::production(),
        &mut TurnMode::Ephemeral { input },
        None,
    )
    .await?;

    sink.results
        .pop()
        .ok_or_else(|| anyhow::anyhow!("model returned no structured result"))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::refuse_gait_dir_in_codebase;

    #[test]
    fn a_gait_dir_in_the_codebase_is_refused_with_the_sandbox_off() {
        let t = tempfile::TempDir::new().unwrap();
        let codebase = t.path().join("repo");
        let inside = codebase.join(".gait");
        std::fs::create_dir_all(&inside).unwrap();
        assert!(refuse_gait_dir_in_codebase(&inside, &codebase, false).is_err());
        assert!(refuse_gait_dir_in_codebase(&codebase, &codebase, false).is_err());
        assert!(refuse_gait_dir_in_codebase(&inside, &codebase, true).is_ok());

        let home = t.path().join("gait-home");
        let sibling = t.path().join("repo-foo");
        for p in [&home, &sibling] {
            std::fs::create_dir_all(p).unwrap();
        }
        assert!(refuse_gait_dir_in_codebase(&home, &codebase, false).is_ok());
        assert!(refuse_gait_dir_in_codebase(&sibling, &codebase, false).is_ok());
    }

    #[test]
    fn a_link_in_the_codebase_to_an_outside_gait_dir_is_refused() {
        let t = tempfile::TempDir::new().unwrap();
        let codebase = t.path().join("repo");
        let outside = t.path().join("gait-home");
        std::fs::create_dir_all(&codebase).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, codebase.join("link")).unwrap();
        assert!(refuse_gait_dir_in_codebase(&codebase.join("link"), &codebase, false).is_err());
        assert!(refuse_gait_dir_in_codebase(&outside, &codebase, false).is_ok());
    }

    #[test]
    fn a_gait_dir_reached_through_dotdot_after_a_link_is_refused() {
        let t = tempfile::TempDir::new().unwrap();
        let codebase = t.path().join("repo");
        let sub = codebase.join("sub");
        let out = t.path().join("out");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&sub, out.join("l")).unwrap();
        let gd = out.join("l").join("..").join("gd");
        assert!(refuse_gait_dir_in_codebase(&gd, &codebase, false).is_err());
    }

    #[test]
    fn an_outside_link_into_the_codebase_is_refused() {
        let t = tempfile::TempDir::new().unwrap();
        let codebase = t.path().join("repo");
        let sub = codebase.join("sub");
        let out = t.path().join("out");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&sub, out.join("l")).unwrap();
        assert!(refuse_gait_dir_in_codebase(&out.join("l"), &codebase, false).is_err());
        assert!(refuse_gait_dir_in_codebase(&out.join("l").join("gd"), &codebase, false).is_err());
    }

    #[tokio::test]
    async fn a_one_off_turn_refuses_a_gait_dir_in_the_codebase() {
        let t = tempfile::TempDir::new().unwrap();
        let codebase = t.path().join("repo");
        let gait_dir = codebase.join(".gait");
        std::fs::create_dir_all(&gait_dir).unwrap();
        // Refused before any brain is spawned, so the exe need not exist.
        let err = super::run_one_off_turn(
            &codebase,
            &t.path().join("no-such-brain"),
            &crate::config::SandboxConfig::default(),
            false,
            crate::proto::gait::log::v1::Inference::default(),
            "hi".to_string(),
            serde_json::json!({}),
            &[],
            &gait_dir,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("is inside the codebase"), "{err}");
    }

    /// Compile-time + behavior test: the trait is `dyn`-usable (object-safe via
    /// `async_trait::async_trait`) and `read_text_file` returns `Ok(None)` /
    /// `Ok(Some(_))` correctly. Required by the fs-delegation seam: every embedder
    /// that injects an `FsDelegate` stores it as `Arc<dyn FsDelegate>`.
    #[tokio::test]
    async fn fs_delegate_is_dyn_object_safe() {
        use async_trait::async_trait;

        struct Fake;
        #[async_trait]
        impl super::FsDelegate for Fake {
            async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
                Ok(Some("x".into()))
            }
            async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }
        let d: Arc<dyn super::FsDelegate> = Arc::new(Fake);
        assert_eq!(
            d.read_text_file(Path::new("/a")).await.unwrap().as_deref(),
            Some("x")
        );
    }
}

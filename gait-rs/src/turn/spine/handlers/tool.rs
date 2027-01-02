//! `run_tool_as_spine`: spawn the `__run-tool` hand subprocess for one Impulse.

use std::path::Path;

use prost::Message as _;

use crate::config::SandboxConfig;
use crate::proto::gait::sandbox::v1::{
    network_scope::Mode, DenyPolicy as ProtoDenyPolicy, Feedback, Impulse, NetworkScope,
    OutputCaptureMode as ProtoOutputCaptureMode, Scope,
};
use crate::sandbox::{NetworkPolicy, SandboxScope};
use crate::tools::command::{COMMAND_TOOL, HOOK_TOOL};
use crate::types::OutputCaptureMode;

use super::{detached, error_feedback};

/// Remove a call's jail directory. The call's result stands if this fails.
fn remove_jail(jail: &Path) {
    if let Err(e) = std::fs::remove_dir_all(jail) {
        crate::err_line!("[gait] remove the tool jail {}: {e}", jail.display());
    }
}

/// Why a hand's identity deny list could not be built (fail closed).
#[derive(Debug, coded_error::CodedError)]
#[coded(namespace = "gait.hand")]
pub(crate) enum HandDenyError {
    #[coded(code = "deny_path_has_colon", class = Logical)]
    ColonPath { path: std::path::PathBuf },
    #[coded(code = "machine_dir_unresolved", class = Logical)]
    MachineDirUnresolved(anyhow::Error),
    #[coded(code = "identity_dir_refused", class = Logical)]
    IdentityDir(anyhow::Error),
}

impl std::fmt::Display for HandDenyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for HandDenyError {}

impl HandDenyError {
    /// The text the model sees for the refusal.
    fn message(&self) -> String {
        match self {
            Self::ColonPath { path } => format!(
                "identity path {} contains ':' and cannot be carried in the hand's deny list; move it",
                path.display()
            ),
            Self::MachineDirUnresolved(source) | Self::IdentityDir(source) => format!("{source:#}"),
        }
    }
}

/// The `GAIT_IDENTITY_DENY` value handed to a spawned tool hand: the agent's
/// identity folders plus, when identity is in use, the machine identity
/// directory. "Identity in use" means `GAIT_IDENTITY_DIR` is set and non-empty, or
/// `<gait_dir>/identity` or `identity-root` exists (or cannot be inspected). Fails closed only when identity is in
/// use — an unresolvable or `:`-containing machine directory is then an error;
/// otherwise the machine entry is simply skipped.
fn hand_identity_deny_env(
    gait_dir: &Path,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<String, HandDenyError> {
    let named = gait_identity::identity_dir_with(&var)
        .map_err(HandDenyError::IdentityDir)?
        .filter(|dir| !dir.as_os_str().is_empty());
    let gait_dir = &gait_state::gait_dir::absolute(gait_dir);
    let identity_in_use = named.is_some();
    let identity_dir = named.unwrap_or_else(|| gait_dir.join("identity"));
    // An unreadable path counts as present: fail closed.
    let present = |p: std::path::PathBuf| p.try_exists().unwrap_or(true);
    let identity_in_use = identity_in_use
        || present(gait_dir.join("identity"))
        || present(gait_dir.join("identity-root"));
    let machine = match gait_identity::machine_dir_with(&var) {
        Ok(machine) => Some(machine),
        Err(e) if identity_in_use => return Err(HandDenyError::MachineDirUnresolved(e)),
        Err(_) => None,
    };
    let mut paths = gait_identity::agent_deny_paths(&identity_dir);
    paths.extend(machine);
    // A ':' path cannot ride the list: refuse when identity is in use or the
    // path exists; a standalone gait skips an entry that is not there.
    let mut kept = Vec::with_capacity(paths.len());
    for p in paths {
        if p.to_string_lossy().contains(':') {
            if identity_in_use || present(p.clone()) {
                return Err(HandDenyError::ColonPath { path: p });
            }
            continue;
        }
        kept.push(p);
    }
    Ok(kept
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":"))
}

/// What a shell command's whitelist match grants: the widened tool access,
/// the log items naming each granted dimension, whether the hand runs
/// unsealed (`unsandbox`) and whether the hand's connect deny is dropped
/// for this call (`sockets`).
struct ShellGrants {
    access: crate::types::ToolAccess,
    items: Option<Vec<crate::proto::gait::log::v1::SandboxWhitelistMatchItem>>,
    sandbox_free: bool,
    unix_connect: bool,
}

fn shell_access_and_whitelist_hit(cmd: &str, sandbox_cfg: &SandboxConfig) -> ShellGrants {
    use crate::sandbox_grant::SandboxGrant;

    let mut access = crate::sandbox::ceiling::access_for_tool("shell", sandbox_cfg);
    let none = || ShellGrants {
        access,
        items: None,
        sandbox_free: false,
        unix_connect: false,
    };
    let Some((entry, grants)) =
        crate::permissions::matching::whitelist_match(cmd, &sandbox_cfg.shell_whitelist)
    else {
        return none();
    };
    let mut items = Vec::with_capacity(grants.len());
    for grant in grants {
        let dimension = match grant {
            SandboxGrant::NetworkHost => {
                access.network = true;
                "network"
            }
            SandboxGrant::Writable => {
                access.writes = true;
                "write"
            }
            SandboxGrant::Readable => {
                access.reads = true;
                "read"
            }
        };
        items.push(crate::proto::gait::log::v1::SandboxWhitelistMatchItem {
            tool_name: "shell".into(),
            resource: cmd.into(),
            dimension: dimension.into(),
            pattern: entry.pattern.clone(),
        });
    }
    // "bind" isn't in `SandboxGrant` — that enum is specifically the CLI-approval
    // persistence vocabulary (see its doc comment), and there is no interactive
    // approval flow for local-bind (a socket-bind denial isn't a pre-flight
    // "permission required" gate like a declared write path or network host is;
    // it just fails inside the sandboxed process). So it's read directly off the
    // whitelist entry's raw grant strings instead of routing through that enum.
    if entry.grants.iter().any(|g| g == "bind") {
        access.local_bind = true;
        items.push(crate::proto::gait::log::v1::SandboxWhitelistMatchItem {
            tool_name: "shell".into(),
            resource: cmd.into(),
            dimension: "bind".into(),
            pattern: entry.pattern.clone(),
        });
    }
    let sandbox_free = entry.grants.iter().any(|g| g == "unsandbox");
    if sandbox_free {
        items.push(crate::proto::gait::log::v1::SandboxWhitelistMatchItem {
            tool_name: "shell".into(),
            resource: cmd.into(),
            dimension: "unsandbox".into(),
            pattern: entry.pattern.clone(),
        });
    }
    // `whitelist_match` already returned only for one simple command, so a
    // `sockets` entry applies to that command alone, whatever its pattern.
    let unix_connect = entry.grants.iter().any(|g| g == "sockets");
    if unix_connect {
        access.unix_connect = true;
        items.push(crate::proto::gait::log::v1::SandboxWhitelistMatchItem {
            tool_name: "shell".into(),
            resource: cmd.into(),
            dimension: "sockets".into(),
            pattern: entry.pattern.clone(),
        });
    }
    ShellGrants {
        access,
        items: Some(items),
        sandbox_free,
        unix_connect,
    }
}

/// Add Gait-owned, current-session runtime paths to a hand's bounded scope.
/// These are invariants rather than user-configured grants: using the dynamic
/// session id here keeps sibling sessions isolated without asking users to
/// grant the shared `.active/` or `supervise/` roots.
fn grant_session_runtime_paths(
    scope: &mut SandboxScope,
    gait_dir: &Path,
    session_id: &str,
) -> std::io::Result<std::path::PathBuf> {
    let worktree = crate::session::live::worktree_dir(gait_dir, session_id);
    if !worktree.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "active session worktree does not exist: {}",
                worktree.display()
            ),
        ));
    }
    let canonical_worktree = worktree.canonicalize()?;
    let outputs = crate::session::live::outputs_dir(gait_dir, session_id);
    std::fs::create_dir_all(&outputs)?;
    let outputs = outputs.canonicalize()?;
    if !outputs.starts_with(&canonical_worktree) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "session outputs escape active worktree: {}",
                outputs.display()
            ),
        ));
    }
    // Every hand may inspect complete outputs from earlier calls in this session.
    // Write access is capability-driven and added separately for one spool
    // invocation directory by `grant_output_capture_target`.
    scope.readable.push(outputs.clone());

    // The logs of this session's detached commands. No command writes there:
    // each gets its log as an open file.
    let runs = crate::session::supervise_dir::session_runs_dir(gait_dir, session_id);
    std::fs::create_dir_all(&runs)?;
    scope.readable.push(runs);

    Ok(outputs)
}

fn grant_output_capture_target(
    scope: &mut SandboxScope,
    mode: OutputCaptureMode,
    output_path: &Path,
    session_outputs: &Path,
) -> std::io::Result<()> {
    if mode == OutputCaptureMode::Returned {
        return Ok(());
    }
    let parent = output_path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("tool output path has no parent: {}", output_path.display()),
        )
    })?;
    let parent = parent.canonicalize()?;
    if !parent.starts_with(session_outputs) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "tool output target escapes session outputs: {}",
                parent.display()
            ),
        ));
    }
    scope.readable.push(parent.clone());
    scope.writable.push(parent);
    Ok(())
}

/// How a hand process ended, for the error text of a hand that never answered.
fn hand_exit_detail(out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = stderr.trim();
    let stderr: String = stderr.chars().take(600).collect();
    format!("exited {} with stderr: {stderr}", out.status)
}

/// A hand killed by a signal: its raw signal number, or 128+N exit code (N in
/// 1..=64, the conventional encoding of "terminated by signal N"). Any other
/// ending is not a signal kill.
fn killed_by_signal(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Some(signal);
        }
    }
    let code = status.code()?;
    if (129..=192).contains(&code) {
        Some(code - 128)
    } else {
        None
    }
}

/// The error text for a hand killed by a signal, carrying the tail of whatever
/// it managed to write to its output capture before dying.
fn killed_message(signal: i32, partial: &str) -> String {
    let base = format!(
        "{} {signal} before it finished",
        crate::turn::tool_failure::KILLED_PREFIX
    );
    if partial.is_empty() {
        base
    } else {
        format!("{base}\npartial output (last 16 KiB):\n{partial}")
    }
}

/// Feedback for a hand that wrote no usable response. A hand killed by a
/// signal returns its partial output (the capture's tail) under the killed
/// mark and is archived so the model gets a reference; any other failure keeps
/// its plain error text and is not archived.
fn failed_hand_feedback(
    killed: Option<i32>,
    other_message: impl FnOnce() -> String,
    capture: &crate::tools::OutputCapture,
    gait_dir: &Path,
    session_id: &str,
    tool: &str,
    caller: crate::types::OutputPresentation,
) -> Feedback {
    let Some(signal) = killed else {
        return error_feedback(&other_message(), caller);
    };
    let message = killed_message(
        signal,
        &crate::turn::spool_tail::read_spool_tail(capture.path()),
    );
    // The message already embeds the capture's tail, so the message itself is
    // archived (passing the capture would replace it with the capture file's
    // preview and drop the killed mark). The archive holds only that tail.
    super::output::finalize_feedback(
        error_feedback(&message, caller),
        gait_dir,
        session_id,
        tool,
        None,
        caller,
        caller,
    )
}

/// A command the config allows the model process to run: a lifecycle hook, or a
/// config-defined custom tool with the folder it runs in.
#[derive(Debug, Clone)]
pub(crate) enum ConfiguredCommand {
    Hook { run: String },
    Tool { cmd: String, cwd: &'static str },
}

/// Every command `gait.jsonc` allows: one `Hook` per hook, one `Tool` per custom tool.
pub(crate) fn configured_commands(config: &crate::config::GaitConfig) -> Vec<ConfiguredCommand> {
    let hooks = config
        .hooks
        .iter()
        .map(|h| ConfiguredCommand::Hook { run: h.run.clone() });
    let tools = config.tools.iter().map(|t| ConfiguredCommand::Tool {
        cmd: t.cmd.clone(),
        // Same rule as `build_config_tool` in `src/profile.rs`.
        cwd: if t.cwd == "workspace" {
            "workspace"
        } else {
            "codebase"
        },
    });
    hooks.chain(tools).collect()
}

#[allow(clippy::too_many_arguments)]
pub async fn run_tool_as_spine(
    impulse: Impulse,
    sandbox_cfg: &SandboxConfig,
    configured: &[ConfiguredCommand],
    gait_dir: &Path,
    codebase: &Path,
    session_id: &str,
    sandbox_on: bool,
    allow_intree: bool,
    exe: &Path,
    group: std::sync::Arc<dyn crate::process::Containment>,
    fs_delegate: Option<std::sync::Arc<dyn crate::embed::FsDelegate>>,
) -> Feedback {
    use tokio::io::AsyncWriteExt;
    let t0 = std::time::Instant::now();
    let timing = std::env::var("GAIT_TOOL_TIMING").is_ok();
    let wall_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    };
    macro_rules! tmark {
        ($what:expr) => {
            if timing {
                crate::err_line!(
                    "[timing] spine {} {} ms t={}",
                    $what,
                    t0.elapsed().as_millis(),
                    wall_ms()
                );
            }
        };
    }
    let caller = crate::turn::tool_failure::caller_of(impulse.output_presentation);

    let diag = crate::turn::DiagnosticSink::new(gait_dir, session_id);
    let mut sandbox_free = false;
    let mut unix_connect = false;
    let output_capture_mode = match ProtoOutputCaptureMode::try_from(impulse.output_capture_mode) {
        Ok(ProtoOutputCaptureMode::Returned) => OutputCaptureMode::Returned,
        Ok(ProtoOutputCaptureMode::Spool) => OutputCaptureMode::Spool,
        Ok(ProtoOutputCaptureMode::Unspecified) | Err(_) => {
            return error_feedback("invalid or unspecified output capture mode", caller);
        }
    };
    // Built before the jail exists: a refusal leaves nothing to clean up.
    let deny_env_value = match hand_identity_deny_env(gait_dir, |k| std::env::var_os(k)) {
        Ok(value) => value,
        Err(refusal) => return error_feedback(&refusal.message(), caller),
    };

    let jail_raw = std::env::temp_dir().join(format!(
        "gait-hand-{}",
        uuid::Uuid::new_v4().to_string().replace('-', "")
    ));
    if std::fs::create_dir_all(&jail_raw).is_err() {
        return error_feedback("failed to create temp jail", caller);
    }
    let jail = jail_raw.canonicalize().unwrap_or_else(|_| jail_raw.clone());

    if impulse.tool == COMMAND_TOOL {
        // A custom tool runs only as the config lists it: same command, same folder.
        let arg = |key: &str| {
            impulse
                .args
                .as_ref()
                .and_then(|s| s.fields.get(key))
                .and_then(|v| match &v.kind {
                    Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.as_str()),
                    _ => None,
                })
                .unwrap_or("")
        };
        let (cmd, cwd) = (arg("cmd"), arg("cwd"));
        let listed = configured.iter().any(|c| {
            matches!(c, ConfiguredCommand::Tool { cmd: listed_cmd, cwd: listed_cwd }
                if listed_cmd == cmd && *listed_cwd == cwd)
        });
        if !listed {
            remove_jail(&jail);
            return error_feedback(
                "[gait] custom tool refused: the command and folder are not listed under tools in gait.jsonc.",
                caller,
            );
        }
    }

    let mut whitelist_hit = None;
    let shell_like =
        impulse.tool == "shell" || impulse.tool == COMMAND_TOOL || impulse.tool == HOOK_TOOL;
    let scope_result = if impulse.tool == HOOK_TOOL {
        // A hook is scoped by `sandbox.hooks` alone — never by the shell
        // whitelist (no whitelist hit, no unix connect). It runs unsealed only
        // when the user opted in and the command is one of the configured
        // hooks verbatim; any other command stays sealed.
        let cmd = impulse
            .args
            .as_ref()
            .and_then(|s| s.fields.get("cmd"))
            .and_then(|v| match &v.kind {
                Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let listed = configured
            .iter()
            .any(|c| matches!(c, ConfiguredCommand::Hook { run } if run == cmd));
        if !listed {
            remove_jail(&jail);
            return error_feedback(
                "[gait] hook refused: the command is not listed under hooks in gait.jsonc.",
                caller,
            );
        }
        sandbox_free = sandbox_cfg.hooks.unsandboxed;
        crate::sandbox::ceiling::compute_scope(
            crate::sandbox::ceiling::hook_access(sandbox_cfg),
            sandbox_cfg,
            codebase,
            &jail,
        )
    } else if shell_like {
        let cmd = impulse
            .args
            .as_ref()
            .and_then(|s| s.fields.get("cmd"))
            .and_then(|v| match &v.kind {
                Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let grants = shell_access_and_whitelist_hit(cmd, sandbox_cfg);
        whitelist_hit = grants.items;
        sandbox_free = grants.sandbox_free;
        unix_connect = grants.unix_connect;
        crate::sandbox::ceiling::compute_scope(grants.access, sandbox_cfg, codebase, &jail)
    } else {
        crate::sandbox::ceiling::bound_request(&impulse.tool, sandbox_cfg, codebase, &jail)
    };
    let mut scope = match scope_result {
        Ok(scope) => scope,
        Err(error) => return error_feedback(&error.to_string(), caller),
    };
    tmark!("scope_built");

    let session_outputs = match grant_session_runtime_paths(&mut scope, gait_dir, session_id) {
        Ok(path) => path,
        Err(error) => {
            remove_jail(&jail);
            return error_feedback(
                &format!("failed to prepare session outputs: {error}"),
                caller,
            );
        }
    };

    // Create every hand one Gait-owned full-output capture for the shared finalizer.
    // Only a tool declaring `Spool` receives this path or write access to its
    // parent; returned-value tools never see it.
    let capture = match crate::tools::prepare_tool_output_path(gait_dir, session_id, &impulse.tool)
        .and_then(crate::tools::OutputCapture::create)
    {
        Ok(capture) => capture,
        Err(error) => {
            remove_jail(&jail);
            return error_feedback(&format!("failed to prepare tool output: {error}"), caller);
        }
    };
    if let Err(error) = grant_output_capture_target(
        &mut scope,
        output_capture_mode,
        capture.path(),
        &session_outputs,
    ) {
        remove_jail(&jail);
        return error_feedback(
            &format!("failed to grant tool output target: {error}"),
            caller,
        );
    }

    // A detached command outlives the call, so a shell's
    // TMPDIR must share the active session's lifetime rather than
    // the per-hand jail's lifetime. It lives outside the session's git
    // worktree (see `shell_tmp_dir`) and is removed with the session.
    let shell_process_dir = if shell_like {
        let invocation_id = uuid::Uuid::new_v4().to_string().replace('-', "");
        let path = match crate::session::live::make_shell_tmp_dir(session_id, &invocation_id) {
            Ok(path) => path,
            Err(error) => {
                remove_jail(&jail);
                return error_feedback(
                    &format!("failed to prepare shell process output: {error}"),
                    caller,
                );
            }
        };
        scope.readable.push(path.clone());
        scope.writable.push(path.clone());
        Some(path)
    } else {
        None
    };
    tmark!("session_dirs");

    // Shell scope is built from config alone above, but once/session unlock
    // grants the user made earlier in this run (or session) must widen it —
    // otherwise a granted path stays sealed and the model retries into the same
    // block forever. Only `shell` gets this expansion here; the file tools are
    // widened just below, for the one file each call names.
    // We do NOT filter by the wire's deny list here: the hand rebuilds
    // `read_deny`/`write_deny` from its own config and ignores the wire, so its
    // local deny floor already wins over any unlock grant.
    // Existing semantics: once grants are cleared when the run ends
    // (`RunComplete`, `RunCancelled` or `RunFailed`), so a once grant survives
    // a pause and lasts for all retries in the run; session grants persist.
    if shell_like && sandbox_on && impulse.tool != HOOK_TOOL {
        let events =
            crate::session::log::read_events(&crate::session::live::log_path(gait_dir, session_id))
                .unwrap_or_default();
        let unlock_state = crate::session::retrace::active_unlock_state(&events);
        for (granted_path, dimension) in unlock_state.granted() {
            // Skip paths that do not exist: Landlock `carve` silently drops a
            // missing path, so adding it to the scope would do nothing (and a
            // new-file block should grant the parent directory instead).
            if !granted_path.exists() {
                continue;
            }
            match dimension {
                crate::types::Dimension::Write => {
                    // A write grant admits reads too (write implies read).
                    scope.writable.push(granted_path.to_path_buf());
                    scope.readable.push(granted_path.to_path_buf());
                }
                crate::types::Dimension::Read => {
                    scope.readable.push(granted_path.to_path_buf());
                }
            }
        }
    }
    tmark!("unlock_state_read");

    // File tools: an approval opens only the file the call names. Both sides are
    // compared resolved, so a link inside an approved folder cannot open what it
    // points to. A write grant admits a write or a read; a read grant admits a read.
    if sandbox_on && matches!(impulse.tool.as_str(), "read" | "write" | "apply_patch") {
        let resolved = delegated_target(&impulse.tool, &impulse.args, codebase)
            .and_then(|lexical| crate::sandbox::resolve_links(&lexical));
        if let Some(resolved) = resolved {
            let is_write = impulse.tool != "read";
            let events = crate::session::log::read_events(&crate::session::live::log_path(
                gait_dir, session_id,
            ))
            .unwrap_or_default();
            let approved = crate::session::retrace::active_unlock_state(&events)
                .granted()
                .any(|(granted, dimension)| {
                    let admits = matches!(dimension, crate::types::Dimension::Write) || !is_write;
                    admits
                        && crate::sandbox::resolve_links(granted)
                            .is_some_and(|root| resolved.starts_with(&root))
                });
            if approved {
                if is_write {
                    // The tool writes a temporary file and renames it, and the file
                    // may be new: open the nearest existing folder above the target.
                    let folder = resolved
                        .ancestors()
                        .skip(1)
                        .find(|p| p.is_dir())
                        .filter(|p| *p != std::path::Path::new("/"))
                        .map(std::path::Path::to_path_buf);
                    if let Some(folder) = folder {
                        scope.writable.push(folder.clone());
                        scope.readable.push(folder);
                    }
                } else if resolved.exists() {
                    scope.readable.push(resolved);
                }
            }
        }
    }

    let requested = scope_to_proto(&scope);

    // ── fs-delegation: scope-check the path, then pre-read the editor buffer ──
    // Delegation removes the kernel seal from this path, so the SPINE re-enforces the
    // same ceiling here (design §"Sandbox: the spine is the fs-scope authority").
    //
    // This block checks scope and unlock grants only. It does not consult
    // read_deny/write_deny. The deny rule has one owner: the hand's
    // classify_proactive_denial (hand.rs, via DenyPaths::covering), which runs
    // on the same delegated target before the tool touches disk.
    let delegated_path = fs_delegate
        .as_ref()
        .and_then(|_| delegated_target(&impulse.tool, &impulse.args, codebase));
    let prefetch = if let (Some(del), Some(path)) = (fs_delegate.as_ref(), delegated_path.as_ref())
    {
        // Enforce scope only when the sandbox is on (parity with the hand's seal,
        // skipped when seal=false). `path` is already normalized by delegated_target.
        // Mirrors check_own_tool_scope (src/turn/mod.rs:709-731).
        if sandbox_on {
            let is_write = impulse.tool != "read";
            // Follow symlinks: compare where the target really lands against
            // where each scope root really lands. An unresolvable target is
            // never in scope.
            let resolved = crate::sandbox::resolve_links(path);
            let ok = match resolved.as_ref() {
                None => false,
                Some(target) if is_write => scope
                    .writable
                    .iter()
                    .filter_map(|w| crate::sandbox::resolve_links(w))
                    .any(|w| target.starts_with(&w)),
                Some(target) => {
                    scope.read_all
                        || scope
                            .readable
                            .iter()
                            .filter_map(|r| crate::sandbox::resolve_links(r))
                            .any(|r| target.starts_with(&r))
                }
            };
            if !ok {
                // Lazily consult the session log for once/session unlock grants
                // before refusing; a read error means no grants (fail closed).
                let events = crate::session::log::read_events(&crate::session::live::log_path(
                    gait_dir, session_id,
                ))
                .unwrap_or_default();
                let dimension = if is_write {
                    crate::types::Dimension::Write
                } else {
                    crate::types::Dimension::Read
                };
                let unlocked = crate::session::retrace::active_unlock_state(&events)
                    .grants(&crate::turn::unlock_key(codebase, path), dimension);
                if !unlocked {
                    remove_jail(&jail);
                    return error_feedback(
                        &format!(
                            "delegated {} out of scope: {}",
                            if is_write { "write" } else { "read" },
                            path.display()
                        ),
                        caller,
                    );
                }
            }
        }
        match del.read_text_file(path).await {
            Ok(content) => Some(gait_proto::gait::sandbox::v1::Prefetch {
                path: path.to_string_lossy().into_owned(),
                content, // Some(buffer) | None(new file)
            }),
            Err(e) => {
                remove_jail(&jail); // FAIL-READ must not leak the jail
                return error_feedback(&format!("fs delegate read failed: {e}"), caller);
            }
        }
    } else {
        None
    };

    let impulse_with_scope = Impulse {
        tool: impulse.tool.clone(),
        args: impulse.args,
        requested: Some(requested),
        prefetch,
        output_capture_mode: impulse.output_capture_mode,
        // The hand never finalizes output — it just runs the tool and returns
        // the raw Feedback. Presentation only matters afterward, spine-side.
        output_presentation: impulse.output_presentation,
    };
    // Decided above like any shell call; `detached` only says not to wait.
    if impulse_with_scope.tool == "shell"
        && detached::asks_detached(impulse_with_scope.args.as_ref())
    {
        let Some(tmpdir) = shell_process_dir.as_deref() else {
            remove_jail(&jail);
            return error_feedback("a detached command has no temp directory", caller);
        };
        let started = detached::start(
            detached::DetachedCall {
                impulse: &impulse_with_scope,
                scope: &scope,
                gait_dir,
                codebase,
                session_id,
                exe,
                seal: sandbox_on && !sandbox_free,
                unix_connect,
                tmpdir,
                deny_paths: deny_env_value,
                allow_intree,
            },
            group.as_ref(),
        )
        .await;
        remove_jail(&jail);
        let started = match started {
            Ok(started) => started,
            Err(refused) => return error_feedback(refused, caller),
        };
        let mut feedback = started.feedback;
        feedback.result = super::feedback_result(
            serde_json::json!({ "output": started.message, "exit_code": 0 }),
        )
        .result;
        let mut feedback = super::output::finalize_feedback(
            feedback,
            gait_dir,
            session_id,
            &impulse_with_scope.tool,
            Some(capture),
            caller,
            caller,
        );
        if let Some(items) = whitelist_hit {
            feedback.whitelist_match_items = items;
        }
        return feedback;
    }

    let bytes = impulse_with_scope.encode_to_vec();
    tmark!("impulse_encoded");

    // NOTE: in the degraded (non-cgroup) pgid mode a fresh containment may have
    // no leader yet (pgid == 0). `configure_enrolled` below handles that case
    // safely (the enrolled child becomes its own group leader), so we must not
    // assert a leader exists here.
    let mut child = {
        use tokio::process::Command as TokioCommand;
        let mut std_cmd = std::process::Command::new(exe);
        std_cmd
            .arg("__run-tool")
            .arg("--gait-dir")
            .arg(gait_dir)
            .arg("--codebase")
            .arg(codebase)
            .arg("--session")
            .arg(session_id)
            .arg("--tool")
            .arg(&impulse.tool);
        if output_capture_mode == OutputCaptureMode::Spool {
            std_cmd.arg("--output-spool").arg(capture.path());
        }
        std_cmd
            .arg("--seal")
            .arg(if sandbox_on && !sandbox_free {
                "true"
            } else {
                "false"
            })
            .arg("--unix-connect")
            .arg(if unix_connect { "true" } else { "false" })
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .envs(std::env::vars().filter(|(k, _)| crate::env_passes_to_children(k)))
            .env(
                "TMPDIR",
                shell_process_dir.as_deref().unwrap_or(jail.as_path()),
            );
        std_cmd.env(gait_identity::DENY_PATHS_ENV, deny_env_value);
        crate::launch::with_trace_env(&mut std_cmd);
        // Enroll hand into the cascade group (joins brain's process group).
        if let Err(e) = group.configure_enrolled(&mut std_cmd) {
            remove_jail(&jail);
            return error_feedback(&format!("failed to configure hand enrollment: {e}"), caller);
        }
        // A stop that saw nothing to kill must not be followed by a new process.
        if group.stop_requested() {
            if std::fs::remove_dir_all(&jail).is_err() {
                let rec = crate::diagnostic::DiagRecord::lifecycle(
                    session_id,
                    crate::diagnostic::Phase::AwaitFeedback,
                    crate::diagnostic::PhaseEvent::Error,
                    "failed to remove tool jail after stop request",
                );
                diag.debug(&rec.to_json_line());
            }
            return error_feedback(super::STOPPING_MESSAGE, caller);
        }
        let mut tokio_cmd = TokioCommand::from(std_cmd);
        match tokio_cmd.spawn() {
            Ok(c) => {
                group.register_pid(c.id().unwrap_or(0) as i32);
                let rec = crate::diagnostic::DiagRecord::lifecycle(
                    session_id,
                    crate::diagnostic::Phase::AwaitFeedback,
                    crate::diagnostic::PhaseEvent::Start,
                    &format!(
                        "hand_spawned tool={} pid={} seal={} stdout=hand_response stderr=piped",
                        impulse.tool,
                        c.id().unwrap_or(0),
                        sandbox_on && !sandbox_free
                    ),
                );
                diag.debug(&rec.to_json_line());
                c
            }
            Err(e) => {
                remove_jail(&jail);
                return error_feedback(&format!("failed to spawn __run-tool: {e}"), caller);
            }
        }
    };
    tmark!("hand_spawned");

    {
        let mut stdin = match child.stdin.take() {
            Some(s) => s,
            None => {
                remove_jail(&jail);
                return error_feedback("no stdin on __run-tool", caller);
            }
        };
        if let Err(e) = stdin.write_all(&bytes).await {
            // The hand is gone before it read its input: its exit status and
            // stderr are the only account of why.
            drop(stdin);
            let died = child.wait_with_output().await.map_or_else(
                |_| "exit status unavailable".to_owned(),
                |o| hand_exit_detail(&o),
            );
            remove_jail(&jail);
            return error_feedback(&format!("write impulse failed: {e}; hand {died}"), caller);
        }
    }
    tmark!("impulse_written");

    let out = match child.wait_with_output().await {
        Ok(o) => o,
        Err(e) => {
            remove_jail(&jail);
            return error_feedback(&format!("wait_with_output failed: {e}"), caller);
        }
    };
    tmark!("hand_waited");
    // The hand's own phase timing goes to its stderr, which the spine captures;
    // re-emit just those lines so one run yields the whole table.
    for line in String::from_utf8_lossy(&out.stderr).lines() {
        if timing && line.starts_with("[timing]") {
            crate::err_line!("{line}");
        }
    }
    let exit_detail = format!(
        "hand_exited tool={} status={} stdout_bytes={} stderr_bytes={}",
        impulse.tool,
        out.status,
        out.stdout.len(),
        out.stderr.len()
    );
    let rec = crate::diagnostic::DiagRecord::lifecycle(
        session_id,
        crate::diagnostic::Phase::AwaitFeedback,
        if out.status.success() {
            crate::diagnostic::PhaseEvent::Ok
        } else {
            crate::diagnostic::PhaseEvent::Error
        },
        &exit_detail,
    );
    diag.debug(&rec.to_json_line());
    remove_jail(&jail);

    // The hand always writes a HandResponse on stdout. Decode it regardless of
    // exit code; only fall back to exit-code/stderr if stdout is missing/garbled
    // (a true crash — the hand never got to write).
    use gait_proto::gait::sandbox::v1::{hand_response, HandResponse};
    let killed = killed_by_signal(&out.status);
    let mut feedback = match HandResponse::decode(out.stdout.as_slice()) {
        Ok(HandResponse {
            outcome: Some(hand_response::Outcome::Feedback(f)),
        }) if impulse.tool == COMMAND_TOOL || impulse.tool == HOOK_TOOL => {
            if let Err(e) = std::fs::remove_file(capture.path()) {
                crate::err_line!(
                    "failed to remove command capture {}: {e}",
                    capture.path().display()
                );
            }
            f
        }
        Ok(HandResponse {
            outcome: Some(hand_response::Outcome::Feedback(f)),
        }) => super::output::finalize_feedback(
            f,
            gait_dir,
            session_id,
            &impulse.tool,
            Some(capture),
            caller,
            caller,
        ),
        Ok(HandResponse {
            outcome: Some(hand_response::Outcome::Error(e)),
        }) => error_feedback(&format!("hand error: {}", e.message), caller),
        Ok(HandResponse { outcome: None }) => failed_hand_feedback(
            killed,
            || {
                format!(
                    "hand returned empty HandResponse; hand {}",
                    hand_exit_detail(&out)
                )
            },
            &capture,
            gait_dir,
            session_id,
            &impulse.tool,
            caller,
        ),
        Err(_) => failed_hand_feedback(
            killed,
            || {
                format!(
                    "hand crashed (exit {}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                )
            },
            &capture,
            gait_dir,
            session_id,
            &impulse.tool,
            caller,
        ),
    };

    // Strip final_content FIRST, unconditionally, on its own line: it must never
    // travel up the Nerve to the brain. (A "guard-then-take" refactor would leak
    // editor content into the brain's log — keep this separate and explicit.)
    let final_content = feedback.final_content.take();
    if let (Some(del), Some(path)) = (fs_delegate.as_ref(), delegated_path.as_ref()) {
        if let Some(fc) = final_content {
            if let Err(e) = del.write_text_file(path, &fc).await {
                // jail was already removed after wait_with_output above; the write
                // happens post-hand, so there is nothing left to clean here.
                // fail-write: provisional success withheld.
                return error_feedback(&format!("fs delegate write failed: {e}"), caller);
            }
        }
    }

    if let Some(items) = whitelist_hit {
        feedback.whitelist_match_items = items;
    }
    feedback
}

/// Convert `SandboxScope` to the proto `Scope` wire type.
pub fn scope_to_proto(s: &SandboxScope) -> Scope {
    Scope {
        read_all: s.read_all,
        readable: s
            .readable
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        writable: s
            .writable
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        network: Some(match &s.network {
            NetworkPolicy::Deny => NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            },
            NetworkPolicy::All => NetworkScope {
                mode: Mode::All as i32,
                hosts: vec![],
            },
            NetworkPolicy::Hosts(h) => NetworkScope {
                mode: Mode::Hosts as i32,
                hosts: h.clone(),
            },
        }),
        local_bind: s.local_bind,
        read_deny: Some(ProtoDenyPolicy {
            subpaths: s
                .read_deny
                .paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        }),
        write_deny: Some(ProtoDenyPolicy {
            subpaths: s
                .write_deny
                .paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        }),
    }
}

/// If `tool` is one of the five delegating fs tools and its args carry a
/// `file_path`, return the path resolved as the tools resolve it — via the
/// shared [`crate::sandbox::clean_target`] (absolute replaces the codebase root,
/// else joined onto it), then **lexically normalized**. Otherwise
/// `None`. The normalized path is authoritative for delegated ops: it is what the
/// spine scope-checks, ships in `Prefetch.path`, and hands to the delegate.
pub fn delegated_target(
    tool: &str,
    args: &Option<pbjson_types::Struct>,
    codebase: &Path,
) -> Option<std::path::PathBuf> {
    matches!(tool, "read" | "write" | "apply_patch").then_some(())?;
    if tool == "apply_patch" {
        let body = args
            .as_ref()?
            .fields
            .get("patch")
            .and_then(|v| match &v.kind {
                Some(pbjson_types::value::Kind::StringValue(s)) => Some(s),
                _ => None,
            })?;
        let patch = crate::tools::apply_patch::parse(body).ok()?;
        return crate::tools::apply_patch::resolve_target(codebase, &patch).ok();
    }
    let fp = args
        .as_ref()?
        .fields
        .get("file_path")
        .and_then(|v| match &v.kind {
            Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.clone()),
            _ => None,
        })?;
    let p = std::path::Path::new(&fp);
    Some(crate::sandbox::clean_target(codebase, p))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn exit_143_and_signal_15_count_as_killed() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                killed_by_signal(&std::process::ExitStatus::from_raw(15)),
                Some(15)
            );
            assert_eq!(
                killed_by_signal(&std::process::ExitStatus::from_raw(143 << 8)),
                Some(15),
                "exit code 143 is the conventional 128+SIGTERM encoding"
            );
        }
    }

    #[test]
    fn a_killed_hand_message_names_the_signal_and_carries_the_partial_output() {
        assert_eq!(
            killed_message(15, "half-written line\n"),
            format!(
                "{} 15 before it finished\npartial output (last 16 KiB):\nhalf-written line\n",
                crate::turn::tool_failure::KILLED_PREFIX
            )
        );
        assert_eq!(
            killed_message(9, ""),
            format!(
                "{} 9 before it finished",
                crate::turn::tool_failure::KILLED_PREFIX
            )
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_non_signal_exit_is_not_killed() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            killed_by_signal(&std::process::ExitStatus::from_raw(1 << 8)),
            None,
            "a plain exit code 1 is not a signal kill"
        );
        assert_eq!(
            killed_by_signal(&std::process::ExitStatus::from_raw(0)),
            None
        );
        assert_eq!(
            killed_by_signal(&std::process::ExitStatus::from_raw(127 << 8)),
            None,
            "127 is a command-not-found exit, not 128+N"
        );
        assert_eq!(
            killed_by_signal(&std::process::ExitStatus::from_raw((128 + 65) << 8)),
            None,
            "N must be in 1..=64"
        );
        assert_eq!(
            killed_by_signal(&std::process::ExitStatus::from_raw(128 << 8)),
            None,
            "exit 128 is signal 0, not a kill"
        );
        assert_eq!(
            killed_by_signal(&std::process::ExitStatus::from_raw(192 << 8)),
            Some(64)
        );
    }

    #[test]
    fn a_killed_feedback_is_still_recognised_after_archiving() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        let session_id = "session-a";
        let caller = crate::types::OutputPresentation::ModelPreview;
        let partial = "partial bytes from the dying hand\n";
        let capture = crate::tools::prepare_tool_output_path(gait_dir.path(), session_id, "shell")
            .and_then(crate::tools::OutputCapture::create)
            .unwrap();
        std::fs::write(capture.path(), partial).unwrap();

        let feedback = super::super::output::finalize_feedback(
            // As in production: the message embeds the capture's spool tail,
            // and the message itself (not the spool) is archived.
            error_feedback(
                &killed_message(
                    15,
                    &crate::turn::spool_tail::read_spool_tail(capture.path()),
                ),
                caller,
            ),
            gait_dir.path(),
            session_id,
            "shell",
            // A killed hand archives the message itself (a fresh capture), not
            // the spool: the preview must open with the killed mark.
            None,
            caller,
            caller,
        );
        assert!(crate::turn::tool_failure::is_killed_feedback(&feedback));
        let text = match feedback.result.as_ref().unwrap().kind.as_ref().unwrap() {
            pbjson_types::value::Kind::StringValue(text) => text.clone(),
            other => panic!("unexpected result kind: {other:?}"),
        };
        assert!(
            text.starts_with(&format!(
                "{} 15 before it finished",
                crate::turn::tool_failure::KILLED_PREFIX
            )),
            "the killed message must open the preview: {text:?}"
        );
        assert_eq!(
            text.matches(partial.trim_end()).count(),
            1,
            "the partial output must appear exactly once in the preview: {text:?}"
        );
    }

    #[test]
    fn a_full_size_killed_message_keeps_the_killed_mark_in_the_preview() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        let caller = crate::types::OutputPresentation::ModelPreview;
        // The most the spool tail can contribute (16 KiB), still under the 40 KiB
        // model preview limit, so the preview is the message itself.
        let partial = "x".repeat(16 * 1024);
        let feedback = super::super::output::finalize_feedback(
            error_feedback(&killed_message(9, &partial), caller),
            gait_dir.path(),
            "session-b",
            "shell",
            None,
            caller,
            caller,
        );
        assert!(crate::turn::tool_failure::is_killed_feedback(&feedback));
    }

    #[test]
    fn current_session_outputs_are_auto_granted_without_sibling_access() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(
            gait_dir.path(),
            "session-a",
        ))
        .unwrap();
        let mut shell_scope = SandboxScope::default();
        let own =
            grant_session_runtime_paths(&mut shell_scope, gait_dir.path(), "session-a").unwrap();
        let sibling = crate::session::live::outputs_dir(gait_dir.path(), "session-b");

        assert!(own.is_dir(), "auto-granted output root must exist");
        assert!(shell_scope.readable.contains(&own));
        assert!(
            !shell_scope.writable.contains(&own),
            "the session output root is read-only even for shell"
        );
        assert!(!shell_scope.readable.contains(&sibling));
        assert!(!shell_scope.writable.contains(&sibling));

        let mut read_scope = SandboxScope::default();
        let own_for_read =
            grant_session_runtime_paths(&mut read_scope, gait_dir.path(), "session-a").unwrap();
        assert!(read_scope.readable.contains(&own_for_read));
        assert!(
            !read_scope.writable.contains(&own_for_read),
            "returned-value tools must not receive automatic output write access"
        );
    }

    #[test]
    fn foreground_shell_scope_reflects_the_network_override() {
        use gait_types::config::{NetworkConfig, ToolAccessOverride};

        let codebase = tempfile::TempDir::new().unwrap();
        let jail = tempfile::TempDir::new().unwrap();
        let mut cfg = gait_types::config::SandboxConfig {
            network: NetworkConfig::All,
            ..Default::default()
        };
        cfg.tools.insert(
            "shell".into(),
            ToolAccessOverride {
                network: Some(false),
                ..Default::default()
            },
        );

        let access = crate::sandbox::ceiling::access_for_tool("shell", &cfg);
        let foreground =
            crate::sandbox::ceiling::compute_scope(access, &cfg, codebase.path(), jail.path())
                .unwrap();
        assert!(
            !matches!(foreground.network, NetworkPolicy::All),
            "the foreground shell scope must honor the network override"
        );
    }

    #[test]
    fn only_spool_capture_grants_its_invocation_directory() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        let session_id = "session-a";
        std::fs::create_dir_all(crate::session::live::worktree_dir(
            gait_dir.path(),
            session_id,
        ))
        .unwrap();

        let mut returned_scope = SandboxScope::default();
        let outputs =
            grant_session_runtime_paths(&mut returned_scope, gait_dir.path(), session_id).unwrap();
        let returned_path =
            crate::tools::prepare_tool_output_path(gait_dir.path(), session_id, "read").unwrap();
        grant_output_capture_target(
            &mut returned_scope,
            OutputCaptureMode::Returned,
            &returned_path,
            &outputs,
        )
        .unwrap();
        assert!(returned_scope.writable.is_empty());

        let mut spool_scope = SandboxScope::default();
        let outputs =
            grant_session_runtime_paths(&mut spool_scope, gait_dir.path(), session_id).unwrap();
        let spool_path =
            crate::tools::prepare_tool_output_path(gait_dir.path(), session_id, "grep").unwrap();
        let spool_parent = spool_path.parent().unwrap().canonicalize().unwrap();
        grant_output_capture_target(
            &mut spool_scope,
            OutputCaptureMode::Spool,
            &spool_path,
            &outputs,
        )
        .unwrap();

        assert!(spool_scope.readable.contains(&spool_parent));
        assert!(spool_scope.writable.contains(&spool_parent));
        assert!(!spool_scope.writable.contains(&outputs));
    }

    #[test]
    fn output_grant_never_precreates_the_active_worktree() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        let worktree = crate::session::live::worktree_dir(gait_dir.path(), "not-started");
        let error = grant_session_runtime_paths(
            &mut SandboxScope::default(),
            gait_dir.path(),
            "not-started",
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(
            !worktree.exists(),
            "the spine must not steal session-worktree creation from startup"
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_grant_rejects_a_symlink_escape() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let worktree = crate::session::live::worktree_dir(gait_dir.path(), "session-a");
        std::fs::create_dir_all(&worktree).unwrap();
        std::os::unix::fs::symlink(
            outside.path(),
            crate::session::live::outputs_dir(gait_dir.path(), "session-a"),
        )
        .unwrap();

        let mut scope = SandboxScope::default();
        let error =
            grant_session_runtime_paths(&mut scope, gait_dir.path(), "session-a").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(scope.readable.is_empty());
        assert!(scope.writable.is_empty());
    }

    #[test]
    fn scope_to_proto_round_trips_deny_policy() {
        use crate::sandbox::DenyPaths;
        let scope = SandboxScope {
            read_deny: DenyPaths {
                paths: vec![std::path::PathBuf::from("/home/user/.ssh")],
            },
            write_deny: DenyPaths::default(),
            write_allow_in_deny: Vec::new(),
            ..SandboxScope::default()
        };
        let proto = scope_to_proto(&scope);
        let read_deny = proto.read_deny.expect("read_deny must be populated");
        assert_eq!(read_deny.subpaths, vec!["/home/user/.ssh".to_string()]);
    }

    #[test]
    fn shell_whitelist_bind_grant_sets_local_bind_and_logs_dimension() {
        use gait_types::config::{SandboxConfig, SandboxWhitelistEntry};

        let mut cfg = SandboxConfig::default();
        cfg.shell_whitelist.push(SandboxWhitelistEntry {
            pattern: "flutter test *".into(),
            grants: vec!["network".into(), "bind".into()],
        });

        let grants = shell_access_and_whitelist_hit("flutter test foo.dart", &cfg);
        let (access, items, sandbox_free) = (grants.access, grants.items, grants.sandbox_free);
        assert!(access.network, "network grant must still apply");
        assert!(access.local_bind, "bind grant must set local_bind");
        assert!(
            !sandbox_free,
            "network/bind grants do not disable the sandbox"
        );
        let items = items.expect("whitelist matched");
        assert!(
            items.iter().any(|i| i.dimension == "bind"),
            "expected a bind dimension in whitelist match items: {items:?}"
        );
    }

    #[test]
    fn shell_whitelist_without_bind_grant_leaves_local_bind_false() {
        use gait_types::config::{SandboxConfig, SandboxWhitelistEntry};

        let mut cfg = SandboxConfig::default();
        cfg.shell_whitelist.push(SandboxWhitelistEntry {
            pattern: "flutter test *".into(),
            grants: vec!["network".into()],
        });

        let grants = shell_access_and_whitelist_hit("flutter test foo.dart", &cfg);
        let (access, _items, sandbox_free) = (grants.access, grants.items, grants.sandbox_free);
        assert!(
            !access.local_bind,
            "no bind grant means local_bind stays false"
        );
        assert!(!sandbox_free);
    }

    #[test]
    fn shell_whitelist_unsandbox_grant_only_matches_the_command_pattern() {
        use gait_types::config::{SandboxConfig, SandboxWhitelistEntry};

        let mut cfg = SandboxConfig::default();
        cfg.shell_whitelist.push(SandboxWhitelistEntry {
            pattern: "flutter test *".into(),
            grants: vec!["unsandbox".into()],
        });

        let grants = shell_access_and_whitelist_hit("flutter test foo.dart", &cfg);
        assert!(grants.sandbox_free);
        assert!(grants
            .items
            .unwrap()
            .iter()
            .any(|item| item.dimension == "unsandbox"));

        let unmatched = shell_access_and_whitelist_hit("dart test foo.dart", &cfg);
        assert!(!unmatched.sandbox_free);
    }

    #[test]
    fn a_sockets_grant_sets_unix_connect_and_keeps_the_seal() {
        use gait_types::config::{SandboxConfig, SandboxWhitelistEntry};

        let mut cfg = SandboxConfig::default();
        cfg.shell_whitelist.push(SandboxWhitelistEntry {
            pattern: "docker ps".into(),
            grants: vec!["sockets".into()],
        });

        let grants = shell_access_and_whitelist_hit("docker ps", &cfg);
        assert!(grants.unix_connect, "a sockets grant must set unix_connect");
        assert!(
            grants.access.unix_connect,
            "a sockets grant must widen the tool access"
        );
        assert!(
            !grants.sandbox_free,
            "a sockets grant does not disable the sandbox"
        );
        let items = grants.items.expect("whitelist matched");
        assert!(
            items.iter().any(|i| i.dimension == "sockets"),
            "expected a sockets dimension in whitelist match items: {items:?}"
        );
    }

    #[test]
    fn a_sockets_grant_applies_only_to_one_simple_command() {
        use gait_types::config::{SandboxConfig, SandboxWhitelistEntry};

        let with = |pattern: &str| {
            let mut cfg = SandboxConfig::default();
            cfg.shell_whitelist.push(SandboxWhitelistEntry {
                pattern: pattern.into(),
                grants: vec!["sockets".into()],
            });
            cfg
        };
        let exact = with("run-tests.sh");
        assert!(shell_access_and_whitelist_hit("run-tests.sh", &exact).unix_connect);

        let smuggled = [
            "run-tests.sh | docker ps",
            "run-tests.sh || docker ps",
            "run-tests.sh && docker ps",
            "run-tests.sh; docker ps",
            "run-tests.sh & docker ps",
            "run-tests.sh a $(docker ps)",
            "run-tests.sh a `docker ps`",
            "run-tests.sh a <(docker ps)",
            "run-tests.sh a\ndocker ps",
        ];
        let prefix = with("run-tests.sh *");
        for cmd in smuggled {
            for cfg in [&exact, &prefix] {
                let grants = shell_access_and_whitelist_hit(cmd, cfg);
                assert!(!grants.unix_connect, "{cmd:?}: sockets must not apply");
                assert!(
                    !grants.access.unix_connect,
                    "{cmd:?}: access must not widen"
                );
            }
        }
        // A prefix pattern takes plain arguments, like every other grant.
        assert!(shell_access_and_whitelist_hit("run-tests.sh a", &prefix).unix_connect);
    }

    #[test]
    fn unsandbox_still_sets_sandbox_free() {
        use gait_types::config::{SandboxConfig, SandboxWhitelistEntry};

        let mut cfg = SandboxConfig::default();
        cfg.shell_whitelist.push(SandboxWhitelistEntry {
            pattern: "docker *".into(),
            grants: vec!["unsandbox".into()],
        });

        let grants = shell_access_and_whitelist_hit("docker ps", &cfg);
        assert!(grants.sandbox_free);
        assert!(!grants.unix_connect, "unsandbox does not grant sockets");
        assert!(!grants.access.unix_connect);
    }

    #[test]
    fn no_grant_keeps_both_false() {
        use gait_types::config::SandboxConfig;

        let grants = shell_access_and_whitelist_hit("docker ps", &SandboxConfig::default());
        assert!(!grants.sandbox_free);
        assert!(!grants.unix_connect);
        assert!(grants.items.is_none());
    }

    #[test]
    fn delegated_target_resolves_only_fs_tools() {
        let mut s = pbjson_types::Struct::default();
        s.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue("src/a.rs".into())),
            },
        );
        let cb = Path::new("/ws");
        assert_eq!(
            delegated_target("read", &Some(s.clone()), cb),
            Some(Path::new("/ws/src/a.rs").to_path_buf())
        );
        assert_eq!(delegated_target("shell", &Some(s.clone()), cb), None); // not a delegating tool

        let mut abs = pbjson_types::Struct::default();
        abs.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue("/etc/x".into())),
            },
        );
        assert_eq!(
            delegated_target("write", &Some(abs), cb),
            Some(Path::new("/etc/x").to_path_buf())
        );

        // `..` is lexically normalized so a later scope check can't be fooled by a path
        // that literally starts_with the codebase but escapes it.
        let mut esc = pbjson_types::Struct::default();
        esc.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(
                    "../../etc/passwd".into(),
                )),
            },
        );
        assert_eq!(
            delegated_target("write", &Some(esc), cb),
            Some(Path::new("/etc/passwd").to_path_buf())
        );
    }

    /// The `gait` binary the spine spawns as the hand. The lib test binary sits
    /// beside it under `target/<profile>/deps/`; `None` skips the test.
    #[cfg(target_os = "linux")]
    #[allow(clippy::print_stderr)]
    fn shell_hand_exe() -> Option<std::path::PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let bin = exe.parent()?.parent()?.join("gait");
        if bin.exists() {
            Some(bin)
        } else {
            eprintln!("skipping: the gait binary is not built");
            None
        }
    }

    /// Seed `session`'s log with a `SandboxUnlock` for `resource` and the
    /// user's `scope` reply, as the REPL writes them after a shell block.
    #[cfg(target_os = "linux")]
    fn seed_shell_unlock(
        ws: &Path,
        session: &str,
        resource: &Path,
        dimension: &str,
        scope: crate::proto::gait::log::v1::Scope,
    ) {
        use crate::proto::gait::log::v1 as pb;
        let log_path = crate::session::live::log_path(ws, session);
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        crate::proto::wire::append(
            &log_path,
            crate::proto::events::sandbox_unlock(&[pb::SandboxUnlockItem {
                id: "u1".to_string(),
                tool_name: "shell".to_string(),
                resource: resource.to_string_lossy().into_owned(),
                dimension: dimension.to_string(),
                preview: None,
                resources: vec![],
            }]),
        )
        .unwrap();
        crate::session::log::write_unlock_reply(
            &log_path,
            "user",
            vec![pb::SandboxUnlockReplyItem {
                id: "u1".to_string(),
                decision: pb::Decision::Allow as i32,
                scope: scope as i32,
                resource: None,
            }],
        )
        .unwrap();
    }

    /// Run `shell` through the spine (sandbox on) to write `target`, echoing
    /// `done` only if the write landed.
    #[cfg(target_os = "linux")]
    async fn shell_write_via_spine(
        ws: &Path,
        session: &str,
        exe: &Path,
        target: &Path,
        sandbox_cfg: &crate::config::SandboxConfig,
    ) -> Feedback {
        let cmd = format!("printf X > '{}' && echo done", target.display());
        let mut s = pbjson_types::Struct::default();
        for (key, value) in [("cmd", cmd.as_str()), ("reason", "write"), ("cwd", ".")] {
            s.fields.insert(
                key.into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(value.into())),
                },
            );
        }
        let impulse = gait_proto::gait::sandbox::v1::Impulse {
            tool: "shell".into(),
            args: Some(s),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Spool as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        run_tool_as_spine(
            impulse,
            sandbox_cfg,
            &[],
            ws,
            ws,
            session,
            true,
            false,
            exe,
            crate::process::establish(None),
            None,
        )
        .await
    }

    /// The shell's exit code from its feedback (non-zero when the write was
    /// refused by the seal).
    #[cfg(target_os = "linux")]
    fn shell_exit_code(feedback: &Feedback) -> f64 {
        let Some(pbjson_types::value::Kind::StructValue(s)) =
            feedback.result.as_ref().and_then(|v| v.kind.as_ref())
        else {
            panic!("shell feedback has no structured result: {feedback:?}");
        };
        match s.fields.get("exit_code").and_then(|v| v.kind.as_ref()) {
            Some(pbjson_types::value::Kind::NumberValue(n)) => *n,
            other => panic!("expected a numeric exit_code, got {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_session_unlock_lets_a_shell_write_outside_the_sandbox_scope() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let ws = tempfile::TempDir::new().unwrap();
        let session = "sess-shell-session-unlock";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let target = outside.path().join("granted.txt");
        let cfg = crate::config::SandboxConfig::default();

        let refused = shell_write_via_spine(ws.path(), session, &exe, &target, &cfg).await;
        assert_ne!(
            shell_exit_code(&refused),
            0.0,
            "the write outside the roots must be refused first: {refused:?}"
        );
        assert!(!target.exists(), "the refused write must not happen");

        seed_shell_unlock(
            ws.path(),
            session,
            outside.path(),
            "write",
            UnlockScope::Session,
        );
        let retried = shell_write_via_spine(ws.path(), session, &exe, &target, &cfg).await;
        assert_eq!(
            shell_exit_code(&retried),
            0.0,
            "the retry must succeed under the session grant: {retried:?}"
        );
        assert!(target.exists(), "the retry must write under the grant");
    }

    /// Run the `write` file tool through the spine (sandbox on) to write
    /// `content` to `target`, with `project` as the codebase.
    #[cfg(target_os = "linux")]
    async fn file_write_via_spine(
        gait_dir: &Path,
        session: &str,
        exe: &Path,
        project: &Path,
        target: &Path,
        content: &str,
    ) -> Feedback {
        let mut s = pbjson_types::Struct::default();
        for (key, value) in [
            ("file_path", target.to_string_lossy().into_owned()),
            ("content", content.to_string()),
        ] {
            s.fields.insert(
                key.into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(value)),
                },
            );
        }
        let impulse = gait_proto::gait::sandbox::v1::Impulse {
            tool: "write".into(),
            args: Some(s),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        run_tool_as_spine(
            impulse,
            &crate::config::SandboxConfig::default(),
            &[],
            gait_dir,
            project,
            session,
            true,
            false,
            exe,
            crate::process::establish(None),
            None,
        )
        .await
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_approved_write_outside_the_project_lands() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let parent = exe.parent().unwrap();
        let ws = tempfile::tempdir_in(parent).unwrap();
        let project = tempfile::tempdir_in(parent).unwrap();
        let outside_dir = tempfile::tempdir_in(parent).unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        let session = "sess-file-tool-unlock";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let file = outside.join("new.txt");

        let refused =
            file_write_via_spine(ws.path(), session, &exe, project.path(), &file, "hello").await;
        assert!(
            !file.exists(),
            "the unapproved write must not land: {refused:?}"
        );

        seed_shell_unlock(ws.path(), session, &file, "write", UnlockScope::Session);
        let retried =
            file_write_via_spine(ws.path(), session, &exe, project.path(), &file, "hello").await;
        assert!(file.exists(), "the approved write must land: {retried:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_approval_for_one_file_does_not_open_its_neighbour() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let parent = exe.parent().unwrap();
        let ws = tempfile::tempdir_in(parent).unwrap();
        let project = tempfile::tempdir_in(parent).unwrap();
        let outside_dir = tempfile::tempdir_in(parent).unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        let session = "sess-file-tool-neighbour";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        seed_shell_unlock(
            ws.path(),
            session,
            &outside.join("a.txt"),
            "write",
            UnlockScope::Session,
        );

        let neighbour = outside.join("b.txt");
        let feedback =
            file_write_via_spine(ws.path(), session, &exe, project.path(), &neighbour, "b").await;
        assert!(
            !neighbour.exists(),
            "a grant for a.txt must not open b.txt: {feedback:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_approved_folder_does_not_open_a_link_out_of_it() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let parent = exe.parent().unwrap();
        let ws = tempfile::tempdir_in(parent).unwrap();
        let project = tempfile::tempdir_in(parent).unwrap();
        let outside_dir = tempfile::tempdir_in(parent).unwrap();
        let outside = outside_dir.path().canonicalize().unwrap();
        let session = "sess-file-tool-link";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let folder = outside.join("d");
        let other = outside.join("other");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, folder.join("l")).unwrap();
        seed_shell_unlock(ws.path(), session, &folder, "write", UnlockScope::Session);

        let through_link = folder.join("l").join("x");
        let feedback =
            file_write_via_spine(ws.path(), session, &exe, project.path(), &through_link, "x")
                .await;
        assert!(
            !other.join("x").exists(),
            "a folder grant must not follow a link out of it: {feedback:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_once_unlock_widens_one_run_then_is_cleared() {
        use crate::proto::gait::log::v1::{self as pb, Scope as UnlockScope};
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let ws = tempfile::TempDir::new().unwrap();
        let session = "sess-shell-once-unlock";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let cfg = crate::config::SandboxConfig::default();
        seed_shell_unlock(
            ws.path(),
            session,
            outside.path(),
            "write",
            UnlockScope::Once,
        );

        // Within the run the once grant admits every retry (a pause does not
        // clear it: only RunComplete does).
        let first = outside.path().join("first.txt");
        let second = outside.path().join("second.txt");
        let a = shell_write_via_spine(ws.path(), session, &exe, &first, &cfg).await;
        assert_eq!(shell_exit_code(&a), 0.0, "{a:?}");
        assert!(first.exists(), "a once grant must admit the write");
        let b = shell_write_via_spine(ws.path(), session, &exe, &second, &cfg).await;
        assert_eq!(shell_exit_code(&b), 0.0, "{b:?}");
        assert!(second.exists(), "a once grant must admit a later retry");

        // RunComplete clears the once grant.
        let log_path = crate::session::live::log_path(ws.path(), session);
        crate::proto::wire::append(
            &log_path,
            crate::proto::events::run_complete(pb::RunComplete::default()),
        )
        .unwrap();
        let third = outside.path().join("third.txt");
        let after = shell_write_via_spine(ws.path(), session, &exe, &third, &cfg).await;
        assert_ne!(
            shell_exit_code(&after),
            0.0,
            "the cleared once grant must no longer admit the write: {after:?}"
        );
        assert!(
            !third.exists(),
            "the write after RunComplete must not happen"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unlock_never_overrides_a_policy_deny() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let ws = tempfile::TempDir::new().unwrap();
        let session = "sess-shell-deny-unlock";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        // The hand rebuilds its deny floor from its own gait.jsonc, not the wire.
        std::fs::write(
            ws.path().join("gait.jsonc"),
            r#"{"sandbox":{"deny":{"write":["$CODEBASE/locked"]}}}"#,
        )
        .unwrap();
        let locked = ws.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        // A session grant on the denied tree itself must not lift the deny.
        seed_shell_unlock(ws.path(), session, &locked, "write", UnlockScope::Session);

        let target = locked.join("f");
        let cfg = crate::config::SandboxConfig::default();
        let outcome = shell_write_via_spine(ws.path(), session, &exe, &target, &cfg).await;
        assert_ne!(
            shell_exit_code(&outcome),
            0.0,
            "an unlock grant must never override a policy deny: {outcome:?}"
        );
        assert!(!target.exists(), "the denied tree took a write");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_agent_still_cannot_write_gait_jsonc_with_an_unlock_pending() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let Some(exe) = shell_hand_exe() else {
            return;
        };
        let ws = tempfile::TempDir::new().unwrap();
        let session = "sess-shell-config-unlock";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let before = r#"{"sandbox":{}}"#;
        let config = ws.path().join("gait.jsonc");
        std::fs::write(&config, before).unwrap();
        // A pending unlock on the gait dir itself, once and for the session.
        seed_shell_unlock(ws.path(), session, ws.path(), "write", UnlockScope::Session);

        let cfg = crate::config::SandboxConfig::default();
        let outcome = shell_write_via_spine(ws.path(), session, &exe, &config, &cfg).await;
        assert_ne!(
            shell_exit_code(&outcome),
            0.0,
            "an unlock must not let the agent write gait.jsonc: {outcome:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            before,
            "the agent changed gait.jsonc under a pending unlock"
        );
    }

    #[tokio::test]
    async fn delegated_write_out_of_scope_is_rejected() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let called = Arc::new(AtomicBool::new(false));
        struct Fake(Arc<AtomicBool>);
        #[async_trait::async_trait]
        impl crate::embed::FsDelegate for Fake {
            async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
                Ok(None)
            }
            async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
                self.0.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let ws = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(
            ws.path(),
            "sess-escape-01",
        ))
        .unwrap();
        let mut s = pbjson_types::Struct::default();
        s.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(
                    "/etc/gait-escape-probe".into(),
                )),
            },
        );
        let impulse = gait_proto::gait::sandbox::v1::Impulse {
            tool: "write".into(),
            args: Some(s),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        let group = crate::process::establish(None);
        let feedback = run_tool_as_spine(
            impulse,
            &crate::config::SandboxConfig::default(),
            &[],
            ws.path(),
            ws.path(),
            "sess-escape-01",
            true,
            false,
            Path::new("/nonexistent-exe"), // never reached: scope check returns first
            group,
            Some(Arc::new(Fake(called.clone())) as Arc<dyn crate::embed::FsDelegate>),
        )
        .await;

        let rendered = serde_json::to_string(&feedback.result).unwrap();
        assert!(
            rendered.to_lowercase().contains("out of scope"),
            "expected scope rejection: {rendered}"
        );
        assert!(
            !called.load(Ordering::SeqCst),
            "delegate write must NOT run for an out-of-scope path"
        );
    }

    #[tokio::test]
    async fn delegated_read_honors_session_unlock_outside_codebase() {
        use gait_proto::gait::log::v1 as pb;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct Fake(Arc<AtomicBool>);
        #[async_trait::async_trait]
        impl crate::embed::FsDelegate for Fake {
            async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
                self.0.store(true, Ordering::SeqCst);
                Ok(Some("hi".to_string()))
            }
            async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let ws = tempfile::TempDir::new().unwrap();
        let session = "sess-unlock-01";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();

        let outside = tempfile::TempDir::new().unwrap();
        let granted = outside.path().join("granted.txt");
        let other = outside.path().join("other.txt");
        std::fs::write(&granted, "secret-ok").unwrap();
        std::fs::write(&other, "secret-no").unwrap();

        let log_path = crate::session::live::log_path(ws.path(), session);
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        crate::proto::wire::append(
            &log_path,
            crate::proto::events::sandbox_unlock(&[pb::SandboxUnlockItem {
                id: "u1".to_string(),
                tool_name: "read".to_string(),
                resource: granted.to_string_lossy().into_owned(),
                dimension: "read".to_string(),
                preview: None,
                resources: vec![],
            }]),
        )
        .unwrap();
        crate::session::log::write_unlock_reply(
            &log_path,
            "user",
            vec![pb::SandboxUnlockReplyItem {
                id: "u1".to_string(),
                decision: pb::Decision::Allow as i32,
                scope: pb::Scope::Session as i32,
                resource: None,
            }],
        )
        .unwrap();

        async fn call(ws: &Path, session: &str, file_path: &str, flag: Arc<AtomicBool>) -> String {
            let mut s = pbjson_types::Struct::default();
            s.fields.insert(
                "file_path".into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(file_path.into())),
                },
            );
            let impulse = gait_proto::gait::sandbox::v1::Impulse {
                tool: "read".into(),
                args: Some(s),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            let group = crate::process::establish(None);
            let feedback = run_tool_as_spine(
                impulse,
                &crate::config::SandboxConfig::default(),
                &[],
                ws,
                ws,
                session,
                true,
                false,
                Path::new("/nonexistent-exe"),
                group,
                Some(Arc::new(Fake(flag)) as Arc<dyn crate::embed::FsDelegate>),
            )
            .await;
            serde_json::to_string(&feedback.result).unwrap()
        }

        // Granted (session-scope unlock): must NOT be refused as out of scope.
        let called = Arc::new(AtomicBool::new(false));
        let rendered = call(
            ws.path(),
            session,
            &granted.to_string_lossy(),
            called.clone(),
        )
        .await;
        assert!(
            !rendered.to_lowercase().contains("out of scope"),
            "session-unlocked read must not be refused: {rendered}"
        );
        assert!(
            called.load(Ordering::SeqCst),
            "delegate read must run for the unlocked path: {rendered}"
        );

        // Not unlocked: refused, delegate untouched.
        let called2 = Arc::new(AtomicBool::new(false));
        let rendered = call(
            ws.path(),
            session,
            &other.to_string_lossy(),
            called2.clone(),
        )
        .await;
        assert!(
            rendered.to_lowercase().contains("out of scope"),
            "unlocked-scope check must refuse a path without a grant: {rendered}"
        );
        assert!(
            !called2.load(Ordering::SeqCst),
            "delegate read must NOT run for an unlocked-foreign path"
        );
    }

    #[tokio::test]
    async fn delegated_write_refused_with_only_a_read_unlock() {
        use std::sync::atomic::Ordering;
        let (ws, session, file_path, _outside) = seed_unlock("sess-write-read-unlock", "read");

        let (rendered, read_called, write_called) =
            run_unlocked_tool(ws.path(), &session, "write", &file_path, Some("x")).await;
        assert!(
            rendered.to_lowercase().contains("out of scope"),
            "expected scope rejection for a write under a read unlock: {rendered}"
        );
        assert!(
            !write_called.load(Ordering::SeqCst),
            "delegate write must NOT run for a path unlocked only for read: {rendered}"
        );
        assert!(!read_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn delegated_write_unlock_admits_write_and_read() {
        use std::sync::atomic::Ordering;
        let (ws, session, file_path, _outside) = seed_unlock("sess-write-write-unlock", "write");

        let (rendered, _read_called, write_called) =
            run_unlocked_tool(ws.path(), &session, "write", &file_path, Some("x")).await;
        assert!(
            !rendered.to_lowercase().contains("out of scope"),
            "session-unlocked write must not be refused: {rendered}"
        );
        // The write delegate cannot run here: after the scope check passes,
        // the delegated spawn fails on the nonexistent hand exe. Assert that
        // exact dispatch outcome — NOT the scope-rejection text.
        assert!(
            rendered.contains("failed to spawn __run-tool"),
            "expected the delegated write dispatch's spawn failure, got: {rendered}"
        );
        assert!(
            !write_called.load(Ordering::SeqCst),
            "fake write delegate must not have run (spawn failed first): {rendered}"
        );

        // Today's rule: a write unlock also implies read access to the same path.
        let (rendered, read_called, _write_called) =
            run_unlocked_tool(ws.path(), &session, "read", &file_path, None).await;
        assert!(
            !rendered.to_lowercase().contains("out of scope"),
            "a write unlock implies read: {rendered}"
        );
        assert!(
            read_called.load(Ordering::SeqCst),
            "delegate read must run for the write-unlocked path: {rendered}"
        );
    }

    /// Creates a workspace + outside file and seeds the session log with an
    /// unlock request for that file with the given dimension and a
    /// Session-scope Allow reply. Returns (workspace, session, file_path).
    fn seed_unlock(
        session: &str,
        dimension: &str,
    ) -> (
        tempfile::TempDir,
        String,
        std::path::PathBuf,
        tempfile::TempDir,
    ) {
        use gait_proto::gait::log::v1 as pb;

        let ws = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();

        let outside = tempfile::TempDir::new().unwrap();
        let file_path = outside.path().join("f.txt");
        std::fs::write(&file_path, "outside").unwrap();

        let log_path = crate::session::live::log_path(ws.path(), session);
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        crate::proto::wire::append(
            &log_path,
            crate::proto::events::sandbox_unlock(&[pb::SandboxUnlockItem {
                id: "u1".to_string(),
                tool_name: dimension.to_string(),
                resource: file_path.to_string_lossy().into_owned(),
                dimension: dimension.to_string(),
                preview: None,
                resources: vec![],
            }]),
        )
        .unwrap();
        crate::session::log::write_unlock_reply(
            &log_path,
            "user",
            vec![pb::SandboxUnlockReplyItem {
                id: "u1".to_string(),
                decision: pb::Decision::Allow as i32,
                scope: pb::Scope::Session as i32,
                resource: None,
            }],
        )
        .unwrap();
        (ws, session.to_string(), file_path, outside)
    }

    /// One call of run_tool_as_spine for `tool` ("read"/"write") with the given
    /// file_path (and optional write content). Returns the rendered result and
    /// separate flags for whether the read / write delegate ran.
    async fn run_unlocked_tool(
        ws: &Path,
        session: &str,
        tool: &str,
        file_path: &Path,
        content: Option<&str>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct Fake {
            read_called: Arc<AtomicBool>,
            write_called: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl crate::embed::FsDelegate for Fake {
            async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
                self.read_called.store(true, Ordering::SeqCst);
                Ok(Some("hi".to_string()))
            }
            async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
                self.write_called.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        let mut s = pbjson_types::Struct::default();
        s.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(
                    file_path.to_string_lossy().into_owned(),
                )),
            },
        );
        if let Some(c) = content {
            s.fields.insert(
                "content".into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(c.into())),
                },
            );
        }
        let impulse = gait_proto::gait::sandbox::v1::Impulse {
            tool: tool.to_string(),
            args: Some(s),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        let group = crate::process::establish(None);
        let read_called = Arc::new(AtomicBool::new(false));
        let write_called = Arc::new(AtomicBool::new(false));
        let fake = Fake {
            read_called: read_called.clone(),
            write_called: write_called.clone(),
        };
        let feedback = run_tool_as_spine(
            impulse,
            &crate::config::SandboxConfig::default(),
            &[],
            ws,
            ws,
            session,
            true,
            false,
            Path::new("/nonexistent-exe"),
            group,
            Some(Arc::new(fake) as Arc<dyn crate::embed::FsDelegate>),
        )
        .await;
        let rendered = serde_json::to_string(&feedback.result).unwrap();
        (rendered, read_called, write_called)
    }

    #[tokio::test]
    async fn a_stop_during_the_editor_read_spawns_no_hand() {
        use std::sync::Arc;
        let ws = tempfile::tempdir().unwrap();
        let marker = ws.path().join("marker");
        let exe = ws.path().join("exe");
        crate::write_executable::write_executable(
            &exe,
            &format!("#!/bin/sh\n: > '{}'\n", marker.display()),
        );
        let file = ws.path().join("file");
        std::fs::write(&file, "file").unwrap();
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), "s")).unwrap();
        let group = crate::process::establish(None);
        struct Fake(std::sync::Arc<dyn crate::process::Containment>);
        #[async_trait::async_trait]
        impl crate::embed::FsDelegate for Fake {
            async fn read_text_file(&self, _path: &Path) -> anyhow::Result<Option<String>> {
                self.0.stop().unwrap();
                Ok(Some("hi".into()))
            }
            async fn write_text_file(&self, _path: &Path, _content: &str) -> anyhow::Result<()> {
                unreachable!()
            }
        }
        let mut args = pbjson_types::Struct::default();
        args.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(
                    file.to_string_lossy().into(),
                )),
            },
        );
        let impulse = Impulse {
            tool: "read".into(),
            args: Some(args),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
            output_presentation: 0,
        };
        let feedback = run_tool_as_spine(
            impulse,
            &SandboxConfig::default(),
            &[],
            ws.path(),
            ws.path(),
            "s",
            false,
            false,
            &exe,
            group.clone(),
            Some(Arc::new(Fake(group))),
        )
        .await;
        let result = serde_json::to_string(&feedback.result).unwrap();
        assert!(result.contains("the run is stopping"));
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn delegated_read_and_write_scope_check_survives_uncleaned_absolute_paths() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct Fake {
            read_called: Arc<AtomicBool>,
            write_called: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl crate::embed::FsDelegate for Fake {
            async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
                self.read_called.store(true, Ordering::SeqCst);
                Ok(None)
            }
            async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
                self.write_called.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        async fn run_case(
            ws: &Path,
            tool: &str,
            file_path: &str,
            session: &str,
        ) -> (String, Arc<AtomicBool>, Arc<AtomicBool>) {
            let read_called = Arc::new(AtomicBool::new(false));
            let write_called = Arc::new(AtomicBool::new(false));
            let fake = Fake {
                read_called: read_called.clone(),
                write_called: write_called.clone(),
            };

            std::fs::create_dir_all(crate::session::live::worktree_dir(ws, session)).unwrap();
            let mut s = pbjson_types::Struct::default();
            s.fields.insert(
                "file_path".into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(
                        file_path.to_string(),
                    )),
                },
            );
            let impulse = gait_proto::gait::sandbox::v1::Impulse {
                tool: tool.to_string(),
                args: Some(s),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            let group = crate::process::establish(None);
            let feedback = run_tool_as_spine(
                impulse,
                &crate::config::SandboxConfig::default(),
                &[],
                ws,
                ws,
                session,
                true, // sandbox ON → spine enforces scope
                false,
                Path::new("/nonexistent-exe"),
                group,
                Some(Arc::new(fake) as Arc<dyn crate::embed::FsDelegate>),
            )
            .await;
            let rendered = serde_json::to_string(&feedback.result).unwrap();
            (rendered, read_called, write_called)
        }

        for tool in ["read", "write"] {
            let ws = tempfile::TempDir::new().unwrap();
            let ws_str = format!("{}", ws.path().display());

            // Direct `..` escape: refused, delegate untouched.
            let direct = format!("{}/../x", ws_str);
            let (rendered, read_called, write_called) =
                run_case(ws.path(), tool, &direct, &format!("sess-{tool}-direct")).await;
            assert!(
                rendered.to_lowercase().contains("out of scope"),
                "[{tool} direct] expected scope rejection: {rendered}"
            );
            assert!(
                !read_called.load(Ordering::SeqCst),
                "[{tool} direct] read delegate must not run"
            );
            assert!(
                !write_called.load(Ordering::SeqCst),
                "[{tool} direct] write delegate must not run"
            );

            // Nested `..` escape: refused, delegate untouched.
            let nested = format!("{}/sub/../../x", ws_str);
            let (rendered, read_called, write_called) =
                run_case(ws.path(), tool, &nested, &format!("sess-{tool}-nested")).await;
            assert!(
                rendered.to_lowercase().contains("out of scope"),
                "[{tool} nested] expected scope rejection: {rendered}"
            );
            assert!(
                !read_called.load(Ordering::SeqCst),
                "[{tool} nested] read delegate must not run"
            );
            assert!(
                !write_called.load(Ordering::SeqCst),
                "[{tool} nested] write delegate must not run"
            );

            // In-scope path with an interior `..`: allowed; the read delegate runs.
            std::fs::create_dir_all(ws.path().join("sub")).unwrap();
            std::fs::write(ws.path().join("ok"), "hello").unwrap();
            let inside = format!("{}/sub/../ok", ws_str);
            let (rendered, read_called, write_called) =
                run_case(ws.path(), tool, &inside, &format!("sess-{tool}-inside")).await;
            assert!(
                !rendered.to_lowercase().contains("out of scope"),
                "[{tool} inside] must not be a scope rejection: {rendered}"
            );
            assert!(
                read_called.load(Ordering::SeqCst),
                "[{tool} inside] read delegate must have run: {rendered}"
            );
            let _ = write_called;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delegated_read_and_write_refuse_a_link_that_leaves_the_workspace() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        struct Fake {
            read_called: Arc<AtomicBool>,
            write_called: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl crate::embed::FsDelegate for Fake {
            async fn read_text_file(&self, _p: &Path) -> anyhow::Result<Option<String>> {
                self.read_called.store(true, Ordering::SeqCst);
                Ok(None)
            }
            async fn write_text_file(&self, _p: &Path, _c: &str) -> anyhow::Result<()> {
                self.write_called.store(true, Ordering::SeqCst);
                Ok(())
            }
        }

        async fn run_case(
            ws: &Path,
            tool: &str,
            file_path: &str,
            session: &str,
        ) -> (String, Arc<AtomicBool>, Arc<AtomicBool>) {
            let read_called = Arc::new(AtomicBool::new(false));
            let write_called = Arc::new(AtomicBool::new(false));
            let fake = Fake {
                read_called: read_called.clone(),
                write_called: write_called.clone(),
            };

            std::fs::create_dir_all(crate::session::live::worktree_dir(ws, session)).unwrap();
            let mut s = pbjson_types::Struct::default();
            s.fields.insert(
                "file_path".into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(
                        file_path.to_string(),
                    )),
                },
            );
            let impulse = gait_proto::gait::sandbox::v1::Impulse {
                tool: tool.to_string(),
                args: Some(s),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            let group = crate::process::establish(None);
            let feedback = run_tool_as_spine(
                impulse,
                &crate::config::SandboxConfig::default(),
                &[],
                ws,
                ws,
                session,
                true, // sandbox ON → spine enforces scope
                false,
                Path::new("/nonexistent-exe"),
                group,
                Some(Arc::new(fake) as Arc<dyn crate::embed::FsDelegate>),
            )
            .await;
            let rendered = serde_json::to_string(&feedback.result).unwrap();
            (rendered, read_called, write_called)
        }

        for tool in ["read", "write"] {
            let ws = tempfile::TempDir::new().unwrap();
            let ws_str = format!("{}", ws.path().display());
            let outside = tempfile::TempDir::new().unwrap();

            // A real file outside the workspace, plus a link `ws/out` to its directory.
            std::fs::write(outside.path().join("secret"), "s").unwrap();
            std::os::unix::fs::symlink(outside.path(), ws.path().join("out")).unwrap();

            // A dangling link `ws/fresh` to a not-yet-existing file outside.
            let fresh = outside.path().join("fresh-file");
            std::os::unix::fs::symlink(&fresh, ws.path().join("fresh")).unwrap();

            // An in-workspace link: `ws/in` -> `ws/sub` with a readable file.
            std::fs::create_dir_all(ws.path().join("sub")).unwrap();
            std::fs::write(ws.path().join("sub/ok"), "hello").unwrap();
            std::os::unix::fs::symlink(ws.path().join("sub"), ws.path().join("in")).unwrap();

            // Through the escaping directory link: refused, delegate untouched.
            let escaped = format!("{ws_str}/out/secret");
            let (rendered, read_called, write_called) =
                run_case(ws.path(), tool, &escaped, &format!("sess-{tool}-out")).await;
            assert!(
                rendered.to_lowercase().contains("out of scope"),
                "[{tool} out] link leaving the workspace must be rejected: {rendered}"
            );
            assert!(!read_called.load(Ordering::SeqCst));
            assert!(!write_called.load(Ordering::SeqCst));

            // Through the dangling link to a not-yet-existing outside file.
            let fresh_path = format!("{ws_str}/fresh");
            let (rendered, read_called, write_called) =
                run_case(ws.path(), tool, &fresh_path, &format!("sess-{tool}-fresh")).await;
            assert!(
                rendered.to_lowercase().contains("out of scope"),
                "[{tool} fresh] dangling link outside must be rejected: {rendered}"
            );
            assert!(!read_called.load(Ordering::SeqCst));
            assert!(!write_called.load(Ordering::SeqCst));

            // An in-workspace link is NOT rejected and the read delegate runs.
            let inside = format!("{ws_str}/in/ok");
            let (rendered, read_called, _write_called) =
                run_case(ws.path(), tool, &inside, &format!("sess-{tool}-in")).await;
            assert!(
                !rendered.to_lowercase().contains("out of scope"),
                "[{tool} in] in-workspace link must not be rejected: {rendered}"
            );
            assert!(
                read_called.load(Ordering::SeqCst),
                "[{tool} in] read delegate must have run: {rendered}"
            );
        }
    }

    fn env_of(
        pairs: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| std::ffi::OsString::from(*v))
        }
    }

    #[test]
    fn a_relative_gait_dir_never_puts_a_relative_path_in_the_deny_env() {
        let value =
            hand_identity_deny_env(Path::new("relative-gait"), env_of(&[("HOME", "/h")])).unwrap();
        for part in value.split(':') {
            assert!(Path::new(part).is_absolute(), "{value}");
        }
    }

    #[test]
    fn a_relative_identity_dir_never_reaches_the_deny_env() {
        let err = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[("GAIT_IDENTITY_DIR", "rel-identity"), ("HOME", "/h")]),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("absolute path"), "{err:#}");
    }

    #[test]
    fn hand_deny_env_covers_machine_dir_without_gait_identity_dir() {
        let value = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[("MACHINE_IDENTITY_DIR", "/m/mi"), ("HOME", "/h")]),
        )
        .unwrap();
        let parts: Vec<&str> = value.split(':').collect();
        assert_eq!(parts, vec!["/g/identity", "/g/identity-root", "/m/mi"]);
    }

    #[test]
    fn hand_deny_env_uses_the_default_machine_dir_and_the_handed_identity_dir() {
        let value = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[("GAIT_IDENTITY_DIR", "/agents/a"), ("HOME", "/h")]),
        )
        .unwrap();
        let parts: Vec<&str> = value.split(':').collect();
        assert_eq!(parts, vec!["/agents/a", "/h/.local/share/machine-identity"]);
    }

    #[test]
    fn hand_deny_env_with_nothing_set_and_no_identity_is_ok_without_a_machine_entry() {
        let gait = tempfile::TempDir::new().unwrap();
        let value = hand_identity_deny_env(gait.path(), env_of(&[])).unwrap();
        let g = gait.path();
        let parts: Vec<String> = value.split(':').map(str::to_owned).collect();
        assert_eq!(
            parts,
            vec![
                g.join("identity").to_string_lossy().into_owned(),
                g.join("identity-root").to_string_lossy().into_owned()
            ]
        );
    }

    #[test]
    fn hand_deny_env_skips_a_colon_machine_path_that_does_not_exist_when_identity_is_unused() {
        let gait = tempfile::TempDir::new().unwrap();
        let value = hand_identity_deny_env(
            gait.path(),
            env_of(&[
                ("MACHINE_IDENTITY_DIR", "/nonexistent/m/a:b"),
                ("HOME", "/h"),
            ]),
        )
        .unwrap();
        assert!(!value.contains("a:b"), "{value}");
    }

    #[test]
    fn hand_deny_env_refuses_an_existing_colon_machine_dir_even_when_identity_is_unused() {
        let gait = tempfile::TempDir::new().unwrap();
        let base = tempfile::TempDir::new().unwrap();
        let machine = base.path().join("a:b");
        std::fs::create_dir(&machine).unwrap();
        let var =
            move |k: &str| (k == "MACHINE_IDENTITY_DIR").then(|| machine.clone().into_os_string());
        let err = hand_identity_deny_env(gait.path(), var).unwrap_err();
        assert!(format!("{err:#}").contains("':'"), "{err:#}");
    }

    #[test]
    fn hand_deny_env_treats_identity_root_or_an_empty_identity_dir_var_correctly() {
        let gait = tempfile::TempDir::new().unwrap();
        // Empty GAIT_IDENTITY_DIR is not "in use": no identity dirs, no machine dir => Ok.
        assert!(hand_identity_deny_env(gait.path(), env_of(&[("GAIT_IDENTITY_DIR", "")])).is_ok());
        std::fs::create_dir(gait.path().join("identity-root")).unwrap();
        assert!(hand_identity_deny_env(gait.path(), env_of(&[])).is_err());
    }

    #[test]
    fn hand_deny_env_refuses_a_path_the_colon_list_cannot_carry() {
        let err = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[
                ("GAIT_IDENTITY_DIR", "/agents/a"),
                ("MACHINE_IDENTITY_DIR", "/m/a:b"),
                ("HOME", "/h"),
            ]),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("':'"), "{err:#}");
    }

    #[test]
    fn hand_deny_env_fails_closed_when_an_identity_dir_exists_and_machine_dir_is_not_computable() {
        let gait = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(gait.path().join("identity")).unwrap();
        let err = hand_identity_deny_env(gait.path(), env_of(&[])).unwrap_err();
        assert!(
            format!("{err:#}").contains("machine identity directory"),
            "{err:#}"
        );
    }

    #[test]
    fn hand_deny_env_fails_closed_when_the_machine_dir_is_not_computable() {
        let err = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[("GAIT_IDENTITY_DIR", "/agents/a")]),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("machine identity directory"),
            "{err:#}"
        );
    }

    #[test]
    fn hand_deny_env_colon_path_failure_is_the_typed_variant() {
        let err: anyhow::Error = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[
                ("GAIT_IDENTITY_DIR", "/agents/a"),
                ("MACHINE_IDENTITY_DIR", "/m/a:b"),
                ("HOME", "/h"),
            ]),
        )
        .unwrap_err()
        .into();
        assert!(
            matches!(
                err.downcast_ref::<HandDenyError>(),
                Some(HandDenyError::ColonPath { path }) if path == Path::new("/m/a:b")
            ),
            "{err:#}"
        );
    }

    #[test]
    fn hand_deny_env_unresolved_machine_dir_is_the_typed_variant() {
        let err: anyhow::Error = hand_identity_deny_env(
            Path::new("/g"),
            env_of(&[("GAIT_IDENTITY_DIR", "/agents/a")]),
        )
        .unwrap_err()
        .into();
        assert!(
            matches!(
                err.downcast_ref::<HandDenyError>(),
                Some(HandDenyError::MachineDirUnresolved(_))
            ),
            "{err:#}"
        );
    }

    /// Stands in for the gait binary: keeps what the spine hands a foreground
    /// hand, and refuses every supervisor, whose records the spine has already
    /// written by then.
    #[cfg(target_os = "linux")]
    fn recording_exe(dir: &Path) -> std::path::PathBuf {
        let exe = dir.join("gait");
        let script = "#!/bin/sh\nd=$(dirname \"$0\")\n\
            if [ \"$1\" = __run-tool ]; then printf '%s\\n' \"$@\" > \"$d/hand.argv\"; cat > \"$d/hand.impulse\"\n\
            else : > \"$d/supervised\"; echo '{\"error\":\"fake supervisor\"}'; fi\n";
        crate::write_executable::write_executable(&exe, script);
        exe
    }

    #[cfg(target_os = "linux")]
    async fn shell_call(
        ws: &Path,
        session: &str,
        exe: &Path,
        cfg: &crate::config::SandboxConfig,
        args: serde_json::Value,
    ) -> Feedback {
        let impulse = Impulse {
            tool: "shell".into(),
            args: Some(serde_json::from_value(args).unwrap()),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Spool as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        run_tool_as_spine(
            impulse,
            cfg,
            &[],
            ws,
            ws,
            session,
            true,
            false,
            exe,
            crate::process::establish(None),
            None,
        )
        .await
    }

    #[cfg(target_os = "linux")]
    fn supervise_dirs(ws: &Path, session: &str) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(ws.join("supervise").join(session))
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    }

    /// The scope with the parts that are new on every call blanked.
    #[cfg(target_os = "linux")]
    fn comparable(impulse: &Impulse) -> Scope {
        let blank = |path: &String| {
            let mut previous = "";
            path.split('/')
                .map(|part| {
                    let id = part.len() >= 32 || previous == "tools";
                    previous = part;
                    if id {
                        "*"
                    } else {
                        part
                    }
                })
                .collect::<Vec<_>>()
                .join("/")
        };
        let mut scope = impulse.requested.clone().unwrap();
        scope.readable = scope.readable.iter().map(blank).collect();
        scope.writable = scope.writable.iter().map(blank).collect();
        scope
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detached_and_foreground_scopes_are_identical() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let outside = tempfile::TempDir::new().unwrap();
        let granted = |grants: &[&str]| {
            serde_json::json!({
                "network": "*",
                "shell_whitelist": [{"pattern": "echo *", "grants": grants}],
            })
        };
        let cases = [
            ("default", serde_json::json!({}), "echo a", false),
            (
                "network in config only",
                serde_json::json!({"network": "*"}),
                "echo a",
                false,
            ),
            (
                "network override off",
                serde_json::json!({"network": "*", "tools": {"shell": {"network": false}}}),
                "echo a",
                false,
            ),
            (
                "network override on",
                serde_json::json!({"network": "*", "tools": {"shell": {"network": true}}}),
                "echo a",
                false,
            ),
            (
                "writes override off",
                serde_json::json!({"tools": {"shell": {"writes": false}}}),
                "echo a",
                false,
            ),
            ("network grant", granted(&["network"]), "echo a", false),
            (
                "grant and a pipe",
                granted(&["network"]),
                "echo a | cat",
                false,
            ),
            ("unsandbox grant", granted(&["unsandbox"]), "echo a", false),
            (
                "sockets and bind",
                granted(&["sockets", "bind"]),
                "echo a",
                false,
            ),
            ("session unlock", serde_json::json!({}), "echo a", true),
        ];
        for (case, cfg, cmd, unlock) in cases {
            let cfg: crate::config::SandboxConfig = serde_json::from_value(cfg).unwrap();
            let ws = tempfile::TempDir::new().unwrap();
            let bin = tempfile::TempDir::new().unwrap();
            let exe = recording_exe(bin.path());
            let session = "sess-same-scope";
            std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session))
                .unwrap();
            if unlock {
                seed_shell_unlock(
                    ws.path(),
                    session,
                    outside.path(),
                    "write",
                    UnlockScope::Session,
                );
            }

            let args = serde_json::json!({"cmd": cmd, "reason": "scope"});
            shell_call(ws.path(), session, &exe, &cfg, args).await;
            // A string, as a model that quotes its booleans sends it.
            let args = serde_json::json!({"cmd": cmd, "reason": "scope", "detached": "true"});
            shell_call(ws.path(), session, &exe, &cfg, args).await;

            let hand = Impulse::decode(
                std::fs::read(bin.path().join("hand.impulse"))
                    .unwrap()
                    .as_slice(),
            )
            .unwrap();
            let argv = std::fs::read_to_string(bin.path().join("hand.argv")).unwrap();
            let flag = |name: &str| argv.lines().skip_while(|l| *l != name).nth(1) == Some("true");
            let runs = supervise_dirs(ws.path(), session);
            assert_eq!(runs.len(), 1, "{case}: one request record");
            let detached = Impulse::decode(
                std::fs::read(runs[0].join(crate::session::supervise_dir::IMPULSE_FILE))
                    .unwrap()
                    .as_slice(),
            )
            .unwrap();
            let request: crate::session::supervise_dir::SuperviseRequest = serde_json::from_slice(
                &std::fs::read(runs[0].join(crate::session::supervise_dir::REQUEST_FILE)).unwrap(),
            )
            .unwrap();

            assert_eq!(comparable(&detached), comparable(&hand), "{case}");
            assert_eq!(request.seal, flag("--seal"), "{case}");
            assert_eq!(request.unix_connect, flag("--unix-connect"), "{case}");
            let tmpdir = request.tmpdir.to_string_lossy().into_owned();
            let scope = detached.requested.unwrap();
            assert!(scope.readable.contains(&tmpdir), "{case}: {scope:?}");
            assert!(scope.writable.contains(&tmpdir), "{case}: {scope:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_detached_call_with_a_bad_or_taken_name_starts_no_supervisor() {
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "sess-names";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        crate::session::processes::append_start(
            ws.path(),
            &crate::proto::gait::log::v1::ProcessStart {
                name: "taken".into(),
                pid: std::process::id() as i32,
                started_at: 1,
                session: session.into(),
                ..Default::default()
            },
        )
        .unwrap();
        let cfg = crate::config::SandboxConfig::default();

        for name in ["../x", ".x", "a/b", "taken"] {
            let args = serde_json::json!({
                "cmd": "echo a", "reason": "name", "detached": true, "name": name
            });
            let feedback = shell_call(ws.path(), session, &exe, &cfg, args).await;
            let text = match feedback.result.as_ref().and_then(|v| v.kind.as_ref()) {
                Some(pbjson_types::value::Kind::StringValue(text)) => text,
                _ => panic!("{name}: not refused: {feedback:?}"),
            };
            assert!(text.contains(name), "{name}: {text}");
        }
        assert!(!bin.path().join("supervised").exists());
        assert!(supervise_dirs(ws.path(), session).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn command_impulse_gets_the_shell_scope_and_whitelist() {
        let cfg: crate::config::SandboxConfig = serde_json::from_value(serde_json::json!({
            "shell_whitelist": [{"pattern": "echo *", "grants": ["unsandbox"]}]
        }))
        .unwrap();
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "s";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let canonical = ws.path().canonicalize().unwrap();

        let configured = [
            ConfiguredCommand::Tool {
                cmd: "echo a".into(),
                cwd: "codebase",
            },
            ConfiguredCommand::Tool {
                cmd: "true".into(),
                cwd: "codebase",
            },
        ];
        for (cmd, seal) in [("echo a", false), ("true", true)] {
            let impulse = Impulse {
                tool: crate::tools::command::COMMAND_TOOL.into(),
                args: Some(
                    serde_json::from_value(serde_json::json!({
                        "cmd": cmd, "cwd": "codebase", "env": {}
                    }))
                    .unwrap(),
                ),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            // The fake exe sends no reply: the Feedback is an error, ignored here.
            let _ = run_tool_as_spine(
                impulse,
                &cfg,
                &configured,
                ws.path(),
                ws.path(),
                session,
                true,
                false,
                &exe,
                crate::process::establish(None),
                None,
            )
            .await;

            let argv = std::fs::read_to_string(bin.path().join("hand.argv")).unwrap();
            let sealed = argv.lines().skip_while(|l| *l != "--seal").nth(1) == Some("true");
            assert_eq!(sealed, seal, "{cmd}: {argv}");
            if cmd == "echo a" {
                let hand = Impulse::decode(
                    std::fs::read(bin.path().join("hand.impulse"))
                        .unwrap()
                        .as_slice(),
                )
                .unwrap();
                let scope = hand.requested.unwrap();
                assert!(
                    scope
                        .writable
                        .contains(&canonical.to_string_lossy().into_owned()),
                    "{scope:?}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hook_impulse_is_scoped_by_the_hooks_section_not_the_whitelist() {
        let cfg: crate::config::SandboxConfig = serde_json::from_value(serde_json::json!({
            "shell_whitelist": [{"pattern": "echo *", "grants": ["unsandbox"]}],
            "hooks": {"writes": false}
        }))
        .unwrap();
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "s";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let canonical = ws.path().canonicalize().unwrap();
        let hooks = [ConfiguredCommand::Hook {
            run: "echo a".into(),
        }];

        let impulse = Impulse {
            tool: crate::tools::command::HOOK_TOOL.into(),
            args: Some(
                serde_json::from_value(serde_json::json!({
                    "cmd": "echo a", "cwd": "codebase", "env": {}
                }))
                .unwrap(),
            ),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        // The fake exe sends no reply: the Feedback is an error, ignored here.
        let _ = run_tool_as_spine(
            impulse,
            &cfg,
            &hooks,
            ws.path(),
            ws.path(),
            session,
            true,
            false,
            &exe,
            crate::process::establish(None),
            None,
        )
        .await;

        let argv = std::fs::read_to_string(bin.path().join("hand.argv")).unwrap();
        let sealed = argv.lines().skip_while(|l| *l != "--seal").nth(1) == Some("true");
        assert!(sealed, "{argv}");
        let hand = Impulse::decode(
            std::fs::read(bin.path().join("hand.impulse"))
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        let scope = hand.requested.unwrap();
        assert!(
            !scope
                .writable
                .contains(&canonical.to_string_lossy().into_owned()),
            "{scope:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unconfigured_hook_command_is_refused() {
        let cfg: crate::config::SandboxConfig =
            serde_json::from_value(serde_json::json!({"hooks": {"unsandboxed": true}})).unwrap();
        let hooks = [ConfiguredCommand::Hook {
            run: "echo a".into(),
        }];
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "s";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();

        for cmd in ["echo b", "echo a; echo b", "echo a"] {
            let impulse = Impulse {
                tool: crate::tools::command::HOOK_TOOL.into(),
                args: Some(
                    serde_json::from_value(serde_json::json!({
                        "cmd": cmd, "cwd": "codebase", "env": {}
                    }))
                    .unwrap(),
                ),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            // The last case: no configured hook at all, so even `echo a` is refused.
            let empty: [ConfiguredCommand; 0] = [];
            let hooks: &[ConfiguredCommand] = if cmd == "echo a" { &empty } else { &hooks };
            let feedback = run_tool_as_spine(
                impulse,
                &cfg,
                hooks,
                ws.path(),
                ws.path(),
                session,
                true,
                false,
                &exe,
                crate::process::establish(None),
                None,
            )
            .await;
            let text = match feedback.result.as_ref().and_then(|v| v.kind.as_ref()) {
                Some(pbjson_types::value::Kind::StringValue(text)) => text.clone(),
                other => panic!("{cmd}: not refused as a string: {other:?}"),
            };
            assert_eq!(
                text, "[gait] hook refused: the command is not listed under hooks in gait.jsonc.",
                "{cmd}: {text}"
            );
            assert!(
                !bin.path().join("hand.argv").exists(),
                "{cmd}: the stub hand ran for a refused hook"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_command_that_is_not_a_configured_tool_is_refused() {
        let cfg: crate::config::SandboxConfig = serde_json::from_value(serde_json::json!({
            "shell_whitelist": [{"pattern": "echo *", "grants": ["unsandbox"]}]
        }))
        .unwrap();
        let configured = [ConfiguredCommand::Tool {
            cmd: "echo a".into(),
            cwd: "codebase",
        }];
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "s";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();

        for (cmd, cwd, refused) in [
            ("echo b", "codebase", true),
            ("echo a", "workspace", true),
            ("echo a", "codebase", false),
        ] {
            let impulse = Impulse {
                tool: crate::tools::command::COMMAND_TOOL.into(),
                args: Some(
                    serde_json::from_value(serde_json::json!({
                        "cmd": cmd, "cwd": cwd, "env": {}
                    }))
                    .unwrap(),
                ),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            // The fake exe sends no reply: an allowed call's Feedback is an error, ignored here.
            let feedback = run_tool_as_spine(
                impulse,
                &cfg,
                &configured,
                ws.path(),
                ws.path(),
                session,
                true,
                false,
                &exe,
                crate::process::establish(None),
                None,
            )
            .await;
            let rendered = serde_json::to_string(&feedback.result).unwrap();
            assert_eq!(
                rendered.contains("custom tool refused"),
                refused,
                "{cmd} in {cwd}: {rendered}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_hook_gets_no_unlock_grants() {
        use crate::proto::gait::log::v1::Scope as UnlockScope;
        let cfg: crate::config::SandboxConfig =
            serde_json::from_value(serde_json::json!({"hooks": {"unsandboxed": true}})).unwrap();
        let hooks = [ConfiguredCommand::Hook {
            run: "echo a".into(),
        }];
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "s";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let granted = outside.path().join("granted.txt");
        std::fs::write(&granted, "x").unwrap();
        seed_shell_unlock(
            ws.path(),
            session,
            outside.path(),
            "write",
            UnlockScope::Session,
        );

        let impulse = Impulse {
            tool: crate::tools::command::HOOK_TOOL.into(),
            args: Some(
                serde_json::from_value(serde_json::json!({
                    "cmd": "echo a", "cwd": "codebase", "env": {}
                }))
                .unwrap(),
            ),
            requested: None,
            prefetch: None,
            output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        // The fake exe sends no reply: the Feedback is an error, ignored here.
        let _ = run_tool_as_spine(
            impulse,
            &cfg,
            &hooks,
            ws.path(),
            ws.path(),
            session,
            true,
            false,
            &exe,
            crate::process::establish(None),
            None,
        )
        .await;

        let hand = Impulse::decode(
            std::fs::read(bin.path().join("hand.impulse"))
                .unwrap()
                .as_slice(),
        )
        .unwrap();
        let scope = hand.requested.unwrap();
        // The unlock is seeded for the directory `outside.path()`; assert on
        // that seeded path (and its canonical form), plus a prefix match so a
        // scope entry anywhere under it also fails the test. Asserting only on
        // `granted` would pass even without the HOOK_TOOL exclusion, since the
        // grant would then hold the directory path, not the file path.
        let granted_str = outside.path().to_string_lossy().into_owned();
        let canonical_str = granted
            .canonicalize()
            .unwrap()
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            !scope
                .writable
                .iter()
                .any(|p| p == &granted_str || p == &canonical_str || p.starts_with(&granted_str)),
            "the hook scope must not carry the unlock grant: {scope:?}"
        );
        assert!(
            !scope
                .readable
                .iter()
                .any(|p| p == &granted_str || p == &canonical_str || p.starts_with(&granted_str)),
            "the hook scope must not carry the unlock grant: {scope:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unsandboxed_hooks_run_unsealed() {
        let cfg: crate::config::SandboxConfig =
            serde_json::from_value(serde_json::json!({"hooks": {"unsandboxed": true}})).unwrap();
        let configured = [
            ConfiguredCommand::Hook {
                run: "echo a".into(),
            },
            ConfiguredCommand::Tool {
                cmd: "echo a".into(),
                cwd: "codebase",
            },
        ];
        let ws = tempfile::TempDir::new().unwrap();
        let bin = tempfile::TempDir::new().unwrap();
        let exe = recording_exe(bin.path());
        let session = "s";
        std::fs::create_dir_all(crate::session::live::worktree_dir(ws.path(), session)).unwrap();

        let cases = [
            (crate::tools::command::HOOK_TOOL, "echo a", false),
            (crate::tools::command::COMMAND_TOOL, "echo a", true),
        ];
        for (tool, cmd, seal) in cases {
            let impulse = Impulse {
                tool: tool.into(),
                args: Some(
                    serde_json::from_value(serde_json::json!({
                        "cmd": cmd, "cwd": "codebase", "env": {}
                    }))
                    .unwrap(),
                ),
                requested: None,
                prefetch: None,
                output_capture_mode: ProtoOutputCaptureMode::Returned as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            // The fake exe sends no reply: the Feedback is an error, ignored here.
            let _ = run_tool_as_spine(
                impulse,
                &cfg,
                &configured,
                ws.path(),
                ws.path(),
                session,
                true,
                false,
                &exe,
                crate::process::establish(None),
                None,
            )
            .await;

            let argv = std::fs::read_to_string(bin.path().join("hand.argv")).unwrap();
            let sealed = argv.lines().skip_while(|l| *l != "--seal").nth(1) == Some("true");
            assert_eq!(sealed, seal, "{tool} {cmd}: {argv}");
        }
    }
}

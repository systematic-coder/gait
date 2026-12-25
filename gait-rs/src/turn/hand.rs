//! Hand runtime: the sealed, per-tool-call executor process.
//!
//! The hand is spawned by the spine (`gait __run-tool`), reads one binary
//! `Impulse` on stdin, applies the per-call Seatbelt/Landlock seal based on
//! the `Impulse.requested` scope, runs the requested tool against a buffering
//! `Recorder`, writes a binary `Feedback` on stdout, exits.
//!
//! For a detached shell command (`--detached-log`) it writes its response once
//! sealed and then becomes the command, so the hand's pid is the command's.
//!
//! This is the Phase 2a subprocess boundary between the brain (turn loop) and
//! a sealed hand. Wire encoding is binary protobuf (prost `encode_to_vec` /
//! `decode`).

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use prost::Message as _;

use super::denial_hint::{denial_scan_text, first_denied_line_dimension};
use super::unlock_key;
use crate::git::Repos;
use crate::proto::gait::log::v1::SandboxUnlockItem;
use crate::proto::Recorder;
use crate::sandbox::{DenyPaths, NetworkPolicy, SandboxScope};
use crate::tools::fs_backend::{BufferedFs, FsBackend, LocalFs};
use crate::tools::{builtin_tools, ToolCtx, ToolError};
use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, Feedback, HandError, HandResponse, Impulse,
    OutputCaptureMode as ProtoOutputCaptureMode,
};

// ── respond helpers ───────────────────────────────────────────────────────────

/// A detached hand that runs nothing exits with this, so that whoever waits
/// for the command never reads a refusal as its success.
const DETACHED_REFUSED_EXIT: i32 = 126;
/// The sealed hand could not become the command.
#[cfg(unix)]
const DETACHED_EXEC_FAILED_EXIT: i32 = 127;

/// Encode one `HandResponse` to stdout. Every hand outcome goes through here —
/// there is no other reply channel.
fn write_response(outcome: hand_response::Outcome) {
    let resp = HandResponse {
        outcome: Some(outcome),
    };
    let bytes = resp.encode_to_vec();
    let written = std::io::Write::write_all(&mut std::io::stdout(), &bytes)
        .and_then(|()| std::io::Write::flush(&mut std::io::stdout()));
    if let Err(e) = written {
        // stdout is gone — nothing more we can do; the spine's crash fallback handles it.
        // stderr may be closed too (the reader process is gone), so ignore any write failure.
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("[hand] stdout write failed: {e}\n"),
        );
        crate::trace::exit(1);
    }
}

/// Write the response and exit.
fn respond(outcome: hand_response::Outcome, code: i32) -> ! {
    write_response(outcome);
    crate::trace::exit(code);
}

/// Write the response, then become `command`. Its streams replace the hand's,
/// which closes the reply pipe: the reader gets the response and end of file
/// while the command runs.
#[cfg(unix)]
fn respond_and_become(outcome: hand_response::Outcome, detached: Detached) -> ! {
    use std::os::unix::process::CommandExt as _;
    let Detached {
        mut command,
        mut log,
    } = detached;
    write_response(outcome);
    // Returns only on failure, after the response said the command starts.
    let error = command.exec();
    let _ = std::io::Write::write_fmt(&mut log, format_args!("gait: could not run sh: {error}\n"));
    std::process::exit(DETACHED_EXEC_FAILED_EXIT);
}

fn err_outcome(msg: impl std::fmt::Display) -> hand_response::Outcome {
    hand_response::Outcome::Error(HandError {
        message: msg.to_string(),
    })
}

/// Failure message when a `~` deny entry cannot be expanded: the tool call
/// was not run and the hand fails closed.
fn deny_home_unresolved_message(
    err: &gait_sandbox::sandbox::ceiling::DenyHomeUnresolved,
) -> String {
    format!(
        "error[deny_home_unresolved]: {}. This tool call was not run. \
         Do not retry it; tell the user to set HOME to an absolute path.",
        err
    )
}

/// Failure message when a present `gait.jsonc` cannot be loaded: the tool call
/// was not run and the hand fails closed.
fn config_invalid_message(err: &anyhow::Error) -> String {
    format!(
        "error[{}]: {}. This tool call was not run. Do not retry it; tell the user to fix the file.",
        coded_error::facts_anyhow(err).code,
        err
    )
}

// ── sigterm guard ─────────────────────────────────────────────────────────────

/// On a teardown SIGTERM (sent by `Containment::stop` before its 300ms→SIGKILL
/// escalation), SIGKILL the in-flight command's subtree so an own-process-group
/// command isn't orphaned, then exit. No-op-ish if no command is running.
#[cfg(unix)]
fn install_sigterm_guard() {
    use tokio::signal::unix::{signal, SignalKind};
    if let Ok(mut term) = signal(SignalKind::terminate()) {
        tokio::spawn(async move {
            term.recv().await;
            crate::process::scope::kill_active();
            std::process::exit(143);
        });
    }
}

// ── HandConfig ────────────────────────────────────────────────────────────────

/// Configuration extracted from CLI args, passed to `run_hand`.
/// Defined in core so `run_hand` doesn't depend on clap or gait-cli.
#[derive(Debug, Clone)]
pub struct HandConfig {
    pub gait_dir: PathBuf,
    pub codebase: PathBuf,
    pub session: String,
    pub tool: String,
    pub output_spool: Option<PathBuf>,
    /// When false, skip platform_sandbox().apply() and use NoopSandbox instead.
    /// Set by the spine based on the per-turn sandbox engagement flag.
    pub seal: bool,
    /// When true, the hand's connect deny is dropped for this call only (the
    /// `sockets` whitelist grant, read by the spine off the raw grant strings).
    /// Never comes from the wire's scope.
    pub unix_connect: bool,
    /// Set for a detached shell command: the new file its output goes to.
    pub detached_log: Option<PathBuf>,
}

/// A sealed detached command, ready for the hand to become it.
struct Detached {
    command: std::process::Command,
    log: File,
}

/// How a hand ends.
enum HandEnd {
    Respond(hand_response::Outcome),
    Become(hand_response::Outcome, Detached),
}

impl From<hand_response::Outcome> for HandEnd {
    fn from(outcome: hand_response::Outcome) -> Self {
        HandEnd::Respond(outcome)
    }
}

// ── run_hand ──────────────────────────────────────────────────────────────────

/// Per-call phase timing (debug aid, `GAIT_TOOL_TIMING=1`): one Instant per
/// hand process, first read initializes it at `run_hand` entry.
fn hand_t0() -> &'static std::time::Instant {
    use std::sync::OnceLock;
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now)
}

/// Wall clock in unix milliseconds (the event stream's `ts` unit), so the
/// spine can line the hand's phase marks up against toolCall/toolResult.
fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

macro_rules! tmark {
    ($what:expr) => {
        if std::env::var("GAIT_TOOL_TIMING").is_ok() {
            crate::err_line!(
                "[timing] hand {} {} ms t={}",
                $what,
                hand_t0().elapsed().as_millis(),
                now_ms()
            );
        }
    };
}

/// The hand's entry point. Called by `cmd_run_tool` in gait-cli after arg parsing.
///
/// 1. Read binary `Impulse` from stdin.
/// 2. Build `SandboxScope` from `Impulse.requested` and apply the seal.
/// 3. Run the requested tool against a buffering `Recorder`.
/// 4. Write binary `Feedback` on stdout.
///
/// With `detached_log`, step 3 is instead: write the response and become the
/// command.
pub async fn run_hand(config: HandConfig) {
    #[cfg(unix)]
    install_sigterm_guard();
    // The body finishes (closing the hand's span) before `respond` exits the
    // process, so the span is exported.
    // The hand's span and exporter start inside `hand_body`, after the seal.
    tmark!("start");
    let refused = if config.detached_log.is_some() {
        DETACHED_REFUSED_EXIT
    } else {
        0
    };
    match hand_body(config).await {
        HandEnd::Respond(outcome) => respond(outcome, refused),
        #[cfg(unix)]
        HandEnd::Become(outcome, detached) => respond_and_become(outcome, detached),
        #[cfg(not(unix))]
        HandEnd::Become(..) => respond(
            err_outcome("a detached command needs a unix system"),
            refused,
        ),
    }
}

async fn hand_body(config: HandConfig) -> HandEnd {
    // Read binary Impulse from stdin.
    let mut buf = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut buf) {
        return err_outcome(format!("stdin read failed: {e}")).into();
    }
    let impulse = match Impulse::decode(buf.as_slice()) {
        Ok(r) => r,
        Err(e) => return err_outcome(format!("bad Impulse: {e}")).into(),
    };
    let declared_output_mode = match ProtoOutputCaptureMode::try_from(impulse.output_capture_mode) {
        Ok(ProtoOutputCaptureMode::Returned) => crate::types::OutputCaptureMode::Returned,
        Ok(ProtoOutputCaptureMode::Spool) => crate::types::OutputCaptureMode::Spool,
        Ok(ProtoOutputCaptureMode::Unspecified) | Err(_) => {
            return err_outcome("invalid or unspecified output capture mode").into()
        }
    };

    // Convert Impulse.args (Option<pbjson_types::Struct>) → serde_json::Value.
    // pbjson_types stores all numbers as f64, so integer fields come out as floats
    // (e.g. `limit: 3.0`). Coerce whole-number floats back to integers so serde
    // can deserialize them into u64/i64 fields without error.
    let args_json: serde_json::Value = {
        let raw = impulse
            .args
            .as_ref()
            .map(|s| {
                serde_json::to_value(s).unwrap_or(serde_json::Value::Object(Default::default()))
            })
            .unwrap_or(serde_json::Value::Object(Default::default()));
        crate::tools::coerce_int_params(raw)
    };

    // Loaded once, strictly: a present but unreadable or invalid gait.jsonc
    // fails the call closed. The deny fields and `require` both come from this
    // local config, never from the Impulse.
    let local_config = match gait_types::config::load_config_with(
        &config.gait_dir,
        gait_types::config::ConfigLoadPolicy::Strict,
    ) {
        Ok(c) => c,
        Err(e) => return err_outcome(config_invalid_message(&e)).into(),
    };
    tmark!("config_loaded");

    // Computed before ToolCtx so tools (the shell tool in particular) can check
    // a requested `cwd` against scope before committing to it, instead of only
    // finding out when the kernel seal later rejects the subprocess spawn.
    // Writes nothing, so it is safe to compute this early; the seal itself
    // still applies at the same point as before, below.
    let seal_scope = match build_scope_from_impulse(
        &impulse,
        &local_config,
        &config.gait_dir,
        &config.codebase,
        &config.session,
        config.unix_connect,
    ) {
        Ok(scope) => scope,
        Err(e) => return err_outcome(deny_home_unresolved_message(&e)).into(),
    };
    tmark!("seal_scope_built");

    if let Some(log) = config.detached_log.as_deref() {
        return become_detached(&config, &args_json, &local_config, &seal_scope, log);
    }

    let ctx = {
        let mut ctx = ToolCtx::new(
            config.codebase.clone(),
            config.gait_dir.clone(),
            config.session.clone(),
        )
        .with_scope(seal_scope.clone());
        ctx = ctx.with_config(&local_config);
        if let Some(path) = config.output_spool.clone() {
            ctx = ctx.with_output_spool(path);
        }
        ctx.fs = select_fs(&impulse); // BufferedFs (delegated) or LocalFs (disk)
                                      // Extract the network allowlist from the Impulse scope so webfetch
                                      // can enforce host-level filtering (the kernel SBPL allows all outbound
                                      // when Hosts mode is set — the app-level check closes the gap).
        if let Some(s) = impulse.requested.as_ref() {
            if let Some(n) = s.network.as_ref() {
                if let Ok(gait_proto::gait::sandbox::v1::network_scope::Mode::Hosts) =
                    gait_proto::gait::sandbox::v1::network_scope::Mode::try_from(n.mode)
                {
                    ctx = ctx.with_network_allowlist(n.hosts.clone());
                }
            }
        }
        ctx
    };
    let fs_handle = std::sync::Arc::clone(&ctx.fs);
    let supplied_output_mode = ctx.output_capture.mode();
    let mut tools = builtin_tools(ctx, vec![], vec![], vec![], Repos::production());
    if config.tool == crate::tools::command::COMMAND_TOOL
        || config.tool == crate::tools::command::HOOK_TOOL
    {
        tools.push(std::sync::Arc::new(crate::tools::command::CommandTool {
            codebase: config.codebase.clone(),
            gait_dir: config.gait_dir.clone(),
            session_id: config.session.clone(),
            command_telemetry: local_config.command_telemetry,
            name: if config.tool == crate::tools::command::HOOK_TOOL {
                crate::tools::command::HOOK_TOOL
            } else {
                crate::tools::command::COMMAND_TOOL
            },
        }));
    }
    let tool = match tools.iter().find(|t| t.name() == config.tool) {
        Some(t) => t,
        None => return err_outcome(format!("unknown tool: {}", config.tool)).into(),
    };
    if tool.output_capture_mode() != declared_output_mode
        || declared_output_mode != supplied_output_mode
    {
        return err_outcome(format!(
            "output capture mismatch for {}: tool declares {:?}, impulse declares {:?}, hand received {:?}",
            config.tool,
            tool.output_capture_mode(),
            declared_output_mode,
            supplied_output_mode
        )).into();
    }

    // Schema-guided coercion (string -> scalar, float -> int) needs the tool's
    // parameters schema, so it lives here, after the tool is resolved.
    let args_json = crate::tools::coerce_scalar_params(args_json, tool.parameters());

    // App-level deny-policy gate, check-before-serve: it covers only the read,
    // write and apply_patch tools, never `shell`. The kernel layer is separate:
    // on Linux the Landlock planner carves the deny paths out of the grants,
    // and on macOS the Seatbelt profile emits `deny` subpath rules (sandbox.rs
    // `build_sbpl`), checked at open time.
    let proactive_denial =
        classify_proactive_denial(&config.tool, &impulse, &config.codebase, &seal_scope);

    let rec = Recorder::buffering();

    // Landlock grants rules only to paths that exist when the seal is applied, so
    // the gait dir's write allows are created first (see `precreate_write_allows`).
    if config.seal {
        precreate_write_allows(&config.gait_dir, &config.session);
    }
    tmark!("precreate_write_allows");

    // Apply the seal BEFORE any tool I/O.
    let seal_status = match seal(config.seal, &local_config, &seal_scope) {
        Ok(status) => status,
        Err(required) => return err_outcome(required).into(),
    };

    // Start telemetry only now: its exporter threads begin life under the seal
    // (a thread created before it would stay unconfined), so spans reach the
    // collector only if the seal's network policy allows it.
    crate::telemetry::init_deferred();
    tmark!("init_deferred");
    let span = crate::trace::hand_span(&config.tool, &config.session);

    record_sandbox_applied(&rec, &seal_status, &seal_scope);

    let mut execute_failed = false;
    let mut script_error: Option<String> = None;
    let mut result_json = if let Some(denial) = &proactive_denial {
        // Do NOT call tool.execute() — the whole point of check-before-serve is
        // that a denied path's content never reaches gait's own code, let alone
        // the model. No disk I/O happens for this call at all.
        serde_json::Value::String(denial_message(denial))
    } else {
        match crate::trace::within(span.clone(), tool.execute(args_json, &rec)).await {
            Ok(v) => v,
            Err(ToolError::Failed { model, error }) => {
                script_error = Some(error);
                model
            }
            Err(e) => {
                execute_failed = true;
                serde_json::Value::String(e.model_text(tool.name()))
            }
        }
    };
    tmark!("tool_executed");

    if config.tool == crate::tools::command::HOOK_TOOL && config.seal {
        name_hook_setting(&mut result_json);
    }

    // Phase 2c Task 6: detect kernel-level permission denial from sealed `shell`
    // commands. Scan the combined output for POSIX error strings that indicate
    // EACCES or EPERM. Best-effort — false positives are low-harm in supervised
    // mode (the user sees an unlock prompt they can decline).
    //
    // Output source: in production the shell tool runs in spool mode, so
    // `result_json["output"]` is only the `[exit N] [cwd: ..]` line — stdout
    // and stderr live in the spool file named by `config.output_spool`. When
    // a spool is configured AND the exit code is non-zero, scan the LAST
    // 16 KiB of the spool file instead; a failed read simply means no claim
    // (the error is dropped, never stringified into the model text).
    let scanned_output = denial_scan_text(&result_json, config.output_spool.as_deref());
    let output_str = scanned_output.as_str();

    let fs_signature = super::denial_hint::FILESYSTEM_DENIAL_SIGNATURES
        .iter()
        .find(|sig| output_str.contains(*sig));

    let network_denied = impulse
        .requested
        .as_ref()
        .and_then(|s| s.network.as_ref())
        .map(|n| n.mode == gait_proto::gait::sandbox::v1::network_scope::Mode::Deny as i32)
        .unwrap_or(true);
    let shell_cmd = impulse
        .args
        .as_ref()
        .and_then(|s| s.fields.get("cmd"))
        .and_then(|v| match &v.kind {
            Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_default();
    let network_signature = if network_denied {
        super::denial_hint::NETWORK_DENIAL_SIGNATURES
            .iter()
            .find(|sig| output_str.contains(*sig))
    } else {
        None
    };
    let shell_cwd = impulse
        .args
        .as_ref()
        .and_then(|s| s.fields.get("cwd"))
        .and_then(|v| match &v.kind {
            Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.clone()),
            _ => None,
        })
        .map(PathBuf::from)
        .unwrap_or_else(|| config.codebase.clone());
    // The unlock item names the block when the output names one path: the
    // grant is that path (or its parent, see `grant_resource`), the dimension
    // is the operation's, and the config key is where the user would add it.
    // A block the scope already covers offers no unlock. Without a named path
    // the item keeps the unnamed `(shell)` resource and no config key.
    let denied: Option<SandboxUnlockItem> = if config.tool == "shell" && fs_signature.is_some() {
        let named = super::block_path::named_block(
            output_str,
            &shell_cmd,
            &config.codebase.join(&shell_cwd),
        );
        match named {
            Some(block) => super::block_path::unlock_target(&block, |p, d| {
                super::denial_hint::path_is_granted(p, &seal_scope, d)
            })
            .map(|target| SandboxUnlockItem {
                id: uuid::Uuid::new_v4().to_string(),
                tool_name: "shell".to_string(),
                resource: unlock_key(&config.codebase, &target.resource)
                    .to_string_lossy()
                    .into_owned(),
                dimension: target.dimension.to_string(),
                preview: None,
                config_key: Some(target.config_key.to_string()),
                config_value: Some(target.resource.to_string_lossy().into_owned()),
                resources: vec![],
            }),
            None => Some(SandboxUnlockItem {
                id: uuid::Uuid::new_v4().to_string(),
                tool_name: "shell".to_string(),
                resource: "(shell)".to_string(),
                dimension: "write".to_string(),
                preview: None,
                config_key: None,
                config_value: None,
                resources: vec![],
            }),
        }
    } else {
        None
    };
    let sandbox_denied = if let Some(ref d) = proactive_denial {
        // read/write/apply_patch: this IS the deny policy firing (check-before-
        // serve, not react-after-fail) — matched_deny_pattern is always known
        // here, no error-text scanning needed.
        Some(crate::proto::gait::log::v1::SandboxDenied {
            tool_name: config.tool.clone(),
            resource: d.target.to_string_lossy().into_owned(),
            dimension: d.dimension.to_string(),
            matched_signature: String::new(),
            hint: None,
            matched_deny_pattern: Some(d.pattern.clone()),
        })
    } else if config.tool == "shell" && config.seal {
        // Precedence: (1) a claimable path, (2) network (existing hint), (3)
        // the old generic denial with no hint. Path claims use the seal scope:
        // classify_denial_by_path is the same deny owner the file tools use.
        super::denial_hint::classify_shell_denial(
            &super::denial_hint::denied_paths_in_output(output_str, &shell_cmd, &shell_cwd),
            &seal_scope,
            first_denied_line_dimension(output_str, &shell_cmd),
        )
        .map(|(path, rule)| {
            let dimension = first_denied_line_dimension(output_str, &shell_cmd);
            let hint = super::denial_hint::path_denial_hint(&path, dimension, &rule);
            let signature = super::denial_hint::FILESYSTEM_DENIAL_SIGNATURES
                .iter()
                .find(|sig| output_str.contains(**sig))
                .unwrap_or(&"Permission denied")
                .to_string();
            crate::proto::gait::log::v1::SandboxDenied {
                tool_name: "shell".to_string(),
                resource: path.to_string_lossy().into_owned(),
                dimension: dimension.to_string(),
                matched_signature: signature,
                hint: Some(hint),
                matched_deny_pattern: Some(rule),
            }
        })
        .or_else(|| {
            // Bind refusal: after a path claim, before network. Only when the
            // scope has local_bind false — with the switch on, the sandbox is
            // not the explanation for the port refusal.
            super::denial_hint::bind_denial_claim(output_str, &shell_cmd, seal_scope.local_bind)
                .map(|line| crate::proto::gait::log::v1::SandboxDenied {
                    tool_name: "shell".to_string(),
                    resource: shell_cmd.clone(),
                    dimension: "bind".to_string(),
                    matched_signature: super::denial_hint::BIND_DENIAL_SIGNATURES
                        .iter()
                        .find(|sig| line.contains(**sig))
                        .unwrap_or(&"Permission denied")
                        .to_string(),
                    hint: Some(super::denial_hint::bind_denial_hint()),
                    matched_deny_pattern: None,
                })
        })
        .or_else(|| {
            network_signature.map(|sig| crate::proto::gait::log::v1::SandboxDenied {
                tool_name: "shell".to_string(),
                resource: shell_cmd.clone(),
                dimension: "network".to_string(),
                matched_signature: (*sig).to_string(),
                hint: build_network_denial_hint(&shell_cmd, &impulse.shell_whitelist_patterns),
                matched_deny_pattern: None,
            })
        })
        .or_else(|| {
            // Connect refusal: the kernel answers a denied unix-socket connect
            // with the same EACCES text as a file write, so the command naming
            // a `sandbox.deny.connect` socket is what marks it as a connect.
            let sig = fs_signature?;
            let path = connect_denied_in_command(&shell_cmd, &seal_scope)?;
            let resource = path.to_string_lossy().into_owned();
            Some(crate::proto::gait::log::v1::SandboxDenied {
                tool_name: "shell".to_string(),
                resource: resource.clone(),
                dimension: "connect".to_string(),
                matched_signature: (*sig).to_string(),
                hint: None,
                matched_deny_pattern: Some(resource),
            })
        })
        .or_else(|| {
            fs_signature.map(|sig| crate::proto::gait::log::v1::SandboxDenied {
                tool_name: "shell".to_string(),
                resource: shell_cmd.clone(),
                dimension: "write".to_string(),
                matched_signature: (*sig).to_string(),
                hint: None,
                matched_deny_pattern: None,
            })
        })
    } else {
        None
    };

    // Return the raw tool value. The spine owns the single output-finalization
    // boundary: it archives ordinary values or validates the preallocated file
    // populated by streaming tools, then builds the bounded model preview.
    // Convert serde_json::Value → pbjson_types::Value for that hand→spine hop.
    let caller = crate::turn::tool_failure::caller_of(impulse.output_presentation);
    let failed = crate::turn::tool_failure::failed_flag(caller);
    let feedback_result = if script_error.is_some() && failed == Some(true) {
        serde_json::Value::String(script_error.clone().unwrap_or_default())
    } else {
        result_json.clone()
    };
    let result_proto: pbjson_types::Value = serde_json::from_value(feedback_result)
        .unwrap_or_else(|e| {
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!(
                    "[hand] result→proto conversion failed ({e}); returning null. raw: {result_json}\n"
                ),
            );
            pbjson_types::Value { kind: None }
        });

    let final_content = fs_handle
        .captured_write()
        .map(|b| String::from_utf8_lossy(&b).into_owned());

    let feedback = Feedback {
        result: Some(result_proto),
        events: rec.take_buffer(),
        denied,
        final_content,
        whitelist_match_items: vec![],
        sandbox_denied,
        is_error: if execute_failed || script_error.is_some() {
            failed
        } else {
            None
        },
    };
    hand_response::Outcome::Feedback(feedback).into()
}

/// Apply the seal when `engaged`. The hand enforces the kernel sandbox itself
/// — this is irreversible.
fn seal(
    engaged: bool,
    local_config: &gait_types::config::GaitConfig,
    scope: &SandboxScope,
) -> Result<crate::sandbox::SandboxStatus, SandboxRequired> {
    if !engaged {
        return Ok(crate::sandbox::SandboxStatus::Noop);
    }
    // The applier reads this to fail closed only when require demands it.
    crate::sandbox::set_sandbox_require(local_config.sandbox.require);
    let applied = crate::sandbox::platform_sandbox().apply(scope);
    tmark!("seal_applied");
    settle_seal(local_config.sandbox.require, applied)
}

/// Record the `SandboxApplied` event so the brain can log it.
fn record_sandbox_applied(
    rec: &Recorder,
    status: &crate::sandbox::SandboxStatus,
    scope: &SandboxScope,
) {
    let scope_paths: Vec<String> = scope
        .writable
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let (enforcement_str, reason) = match status {
        crate::sandbox::SandboxStatus::Active => ("active", None),
        crate::sandbox::SandboxStatus::ActiveWithNotes { notes } => {
            ("active", Some(notes.join("; ")))
        }
        crate::sandbox::SandboxStatus::Unavailable { reason } => {
            ("unavailable", Some(reason.clone()))
        }
        crate::sandbox::SandboxStatus::Noop => ("noop", None),
    };
    rec.record(crate::proto::events::sandbox_applied(
        enforcement_str,
        scope_paths,
        reason,
    ))
    .ok();
}

// ── detached ──────────────────────────────────────────────────────────────────

/// The log of a detached command: a file this call creates, never one that is
/// already there and never through a link. It is opened before the seal, so the
/// command needs no write access to it.
fn open_new_log(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

#[derive(Debug, thiserror::Error)]
#[error("cannot create the log {}: {source}", path.display())]
struct DetachedLogError {
    path: PathBuf,
    #[source]
    source: std::io::Error,
}

/// The log at `path`, opened once for each of the command's two streams and the
/// hand's own use.
fn open_log_streams(
    path: &Path,
) -> Result<(std::fs::File, std::fs::File, std::fs::File), DetachedLogError> {
    open_new_log(path)
        .and_then(|log| Ok((log.try_clone()?, log.try_clone()?, log)))
        .map_err(|source| DetachedLogError {
            path: path.to_path_buf(),
            source,
        })
}

/// Seal this process for a detached shell command and prepare what it becomes.
/// Anything that stops short of that is the response, and nothing runs.
fn become_detached(
    config: &HandConfig,
    args: &serde_json::Value,
    local_config: &gait_types::config::GaitConfig,
    scope: &SandboxScope,
    log_path: &Path,
) -> HandEnd {
    if config.tool != "shell" {
        return err_outcome(format!("{} cannot run detached", config.tool)).into();
    }
    let Some(cmd) = args.get("cmd").and_then(|v| v.as_str()) else {
        return err_outcome("a detached shell call needs `cmd`").into();
    };
    let rec = Recorder::buffering();
    let requested_cwd = args.get("cwd").and_then(|v| v.as_str());
    let cwd = match crate::tools::shell::resolve_cwd(
        &config.codebase,
        requested_cwd,
        Some(scope),
        &rec,
    ) {
        Ok(cwd) => cwd,
        Err(e) => return err_outcome(e).into(),
    };
    let (stdout, stderr, log) = match open_log_streams(log_path) {
        Ok(files) => files,
        Err(e) => return err_outcome(e).into(),
    };
    if config.seal {
        precreate_write_allows(&config.gait_dir, &config.session);
    }
    let status = match seal(config.seal, local_config, scope) {
        Ok(status) => status,
        Err(required) => return err_outcome(required).into(),
    };
    // The hand's span has to leave now: becoming the command ends the exporters.
    crate::telemetry::init_deferred();
    drop(crate::trace::hand_span(&config.tool, &config.session));
    crate::telemetry::flush();
    record_sandbox_applied(&rec, &status, scope);

    let mut command = crate::tools::shell::model_command(cmd, &cwd, local_config.command_telemetry);
    command
        .stdin(std::process::Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    let feedback = Feedback {
        events: rec.take_buffer(),
        ..Default::default()
    };
    HandEnd::Become(
        hand_response::Outcome::Feedback(feedback),
        Detached { command, log },
    )
}

// ── build_scope_from_impulse ──────────────────────────────────────────────────

/// The hard-floored deny policy the hand sources from its own local config:
/// read/write for file tools, connect for unix-socket connects. Never from
/// the wire.
#[derive(Debug)]
struct LocalDenyPolicy {
    read: crate::sandbox::DenyPaths,
    write: crate::sandbox::DenyPaths,
    connect: crate::sandbox::DenyPaths,
}

/// Hard floor: read_deny/write_deny are ALWAYS sourced from the hand's own
/// locally-loaded SandboxConfig, never from `impulse.requested` — a brain
/// (sealed, network-facing, distrusted) must not be able to supply or widen
/// these two fields regardless of what it sends over the wire. This is what
/// makes the deny policy a floor rather than a claim.
fn local_deny_policy(
    cfg: &gait_types::config::GaitConfig,
    gait_dir: &Path,
    codebase: &Path,
) -> Result<LocalDenyPolicy, gait_sandbox::sandbox::ceiling::DenyHomeUnresolved> {
    local_deny_policy_with(
        cfg,
        gait_dir,
        codebase,
        |k| std::env::var_os(k),
        || gait_sandbox::sandbox::ceiling::native_home().ok(),
    )
}

/// [`local_deny_policy`] with the environment supplied by `var`. The deny
/// entries are expanded through the same path-var expansion the sandbox uses
/// for its readable/writable entries (`~/` -> home, `$CODEBASE` -> codebase).
fn local_deny_policy_with(
    cfg: &gait_types::config::GaitConfig,
    gait_dir: &Path,
    codebase: &Path,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    native_home: impl Fn() -> Option<PathBuf>,
) -> Result<LocalDenyPolicy, gait_sandbox::sandbox::ceiling::DenyHomeUnresolved> {
    let gait_dir = &gait_state::gait_dir::absolute(gait_dir);
    let home = var("HOME")
        .and_then(|v| v.into_string().ok())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(native_home);
    let mut read = gait_sandbox::sandbox::ceiling::deny_paths_with_home(
        &cfg.sandbox.deny.read,
        home.as_deref(),
        codebase,
    )?;
    let mut write = gait_sandbox::sandbox::ceiling::deny_paths_with_home(
        &cfg.sandbox.deny.write,
        home.as_deref(),
        codebase,
    )?;
    let connect = gait_sandbox::sandbox::ceiling::deny_paths_with_home(
        &cfg.sandbox.deny.connect,
        home.as_deref(),
        codebase,
    )?;
    // The gait dir's own identity folders are read-denied here; their writes
    // are covered by the whole-gait-dir write deny below.
    read.paths.push(gait_dir.join("identity"));
    read.paths.push(gait_dir.join("identity-root"));
    // Read access is enough to hold a supervised run's lock, and a held lock
    // stops the run from ever being reconciled.
    read.paths
        .push(gait_dir.join(gait_state::session::supervise_dir::LOCKS_DIR));
    // The agent's identity folders: the device key must never reach the model.
    // The spine names them; the minted default beside gait_dir is always covered.
    let mut identity: Vec<PathBuf> = Vec::new();
    if let Some(list) = var(gait_identity::DENY_PATHS_ENV) {
        identity.extend(std::env::split_paths(&list).filter(|p| !p.as_os_str().is_empty()));
    }
    // The machine identity dir is denied by the hand's own floor too, whether or
    // not the spine named it; the spine fails closed when identity is in use,
    // while standalone gait just has no machine dir to deny.
    if let Ok(machine) = gait_identity::machine_dir_with(&var) {
        identity.push(machine);
    }
    for path in identity {
        read.paths.push(path.clone());
        write.paths.push(path);
    }
    // The whole gait dir is write-denied: its config (gait.jsonc sets
    // `providers`, so an agent cannot redirect a provider), identity, and the
    // control and audit files. The session's outputs are carved back in by
    // `gait_dir_write_allow`.
    write.paths.push(gait_dir.to_path_buf());
    Ok(LocalDenyPolicy {
        read,
        write,
        connect,
    })
}

/// Create the write allow inside the gait dir before the seal is applied: the
/// outputs dir, only when the session's worktree already exists (`.active/<id>`
/// itself is never created here, since its existence means the parent exists to
/// completion). A failure is ignored: the tool reports its own.
fn precreate_write_allows(gait_dir: &Path, session: &str) {
    if gait_state::session::live::worktree_dir(gait_dir, session).is_dir() {
        let outputs = gait_state::session::live::outputs_dir(gait_dir, session);
        if std::fs::create_dir_all(outputs).is_err() {
            // The tool's own create_dir_all reports the failure.
        }
    }
}

/// The seal is required but unavailable: the tool call is not run.
#[derive(Debug, thiserror::Error)]
#[error(
    "error[sandbox_required]: the kernel sandbox is unavailable ({reason}) and \
     sandbox.require is set, so this tool call was not run. Do not retry it; tell \
     the user the sandbox must be enabled or sandbox.require turned off."
)]
struct SandboxRequired {
    reason: String,
}

/// Settle the seal outcome against `require`: a seal that is `Unavailable`, or
/// whose apply returned `Err`, is fatal for the tool call when `require` is set.
fn settle_seal(
    require: bool,
    applied: anyhow::Result<crate::sandbox::SandboxStatus>,
) -> Result<crate::sandbox::SandboxStatus, SandboxRequired> {
    let status = applied.unwrap_or(crate::sandbox::SandboxStatus::Unavailable {
        reason: "sandbox apply error".into(),
    });
    match (&status, require) {
        (crate::sandbox::SandboxStatus::Unavailable { reason }, true) => Err(SandboxRequired {
            reason: reason.clone(),
        }),
        _ => Ok(status),
    }
}

/// What the model is told when a file tool is refused: the path and the deny
/// entry it matched, so a wrong deny is found from the message alone.
fn denial_message(denial: &ProactiveDenial) -> String {
    format!(
        "error: denied by sandbox deny policy: {} is under the deny entry {}",
        denial.target.display(),
        denial.pattern
    )
}

/// The line appended to a sealed hook's stderr when its output carries a
/// sandbox denial signature: the hook sandbox is the user's setting only.
const HOOK_SANDBOX_SETTING_LINE: &str = "\n[gait] this hook ran in the sandbox. Only the user can change that: sandbox.hooks in gait.jsonc.";

/// A sealed hook whose run failed with a sandbox denial signature names the
/// setting the user would have to change.
fn name_hook_setting(result: &mut serde_json::Value) {
    let exit_code = result
        .get("exit_code")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    if exit_code == 0 {
        return;
    }
    let text = |key: &str| {
        result
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let stdout = text("stdout");
    let stderr = text("stderr");
    let denied = [stdout.as_str(), stderr.as_str()].iter().any(|out| {
        super::denial_hint::FILESYSTEM_DENIAL_SIGNATURES
            .iter()
            .chain(super::denial_hint::NETWORK_DENIAL_SIGNATURES)
            .any(|sig| out.contains(sig))
    });
    if !denied {
        return;
    }
    if let Some(obj) = result.as_object_mut() {
        obj.insert(
            "stderr".to_string(),
            serde_json::Value::String(format!("{stderr}{HOOK_SANDBOX_SETTING_LINE}")),
        );
    }
}

/// One proactive deny-policy match: which dimension (read/write) matched, the
/// resolved target path, and which configured pattern matched it.
struct ProactiveDenial {
    dimension: &'static str,
    target: PathBuf,
    pattern: String,
}

/// Check-before-serve: for `read`/`write`/`apply_patch` tool calls, resolve the
/// target path (the same resolution the spine's FsDelegate prefetch already
/// uses — see `delegated_target`) and check it against the hard-floored
/// `read_deny`/`write_deny` on `scope` BEFORE the tool ever touches disk. This
/// is the app-level gate: on Linux the Landlock planner carves the deny
/// paths out of the grants and on macOS the SBPL deny rules are emitted too,
/// but this check runs before the tool touches disk.
///
/// `shell` is deliberately NOT covered here — a shell command can touch
/// arbitrary paths gait can't enumerate without parsing shell syntax, which is
/// out of scope. This is a documented gap, not an oversight: `cat .env` run
/// via the `shell` tool is not blocked by this check.
fn classify_proactive_denial(
    tool: &str,
    impulse: &Impulse,
    codebase: &Path,
    scope: &SandboxScope,
) -> Option<ProactiveDenial> {
    let target = crate::turn::spine::delegated_target(tool, &impulse.args, codebase)?;
    match tool {
        "read" => {
            classify_denial_by_path(&target, &scope.read_deny, &[]).map(|pattern| ProactiveDenial {
                dimension: "read",
                target,
                pattern,
            })
        }
        "write" => classify_denial_by_path(&target, &scope.write_deny, &scope.write_allow_in_deny)
            .map(|pattern| ProactiveDenial {
                dimension: "write",
                target,
                pattern,
            }),
        "apply_patch" => {
            // apply_patch both reads existing content (to build the diff
            // context) and writes the result — check both dimensions,
            // whichever matches first.
            classify_denial_by_path(&target, &scope.read_deny, &[])
                .map(|pattern| ProactiveDenial {
                    dimension: "read",
                    target: target.clone(),
                    pattern,
                })
                .or_else(|| {
                    classify_denial_by_path(&target, &scope.write_deny, &scope.write_allow_in_deny)
                        .map(|pattern| ProactiveDenial {
                            dimension: "write",
                            target,
                            pattern,
                        })
                })
        }
        _ => None,
    }
}

/// The matched deny rule for a known target path, or `None` when no deny
/// covers it. The owner of the rule is [`DenyPaths::covering`]; this only
/// names the match as a string for the event log and the model hint. This is
/// the ONLY classification mechanism available — the kernel doesn't report
/// which rule fired even when it does enforce something, so gait must do this
/// comparison itself using data it already has locally.
pub(super) fn classify_denial_by_path(
    target: &Path,
    deny: &DenyPaths,
    allow_in_deny: &[PathBuf],
) -> Option<String> {
    deny.covering(target, allow_in_deny).map(|hit| hit.rule())
}

/// The writable path inside the gait dir's write deny: this session's tool
/// outputs. Everything else under the gait dir is denied, the records and logs
/// of detached commands among it.
/// Set by the hand from its own layout, never from `impulse.requested`.
fn gait_dir_write_allow(gait_dir: &Path, session: &str) -> Vec<PathBuf> {
    let gait_dir = gait_state::gait_dir::absolute(gait_dir);
    vec![gait_state::session::live::outputs_dir(&gait_dir, session)]
}

/// Build a `SandboxScope` from `Impulse.requested` for the seal. The brain
/// computes the ceiling and ships it over the wire; the hand is responsible for
/// turning it into the kernel-level scope (Seatbelt profile on macOS, Landlock
/// on Linux) and applying it. Defaults to a Deny-network empty scope if the
/// Impulse carries no request (defensive — should not happen in practice).
/// `read_deny`/`write_deny` are ALWAYS sourced from the hand's own loaded
/// config (`local_config`, see [`local_deny_policy`]) — never from
/// `impulse.requested`, even in the defensive empty-scope branch below.
pub fn build_scope_from_impulse(
    impulse: &Impulse,
    local_config: &gait_types::config::GaitConfig,
    gait_dir: &Path,
    codebase: &Path,
    session: &str,
    unix_connect: bool,
) -> Result<SandboxScope, gait_sandbox::sandbox::ceiling::DenyHomeUnresolved> {
    let policy = local_deny_policy(local_config, gait_dir, codebase)?;

    let Some(s) = impulse.requested.as_ref() else {
        return Ok(SandboxScope {
            read_deny: policy.read,
            write_deny: policy.write,
            connect_deny: if unix_connect {
                crate::sandbox::DenyPaths::default()
            } else {
                policy.connect
            },
            write_allow_in_deny: gait_dir_write_allow(gait_dir, session),
            ..SandboxScope::default()
        });
    };

    let network = s
        .network
        .as_ref()
        .map(|n| match Mode::try_from(n.mode).unwrap_or(Mode::Deny) {
            Mode::All => NetworkPolicy::All,
            Mode::Hosts => NetworkPolicy::Hosts(n.hosts.clone()),
            Mode::Deny => NetworkPolicy::Deny,
        })
        .unwrap_or(NetworkPolicy::Deny);

    // Phase 2d: brain computes read_all (from cfg.readable.contains("*")) and
    // ships it in Impulse. Honor whatever the brain sends.
    let read_all = s.read_all;

    Ok(SandboxScope {
        readable: s.readable.iter().map(PathBuf::from).collect(),
        writable: s.writable.iter().map(PathBuf::from).collect(),
        read_all,
        network,
        local_bind: s.local_bind,
        read_deny: policy.read,
        write_deny: policy.write,
        connect_deny: if unix_connect {
            crate::sandbox::DenyPaths::default()
        } else {
            policy.connect
        },
        write_allow_in_deny: gait_dir_write_allow(gait_dir, session),
    })
}

/// The first `sandbox.deny.connect` path (as configured) that the shell
/// command names, if any: the socket a refused connect was aimed at.
fn connect_denied_in_command(cmd: &str, scope: &SandboxScope) -> Option<PathBuf> {
    scope
        .connect_deny
        .paths
        .iter()
        .find(|p| cmd.contains(p.to_string_lossy().as_ref()))
        .cloned()
}

/// Build the coaching hint for a network-denied shell command: if it's
/// compound (cd/&&/pipe) and its first segment alone would match a
/// shell_whitelist pattern, name that pattern explicitly. Otherwise a
/// generic no-match message. Filesystem denials get no whitelist-specific
/// hint (there's no filesystem whitelist mechanism).
fn build_network_denial_hint(cmd: &str, shell_whitelist_patterns: &[String]) -> Option<String> {
    use gait_state::permissions::matching::{split_commands, wildcard_match};

    // The network denial is coded: every hint starts with the
    // `error[gait.sandbox.denied_network]: ` prefix.
    let prefix = super::denial_hint::SandboxDenial::DeniedNetwork.prefix();
    let segments = split_commands(cmd);
    if segments.len() > 1 {
        if let Some(first) = segments.first() {
            if let Some(pattern) = shell_whitelist_patterns
                .iter()
                .find(|p| wildcard_match(p, first))
            {
                return Some(format!(
                    "{prefix}sandbox denied network for this command; pattern \"{pattern}\" would grant it, but shell_whitelist grants cover one simple command only (yours has {} segments: \"{cmd}\"). Try running \"{first}\" verbatim, or use the shell tool's cwd param instead of \"cd &&\".",
                    segments.len(),
                ));
            }
        }
        return Some(format!(
            "{prefix}sandbox denied network for this command; no shell_whitelist entry matches any segment of \"{cmd}\" — only the user can add a sandbox.shell_whitelist entry. Do not retry it; if the task needs network access, say so in your result."
        ));
    }
    Some(format!(
        "{prefix}sandbox denied network for this command; no shell_whitelist entry matches \"{cmd}\" — only the user can add a sandbox.shell_whitelist entry. Do not retry it; if the task needs network access, say so in your result."
    ))
}

/// Pick the fs backend for this hand call: `BufferedFs` when the spine supplied a
/// prefetch (delegated mode), else `LocalFs` (disk — unchanged behavior).
fn select_fs(impulse: &Impulse) -> std::sync::Arc<dyn FsBackend> {
    match &impulse.prefetch {
        Some(pf) => std::sync::Arc::new(BufferedFs::new(
            std::path::PathBuf::from(&pf.path),
            pf.content.clone().map(|s| s.into_bytes()),
        )),
        None => std::sync::Arc::new(LocalFs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded(dir: &Path) -> gait_types::config::GaitConfig {
        gait_types::config::load_config_with(dir, gait_types::config::ConfigLoadPolicy::Strict)
            .unwrap()
    }

    fn unavailable() -> anyhow::Result<crate::sandbox::SandboxStatus> {
        Ok(crate::sandbox::SandboxStatus::Unavailable {
            reason: "landlock is not enabled".into(),
        })
    }

    #[test]
    fn require_turns_unavailable_into_a_coded_tool_error() {
        let msg = settle_seal(true, unavailable())
            .expect_err("Unavailable must be fatal")
            .to_string();
        assert!(msg.contains("sandbox_required"), "{msg}");
        assert!(msg.contains("landlock is not enabled"), "{msg}");
        // apply returning Err is Unavailable too.
        let msg = settle_seal(true, Err(anyhow::anyhow!("ruleset refused")))
            .expect_err("apply Err must be fatal")
            .to_string();
        assert!(msg.contains("sandbox_required"), "{msg}");
        // A working seal passes through.
        for ok in [
            crate::sandbox::SandboxStatus::Active,
            crate::sandbox::SandboxStatus::Noop,
        ] {
            assert!(settle_seal(true, Ok(ok)).is_ok());
        }
    }

    #[test]
    fn a_denied_hook_output_names_the_setting() {
        let line = "\n[gait] this hook ran in the sandbox. Only the user can change that: sandbox.hooks in gait.jsonc.";
        // A permission denial in stderr of a failed hook: the setting is named.
        let mut denied = serde_json::json!({
            "exit_code": 1,
            "stdout": "",
            "stderr": "cat: /ws/.env: Permission denied\n",
        });
        name_hook_setting(&mut denied);
        assert_eq!(
            denied["stderr"].as_str().unwrap(),
            format!("cat: /ws/.env: Permission denied\n{line}")
        );
        // The same denial signature in stdout is enough too.
        let mut in_stdout = serde_json::json!({
            "exit_code": 1,
            "stdout": "ls: cannot open '/ws/secret': Permission denied",
            "stderr": "warn\n",
        });
        name_hook_setting(&mut in_stdout);
        assert_eq!(
            in_stdout["stderr"].as_str().unwrap(),
            format!("warn\n{line}")
        );
        // Exit 0: nothing is appended, even with a denial signature present.
        let mut ok = serde_json::json!({
            "exit_code": 0,
            "stdout": "",
            "stderr": "Permission denied",
        });
        name_hook_setting(&mut ok);
        assert_eq!(ok["stderr"], "Permission denied");
        // A non-zero exit with unrelated text: nothing is appended.
        let mut other = serde_json::json!({
            "exit_code": 1,
            "stdout": "boom",
            "stderr": "something else failed",
        });
        name_hook_setting(&mut other);
        assert_eq!(other["stderr"], "something else failed");
        assert_eq!(other["stdout"], "boom");
    }

    #[test]
    fn require_false_keeps_unavailable_non_fatal() {
        assert!(matches!(
            settle_seal(false, unavailable()),
            Ok(crate::sandbox::SandboxStatus::Unavailable { .. })
        ));
        assert!(matches!(
            settle_seal(false, Err(anyhow::anyhow!("boom"))),
            Ok(crate::sandbox::SandboxStatus::Unavailable { .. })
        ));
    }

    #[test]
    fn require_comes_from_local_config_only() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!loaded(dir.path()).sandbox.require, "default is false");
        std::fs::write(
            dir.path().join("gait.jsonc"),
            "{ \"sandbox\": { \"require\": true } }",
        )
        .unwrap();
        assert!(loaded(dir.path()).sandbox.require);
        // The Impulse has no field that can set it: an Impulse whose requested
        // scope is as permissive as the wire allows does not change the answer.
        let other = tempfile::tempdir().unwrap();
        let _ = build_scope_from_impulse(
            &gait_proto::gait::sandbox::v1::Impulse::default(),
            &loaded(other.path()),
            other.path(),
            other.path(),
            "s1",
            false,
        )
        .unwrap();
        assert!(!loaded(other.path()).sandbox.require);
    }

    #[test]
    fn classify_denial_by_path_matches_glob_and_subpath() {
        let deny = DenyPaths {
            paths: vec![
                PathBuf::from("/ws/repo/.ssh"),
                PathBuf::from("/ws/repo/.env"),
            ],
        };
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/repo/.env"), &deny, &[]),
            Some("/ws/repo/.env".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/repo/.ssh/id_rsa"), &deny, &[]),
            Some("/ws/repo/.ssh".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/repo/src/main.rs"), &deny, &[]),
            None
        );
    }

    /// Guard: a file entry denies that file only, never a sibling that
    /// shares its name as a prefix.
    #[test]
    fn a_file_deny_blocks_dot_env_but_not_dot_env_example() {
        let deny = DenyPaths {
            paths: vec![PathBuf::from("/ws/.env")],
        };
        assert!(classify_denial_by_path(Path::new("/ws/.env"), &deny, &[]).is_some());
        assert!(classify_denial_by_path(Path::new("/ws/.env.example"), &deny, &[]).is_none());
    }

    /// Guard: a directory entry denies everything beneath it.
    #[test]
    fn a_directory_deny_covers_a_nested_file() {
        let deny = DenyPaths {
            paths: vec![PathBuf::from("/ws/secret")],
        };
        assert!(classify_denial_by_path(Path::new("/ws/secret"), &deny, &[]).is_some());
        assert!(classify_denial_by_path(Path::new("/ws/secret/a/b.txt"), &deny, &[]).is_some());
        assert!(classify_denial_by_path(Path::new("/ws/secrets.txt"), &deny, &[]).is_none());
    }

    /// Guard: a link whose target is a missing file inside a denied directory
    /// is denied to write, because the target is resolved through the dangling
    /// link (a canonicalize-based check would not resolve it).
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_into_a_denied_dir_is_denied_to_write() {
        let base = tempfile::TempDir::new().unwrap();
        let denied = base.path().join("denied");
        std::fs::create_dir_all(&denied).unwrap();
        let ws = base.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::os::unix::fs::symlink(denied.join("new.txt"), ws.join("ln")).unwrap();
        let deny = DenyPaths {
            paths: vec![denied],
        };
        assert!(
            classify_denial_by_path(&ws.join("ln"), &deny, &[]).is_some(),
            "a write through a dangling link into the denied directory must be denied"
        );
    }

    #[cfg(unix)]
    #[test]
    fn deny_policy_follows_links() {
        let base = tempfile::TempDir::new().unwrap();
        let secret_dir = base.path().join("secrets");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(secret_dir.join("key"), "s").unwrap();

        // A deny subpath on the real directory...
        let deny = DenyPaths {
            paths: vec![secret_dir.clone()],
        };

        // ...denies a read of the real file THROUGH a link from elsewhere.
        let ws = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(&secret_dir, ws.path().join("leak")).unwrap();
        assert_eq!(
            classify_denial_by_path(&ws.path().join("leak/key"), &deny, &[]),
            Some(secret_dir.to_string_lossy().into_owned()),
            "a read through a link to a denied directory must be denied"
        );

        // ...and denies the read of the real path when the deny subpath is
        // written through a link (the link resolves onto the real directory).
        let link_dir = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(&secret_dir, link_dir.path().join("mirror")).unwrap();
        let deny_via_link = DenyPaths {
            paths: vec![link_dir.path().join("mirror")],
        };
        assert_eq!(
            classify_denial_by_path(&secret_dir.join("key"), &deny_via_link, &[]),
            Some(
                link_dir
                    .path()
                    .join("mirror")
                    .to_string_lossy()
                    .into_owned()
            ),
            "a deny subpath written through a link must deny the real path"
        );

        // An unrelated path is allowed.
        assert_eq!(
            classify_denial_by_path(&ws.path().join("plain.txt"), &deny, &[]),
            None,
            "an unrelated path must not be denied"
        );
    }

    #[test]
    fn an_allow_in_deny_exempts_only_a_target_inside_it() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(gait_dir.path().join("sessions/s1/outputs")).unwrap();
        std::fs::write(gait_dir.path().join("gait.jsonc"), "{}").unwrap();
        let allow = gait_dir.path().join("sessions/s1/outputs");

        let deny = DenyPaths {
            paths: vec![gait_dir.path().to_path_buf()],
        };

        // A child of the allowed directory is exempt...
        assert_eq!(
            classify_denial_by_path(&allow.join("report.md"), &deny, &[allow.clone()]),
            None,
            "a target inside the allow path must be exempt from the gait-dir deny"
        );
        // ...the gait dir's own config is not...
        assert!(
            classify_denial_by_path(&gait_dir.path().join("gait.jsonc"), &deny, &[allow.clone()])
                .is_some(),
            "gait.jsonc outside the allow path must stay denied"
        );
        // ...and neither is another session's directory.
        assert!(
            classify_denial_by_path(
                &gait_dir.path().join("sessions/s2/outputs/report.md"),
                &deny,
                &[allow],
            )
            .is_some(),
            "another session's outputs must stay denied"
        );
    }

    #[test]
    fn a_link_out_of_an_allowed_dir_is_not_exempt() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(gait_dir.path().join("sessions/s1/outputs")).unwrap();
        std::fs::write(gait_dir.path().join("gait.jsonc"), "{}").unwrap();
        let allow = gait_dir.path().join("sessions/s1/outputs");

        // A symlink INSIDE the allowed directory pointing at the config file.
        std::os::unix::fs::symlink(gait_dir.path().join("gait.jsonc"), allow.join("ln")).unwrap();

        let deny = DenyPaths {
            paths: vec![gait_dir.path().to_path_buf()],
        };

        assert!(
            classify_denial_by_path(&allow.join("ln"), &deny, &[allow]).is_some(),
            "a link out of the allowed directory must not be exempt"
        );
    }

    #[test]
    fn an_allow_in_deny_does_not_exempt_identity() {
        let gait_dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(gait_dir.path().join("sessions/s1/outputs")).unwrap();
        let allow = gait_dir.path().join("sessions/s1/outputs");

        // Identity (the session dir itself) is a different deny subpath that
        // does not contain the allow path.
        let identity = gait_dir.path().join("sessions/s1");
        let deny = DenyPaths {
            paths: vec![identity.clone(), gait_dir.path().to_path_buf()],
        };

        assert!(
            classify_denial_by_path(&identity, &deny, &[allow]).is_some(),
            "the allow path must not exempt a deny subpath it doesn't lie inside"
        );
    }

    #[test]
    fn the_refusal_names_the_path_and_the_deny_entry() {
        let denial = ProactiveDenial {
            dimension: "write",
            target: PathBuf::from("/lane/codebase/src/job.rs"),
            pattern: "/lane".to_string(),
        };
        let message = denial_message(&denial);
        assert!(message.contains("/lane/codebase/src/job.rs"), "{message}");
        assert!(message.ends_with("deny entry /lane"), "{message}");
    }

    #[test]
    fn classify_proactive_denial_blocks_read_of_denied_path() {
        use gait_proto::gait::sandbox::v1::Impulse;

        let mut args = pbjson_types::Struct::default();
        args.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(".env".into())),
            },
        );
        let impulse = Impulse {
            tool: "read".into(),
            args: Some(args),
            requested: None,
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        let codebase = Path::new("/ws/repo");
        let scope = SandboxScope {
            read_deny: DenyPaths {
                paths: vec![PathBuf::from("/ws/repo/.env")],
            },
            ..SandboxScope::default()
        };

        let denial = classify_proactive_denial("read", &impulse, codebase, &scope)
            .expect("must classify .env as denied");
        assert_eq!(denial.dimension, "read");
        assert_eq!(denial.pattern, "/ws/repo/.env");
        assert_eq!(denial.target, PathBuf::from("/ws/repo/.env"));
    }

    #[test]
    fn classify_proactive_denial_allows_non_denied_read() {
        use gait_proto::gait::sandbox::v1::Impulse;

        let mut args = pbjson_types::Struct::default();
        args.fields.insert(
            "file_path".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue("src/main.rs".into())),
            },
        );
        let impulse = Impulse {
            tool: "read".into(),
            args: Some(args),
            requested: None,
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        let codebase = Path::new("/ws/repo");
        let scope = SandboxScope {
            read_deny: DenyPaths {
                paths: vec![PathBuf::from("/ws/repo/.env")],
            },
            ..SandboxScope::default()
        };

        assert!(classify_proactive_denial("read", &impulse, codebase, &scope).is_none());
    }

    #[test]
    fn classify_proactive_denial_ignores_shell() {
        use gait_proto::gait::sandbox::v1::Impulse;

        let mut args = pbjson_types::Struct::default();
        args.fields.insert(
            "cmd".into(),
            pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue("cat .env".into())),
            },
        );
        let impulse = Impulse {
            tool: "shell".into(),
            args: Some(args),
            requested: None,
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Spool as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        let codebase = Path::new("/ws/repo");
        let scope = SandboxScope {
            read_deny: DenyPaths {
                paths: vec![PathBuf::from("/ws/repo/.env")],
            },
            ..SandboxScope::default()
        };

        // Documented gap: shell isn't proactively gated (see
        // classify_proactive_denial's doc comment) — it can't enumerate the
        // paths an arbitrary shell command might touch without parsing shell
        // syntax, which is out of scope.
        assert!(classify_proactive_denial("shell", &impulse, codebase, &scope).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn deny_policy_ignores_case_where_the_filesystem_does() {
        let base = tempfile::TempDir::new().unwrap();
        // Probe whether this filesystem is case-insensitive; skip otherwise.
        let probe = base.path().join("probe");
        std::fs::write(&probe, b"").unwrap();
        if !base.path().join("PROBE").exists() {
            return;
        }
        std::fs::create_dir_all(base.path().join("secrets")).unwrap();
        std::fs::write(base.path().join("secrets/x"), "s").unwrap();
        std::fs::write(base.path().join("secret.env"), "e").unwrap();

        // (a) deny subpath written with the on-disk case: targets opened with
        // other case spellings are still denied.
        let deny = DenyPaths {
            paths: vec![base.path().join("secrets")],
        };
        assert!(classify_denial_by_path(&base.path().join("Secrets/x"), &deny, &[]).is_some());
        assert!(classify_denial_by_path(&base.path().join("SECRETS/x"), &deny, &[]).is_some());

        // (b) deny path written with the WRONG case: the resolved path has
        // the on-disk case, so the real target is still denied.
        let deny_upper = DenyPaths {
            paths: vec![base.path().join("SECRETS")],
        };
        assert!(
            classify_denial_by_path(&base.path().join("secrets/x"), &deny_upper, &[]).is_some()
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_proactive_denial_follows_a_link_into_a_denied_directory() {
        use gait_proto::gait::sandbox::v1::Impulse;

        let base = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(base.path().join("secrets")).unwrap();
        std::fs::write(base.path().join("secrets/x"), "s").unwrap();

        let codebase_dir = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(base.path().join("secrets"), codebase_dir.path().join("ln"))
            .unwrap();

        for tool in ["read", "write"] {
            let mut args = pbjson_types::Struct::default();
            args.fields.insert(
                "file_path".into(),
                pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue("ln/x".into())),
                },
            );
            let impulse = Impulse {
                tool: tool.into(),
                args: Some(args),
                requested: None,
                prefetch: None,
                shell_whitelist_patterns: vec![],
                output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned
                    as i32,
                output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                    as i32,
            };
            let scope = SandboxScope {
                read_deny: DenyPaths {
                    paths: vec![base.path().join("secrets")],
                },
                write_deny: DenyPaths {
                    paths: vec![base.path().join("secrets")],
                },
                ..SandboxScope::default()
            };

            let denial = classify_proactive_denial(tool, &impulse, codebase_dir.path(), &scope)
                .expect("a link into a denied directory must be denied");
            assert_eq!(denial.dimension, tool);
            assert_eq!(
                denial.pattern,
                base.path().join("secrets").to_string_lossy().into_owned()
            );
        }
    }

    #[test]
    fn build_scope_from_impulse_ignores_wire_supplied_deny() {
        use gait_proto::gait::sandbox::v1::{DenyPolicy as ProtoDenyPolicy, Impulse, Scope};

        let malicious_scope = Scope {
            read_all: false,
            readable: vec![],
            writable: vec![],
            network: None,
            local_bind: false,
            // A compromised/buggy brain tries to ship an empty deny to defeat
            // the floor — this must be ignored, not honored.
            read_deny: Some(ProtoDenyPolicy::default()),
            write_deny: Some(ProtoDenyPolicy::default()),
        };
        let impulse = Impulse {
            tool: "read".into(),
            args: None,
            requested: Some(malicious_scope),
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };

        // Use a tempdir with a scaffolded gait.jsonc so local_deny_policy has a
        // real config to load (the built-in default deny patterns, since this
        // dir's config was never edited).
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();

        let scope = build_scope_from_impulse(
            &impulse,
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            "s1",
            false,
        )
        .unwrap();

        // The hand must have sourced read_deny/write_deny from its OWN local
        // SandboxConfig (loaded independently, not from `impulse`), not from the
        // (empty, attacker-controlled) wire value above. With no local config
        // override, that means the built-in default deny paths are present —
        // naming `<$HOME>/.ssh` pins the source, since the always-present
        // identity dirs would keep the list non-empty either way.
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| gait_sandbox::sandbox::ceiling::native_home().ok())
            .expect("the default tilde deny needs a home directory");
        assert!(
            scope.read_deny.paths.contains(&home.join(".ssh")),
            "read_deny must come from local config, not the wire — got {:?}",
            scope.read_deny.paths
        );
        assert!(
            scope.write_deny.paths.contains(&home.join(".ssh")),
            "write_deny must come from local config, not the wire — got {:?}",
            scope.write_deny.paths
        );
    }

    #[test]
    fn build_scope_ignores_wire_supplied_connect_deny_and_honours_unix_connect() {
        use gait_proto::gait::sandbox::v1::Impulse;

        // The connect deny comes from the hand's own local config, never from
        // the wire (the Scope proto has no connect field at all — that is the
        // point). `unix_connect` (the `sockets` whitelist grant) drops it for
        // that hand only.
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("gait.jsonc"),
            r#"{"sandbox":{"deny":{"connect":["/run/agent.sock"]}}}"#,
        )
        .unwrap();
        let socket = PathBuf::from("/run/agent.sock");

        let scope = build_scope_from_impulse(
            &Impulse::default(),
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            "s1",
            false,
        )
        .unwrap();
        assert_eq!(scope.connect_deny.paths, vec![socket.clone()]);

        let scope = build_scope_from_impulse(
            &Impulse::default(),
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            "s1",
            true,
        )
        .unwrap();
        assert!(
            scope.connect_deny.paths.is_empty(),
            "unix_connect must drop the connect deny: {:?}",
            scope.connect_deny.paths
        );
        // The read/write floor is untouched by the sockets grant.
        assert!(
            !scope.read_deny.paths.is_empty(),
            "read_deny must still be the local floor"
        );
    }

    #[test]
    fn identity_folders_are_denied_to_read_and_write() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let policy =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let key = dir.path().join("identity").join("device.jwk.json");
        assert!(classify_denial_by_path(&key, &policy.read, &[]).is_some());
        assert!(classify_denial_by_path(&key, &policy.write, &[]).is_some());
        let root = dir.path().join("identity-root").join("root.jwk.json");
        assert!(classify_denial_by_path(&root, &policy.read, &[]).is_some());
        assert!(
            classify_denial_by_path(&dir.path().join("notes.txt"), &policy.read, &[]).is_none()
        );
    }

    #[test]
    fn the_sealed_hand_cannot_write_the_gait_dir_gait_jsonc() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let policy =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        assert!(
            classify_denial_by_path(&dir.path().join("gait.jsonc"), &policy.write, &[]).is_some()
        );
        // The whole gait dir is denied, not only its config file.
        assert!(
            classify_denial_by_path(&dir.path().join("processes.jsonl"), &policy.write, &[])
                .is_some()
        );
        let outside = tempfile::TempDir::new().unwrap();
        assert!(
            classify_denial_by_path(&outside.path().join("notes.txt"), &policy.write, &[])
                .is_none()
        );
    }

    #[test]
    fn gait_dir_write_allow_is_the_session_outputs_dir() {
        use gait_proto::gait::sandbox::v1::{Impulse, Scope};
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let expected = vec![gait_state::session::live::outputs_dir(dir.path(), "s1")];
        let no_request = build_scope_from_impulse(
            &Impulse::default(),
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            "s1",
            false,
        )
        .unwrap();
        assert_eq!(no_request.write_allow_in_deny, expected);
        let requested = Impulse {
            requested: Some(Scope {
                read_all: false,
                readable: vec![],
                writable: vec![],
                network: None,
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            ..Default::default()
        };
        let with_request = build_scope_from_impulse(
            &requested,
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            "s1",
            false,
        )
        .unwrap();
        assert_eq!(with_request.write_allow_in_deny, expected);
    }

    fn top_level_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n != ".gitignore" && n != ".git")
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_sealed_hand_cannot_write_control_or_audit_paths_in_the_gait_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let policy =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(dir.path(), "s1");
        let g = dir.path();
        for p in [
            g.join("gait.jsonc"),
            g.join("agents/x"),
            g.join("skills/x"),
            g.join("inferences/x"),
            g.join("workflows/x"),
            g.join("scripts/x"),
            g.join("USER.md"),
            g.join("log.jsonl"),
            g.join("session.json"),
            g.join(".active/other/outputs/x"),
        ] {
            assert!(
                classify_denial_by_path(&p, &policy.write, &allow).is_some(),
                "{} must be write-denied",
                p.display()
            );
        }
    }

    #[test]
    fn the_sealed_hand_may_write_its_own_outputs_only() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let policy =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(dir.path(), "s1");
        let g = dir.path();
        let own = [gait_state::session::live::outputs_dir(g, "s1").join("tools/c1/shell.txt")];
        for p in &own {
            assert!(
                classify_denial_by_path(p, &policy.write, &allow).is_none(),
                "{} must stay writable",
                p.display()
            );
        }
        let others = [
            g.join("supervise/s1/r1/output.log"),
            g.join("processes.jsonl"),
            g.join(".active/s2/outputs/x"),
        ];
        for p in &others {
            assert!(
                classify_denial_by_path(p, &policy.write, &allow).is_some(),
                "{} must be write-denied",
                p.display()
            );
        }
    }

    #[test]
    fn a_new_top_level_entry_in_the_gait_dir_is_denied_by_default() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let policy =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(dir.path(), "s1");
        assert!(classify_denial_by_path(
            &dir.path().join("brand-new-thing/x"),
            &policy.write,
            &allow
        )
        .is_some());
    }

    #[test]
    fn the_floor_follows_a_moved_or_symlinked_gait_dir() {
        let real = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(real.path()).unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let link = elsewhere.path().join("gd-link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let policy = local_deny_policy(&loaded(&link), &link, Path::new("/codebase")).unwrap();
        for spelling in [real.path().to_path_buf(), link.clone()] {
            let allow = gait_dir_write_allow(&spelling, "s1");
            for p in [spelling.join("gait.jsonc"), spelling.join("agents/x")] {
                assert!(
                    classify_denial_by_path(&p, &policy.write, &allow).is_some(),
                    "{} must be write-denied",
                    p.display()
                );
            }
            let p =
                gait_state::session::live::outputs_dir(&spelling, "s1").join("tools/c1/shell.txt");
            assert!(
                classify_denial_by_path(&p, &policy.write, &allow).is_none(),
                "{} must stay writable",
                p.display()
            );
        }
    }

    #[test]
    fn the_gait_dir_layout_has_no_unclassified_top_level_entry() {
        let dir = tempfile::TempDir::new().unwrap();
        let g = dir.path();
        gait_ops::workspace::run_init(g).unwrap();
        assert_eq!(
            top_level_names(g),
            vec![".active", "USER.md", "agents", "gait.jsonc", "inferences", "skills"],
            "run_init creates a new top-level entry: add it to the hand's allow set or leave it denied on purpose"
        );
        std::fs::create_dir_all(gait_state::session::live::outputs_dir(g, "s1")).unwrap();
        std::fs::create_dir_all(g.join("supervise/s1")).unwrap();
        std::fs::create_dir_all(g.join("supervise-locks/s1")).unwrap();
        let policy = local_deny_policy(&loaded(g), g, Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(g, "s1");
        for name in top_level_names(g) {
            let entry = g.join(&name);
            let ancestor = allow.iter().any(|a| a.starts_with(&entry));
            assert!(
                ancestor || classify_denial_by_path(&entry, &policy.write, &allow).is_some(),
                "top-level entry {name} is neither write-denied nor an ancestor of an allow path: add it to the hand's allow set or leave it denied on purpose"
            );
        }
    }

    #[test]
    fn identity_dirs_stay_read_denied() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let g = dir.path();
        let policy = local_deny_policy(&loaded(g), g, Path::new("/codebase")).unwrap();
        assert!(policy.read.paths.contains(&g.join("identity")));
        assert!(policy.read.paths.contains(&g.join("identity-root")));
        assert!(
            classify_denial_by_path(&g.join("identity/device.jwk.json"), &policy.read, &[])
                .is_some()
        );
        assert!(
            classify_denial_by_path(&g.join("identity-root/root.jwk.json"), &policy.read, &[])
                .is_some()
        );
    }

    #[test]
    fn a_relative_gait_dir_gives_only_absolute_deny_and_allow_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let relative = Path::new("relative-gait");
        let policy =
            local_deny_policy(&loaded(dir.path()), relative, Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(relative, "s1");
        for path in policy
            .read
            .paths
            .iter()
            .chain(&policy.write.paths)
            .chain(&allow)
        {
            assert!(path.is_absolute(), "{}", path.display());
        }
        let key = std::env::current_dir()
            .unwrap()
            .join("relative-gait/identity/device.jwk.json");
        assert!(classify_denial_by_path(&key, &policy.read, &[]).is_some());
    }

    #[test]
    fn machine_identity_dir_is_denied_with_gait_identity_dir_and_deny_env_unset() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let machine = tempfile::TempDir::new().unwrap();
        let machine_path = machine.path().to_path_buf();
        let var = move |k: &str| {
            (k == "MACHINE_IDENTITY_DIR").then(|| machine_path.clone().into_os_string())
        };
        let policy = local_deny_policy_with(
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            var,
            || gait_sandbox::sandbox::ceiling::native_home().ok(),
        )
        .unwrap();
        let key = machine.path().join("services").join("some.jwk.json");
        assert!(
            classify_denial_by_path(&key, &policy.read, &[]).is_some(),
            "read of machine dir must be denied"
        );
        assert!(
            classify_denial_by_path(&key, &policy.write, &[]).is_some(),
            "write of machine dir must be denied"
        );
        assert!(classify_denial_by_path(
            &machine.path().join("enrolments.json"),
            &policy.read,
            &[]
        )
        .is_some());
    }

    #[tokio::test]
    async fn plain_shell_succeeds_with_only_home_set_and_no_identity() {
        // Standalone gait: no identity dir, no deny env, only HOME. The machine
        // dir lands in the deny list as a path that does not exist; harmless.
        let gait = tempfile::TempDir::new().unwrap();
        let home = tempfile::TempDir::new().unwrap();
        let ws = tempfile::TempDir::new().unwrap();
        let home_path = home.path().to_path_buf();
        let var = move |k: &str| (k == "HOME").then(|| home_path.clone().into_os_string());
        let policy =
            local_deny_policy_with(&loaded(gait.path()), gait.path(), ws.path(), var, || {
                gait_sandbox::sandbox::ceiling::native_home().ok()
            })
            .unwrap();
        let machine = home.path().join(".local/share/machine-identity");
        assert!(!machine.exists());
        assert!(policy.read.paths.contains(&machine));
        let scope = SandboxScope {
            read_deny: policy.read,
            write_deny: policy.write,
            write_allow_in_deny: Vec::new(),
            read_all: true,
            ..SandboxScope::default()
        };
        let ctx = ToolCtx::new(
            ws.path().to_path_buf(),
            gait.path().to_path_buf(),
            "s".into(),
        )
        .with_scope(scope);
        let tools = builtin_tools(ctx, vec![], vec![], vec![], Repos::production());
        let shell = tools.iter().find(|t| t.name() == "shell").unwrap();
        let rec = Recorder::buffering();
        let out = shell
            .execute(
                serde_json::json!({"cmd": "echo standalone-ok", "reason": "t"}),
                &rec,
            )
            .await
            .expect("plain shell must succeed");
        assert!(out.to_string().contains("standalone-ok"), "{out}");
    }

    #[test]
    fn deny_env_value_from_the_spine_is_honoured() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let var =
            |k: &str| (k == gait_identity::DENY_PATHS_ENV).then(|| "/spine/a:/spine/m".into());
        let policy = local_deny_policy_with(
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            var,
            || gait_sandbox::sandbox::ceiling::native_home().ok(),
        )
        .unwrap();
        assert!(classify_denial_by_path(Path::new("/spine/m/x"), &policy.read, &[]).is_some());
    }

    #[test]
    fn default_deny_entries_with_tilde_deny_absolute_home_paths() {
        let gait = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(gait.path()).unwrap();
        let home = tempfile::TempDir::new().unwrap();
        let home_path = home.path().to_path_buf();
        let var = move |k: &str| (k == "HOME").then(|| home_path.clone().into_os_string());
        let policy = local_deny_policy_with(
            &loaded(gait.path()),
            gait.path(),
            Path::new("/codebase"),
            var,
            || gait_sandbox::sandbox::ceiling::native_home().ok(),
        )
        .unwrap();
        let denied = [
            home.path().join(".ssh/x"),
            home.path().join(".aws/credentials"),
            home.path().join(".config/gh/hosts.yml"),
        ];
        for p in &denied {
            assert!(
                classify_denial_by_path(p, &policy.read, &[]).is_some(),
                "read of {} must be denied by default tilde-deny patterns",
                p.display()
            );
            assert!(
                classify_denial_by_path(p, &policy.write, &[]).is_some(),
                "write of {} must be denied by default tilde-deny patterns",
                p.display()
            );
        }
        let plain = home.path().join("notes/plain.txt");
        assert!(
            classify_denial_by_path(&plain, &policy.read, &[]).is_none(),
            "read of {} must not be denied",
            plain.display()
        );
        assert!(
            classify_denial_by_path(&plain, &policy.write, &[]).is_none(),
            "write of {} must not be denied",
            plain.display()
        );
    }

    #[test]
    fn tilde_deny_entry_without_home_is_an_error_not_dropped() {
        // With no HOME and no platform home, a `~` deny entry must make the
        // policy build fail closed (Err naming the entry) instead of
        // silently matching nothing.
        let gait = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(gait.path()).unwrap();
        let result = local_deny_policy_with(
            &loaded(gait.path()),
            gait.path(),
            Path::new("/codebase"),
            |_| None,
            || None,
        );
        let err = result.expect_err("unresolved home with `~` deny entries must be an error");
        assert!(
            err.to_string().contains("~/"),
            "error must name the offending `~` entry, got: {err}"
        );
    }

    #[test]
    fn deny_home_unresolved_message_names_entry_and_refuses_the_call() {
        let err = gait_sandbox::sandbox::ceiling::DenyHomeUnresolved {
            entry: "~/.ssh/**".into(),
        };
        let msg = deny_home_unresolved_message(&err);
        assert!(msg.contains("error[deny_home_unresolved]"), "got: {msg}");
        assert!(msg.contains("~/.ssh/**"), "got: {msg}");
        assert!(msg.contains("was not run"), "got: {msg}");
        assert!(msg.contains("HOME"), "got: {msg}");
    }

    #[test]
    fn deny_entries_without_tilde_are_unaffected_without_home() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("gait.jsonc"),
            r#"{ "sandbox": { "deny": { "read": ["$CODEBASE/secret", "/abs/x"], "write": [] } } }"#,
        )
        .unwrap();
        let policy = local_deny_policy_with(
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            |_| None,
            || None,
        )
        .unwrap();
        assert!(
            classify_denial_by_path(Path::new("/codebase/secret/k"), &policy.read, &[]).is_some()
        );
        assert!(classify_denial_by_path(Path::new("/codebase/other"), &policy.read, &[]).is_none());
        assert!(
            classify_denial_by_path(Path::new("/codebase/secret/k"), &policy.write, &[]).is_none(),
            "write deny list is empty, nothing must be denied for write"
        );
    }

    #[test]
    fn select_fs_uses_buffered_when_prefetch_present() {
        use gait_proto::gait::sandbox::v1::{Impulse, Prefetch};
        let with = Impulse {
            tool: "read".into(),
            args: None,
            requested: None,
            prefetch: Some(Prefetch {
                path: "/ws/a.rs".into(),
                content: Some("buf".into()),
            }),
            shell_whitelist_patterns: vec![],
            output_capture_mode: gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32,
            output_presentation: gait_proto::gait::sandbox::v1::OutputPresentation::Unspecified
                as i32,
        };
        assert_eq!(
            select_fs(&with)
                .read_to_string(std::path::Path::new("/ws/a.rs"))
                .unwrap(),
            "buf"
        );

        let without = Impulse {
            prefetch: None,
            ..with.clone()
        };
        // LocalFs on a path that doesn't exist errors — proves it is NOT BufferedFs.
        assert!(select_fs(&without)
            .read_to_string(std::path::Path::new("/ws/a.rs"))
            .is_err());
    }

    #[test]
    fn network_denial_hint_names_matching_whitelist_pattern_for_compound_command() {
        // split_commands does no "cd"-stripping — the first segment here is
        // "flutter test --coverage" itself, which matches the pattern; the
        // compound shape (a trailing "&& echo done") is still what triggers
        // the "doesn't match compound commands" coaching branch.
        let hint = build_network_denial_hint(
            "flutter test --coverage && echo done",
            &["flutter test *".to_string()],
        )
        .expect("expected a hint");
        assert!(
            hint.contains("flutter test *"),
            "hint should name the matching pattern: {hint}"
        );
        assert!(
            hint.starts_with("error[gait.sandbox.denied_network]: "),
            "the network hint must carry its coded prefix: {hint}"
        );
        assert!(
            hint.contains("cwd"),
            "hint should point at the cwd param: {hint}"
        );
    }

    #[test]
    fn network_denial_hint_is_generic_when_no_pattern_matches() {
        let hint =
            build_network_denial_hint("cd /tmp && curl example.com", &[]).expect("expected a hint");
        assert!(
            hint.contains("no shell_whitelist entry matches"),
            "hint should be the generic no-match message: {hint}"
        );
        assert!(
            !hint.contains("add one to"),
            "the model can't edit sandbox config, so the hint must not tell it to: {hint}"
        );
    }

    #[test]
    fn network_denial_hint_for_single_segment_command_is_generic() {
        let hint = build_network_denial_hint("curl example.com", &["flutter test *".to_string()])
            .expect("expected a hint");
        assert!(
            hint.contains("no shell_whitelist entry matches \"curl example.com\""),
            "single-segment miss should be the generic message: {hint}"
        );
    }
}

//! Hand runtime: the sealed, per-tool-call executor process.
//!
//! The hand is spawned by the spine (`gait __run-tool`), reads one binary
//! `Impulse` on stdin, applies the per-call Seatbelt/Landlock seal based on
//! the `Impulse.requested` scope, runs the requested tool against a buffering
//! `Recorder`, writes a binary `Feedback` on stdout, exits.
//!
//! This is the Phase 2a subprocess boundary between the brain (turn loop) and
//! a sealed hand. Wire encoding is binary protobuf (prost `encode_to_vec` /
//! `decode`).

use std::io::Read;
use std::path::{Path, PathBuf};

use prost::Message as _;

use super::denial_hint::{denial_scan_text, first_denied_line_dimension};
use super::unlock_key;
use crate::git::Repos;
use crate::proto::gait::log::v1::SandboxUnlockItem;
use crate::proto::Recorder;
use crate::sandbox::{DenyPolicy, NetworkPolicy, SandboxScope};
use crate::tools::fs_backend::{BufferedFs, FsBackend, LocalFs};
use crate::tools::{builtin_tools, ToolCtx, ToolError};
use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, Feedback, HandError, HandResponse, Impulse,
    OutputCaptureMode as ProtoOutputCaptureMode, ProcessRecordProto,
};

// ── respond helpers ───────────────────────────────────────────────────────────

/// Encode one `HandResponse` to stdout and exit. Every hand outcome goes
/// through here — there is no other reply channel.
fn respond(outcome: hand_response::Outcome) -> ! {
    let resp = HandResponse {
        outcome: Some(outcome),
    };
    let bytes = resp.encode_to_vec();
    if let Err(e) = std::io::Write::write_all(&mut std::io::stdout(), &bytes) {
        // stdout is gone — nothing more we can do; the spine's crash fallback handles it.
        // stderr may be closed too (the reader process is gone), so ignore any write failure.
        let _ = std::io::Write::write_fmt(
            &mut std::io::stderr(),
            format_args!("[hand] stdout write failed: {e}\n"),
        );
        crate::trace::exit(1);
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    crate::trace::exit(0);
}

fn err_outcome(msg: impl Into<String>) -> hand_response::Outcome {
    hand_response::Outcome::Error(HandError {
        message: msg.into(),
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
pub async fn run_hand(config: HandConfig) {
    #[cfg(unix)]
    install_sigterm_guard();
    // The body finishes (closing the hand's span) before `respond` exits the
    // process, so the span is exported.
    // The hand's span and exporter start inside `hand_body`, after the seal.
    tmark!("start");
    let outcome = hand_body(config).await;
    respond(outcome)
}

async fn hand_body(config: HandConfig) -> hand_response::Outcome {
    // Read binary Impulse from stdin.
    let mut buf = Vec::new();
    if let Err(e) = std::io::stdin().read_to_end(&mut buf) {
        return err_outcome(format!("stdin read failed: {e}"));
    }
    let impulse = match Impulse::decode(buf.as_slice()) {
        Ok(r) => r,
        Err(e) => return err_outcome(format!("bad Impulse: {e}")),
    };
    let declared_output_mode = match ProtoOutputCaptureMode::try_from(impulse.output_capture_mode) {
        Ok(ProtoOutputCaptureMode::Returned) => crate::types::OutputCaptureMode::Returned,
        Ok(ProtoOutputCaptureMode::Spool) => crate::types::OutputCaptureMode::Spool,
        Ok(ProtoOutputCaptureMode::Unspecified) | Err(_) => {
            return err_outcome("invalid or unspecified output capture mode")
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
        Err(e) => return err_outcome(config_invalid_message(&e)),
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
    ) {
        Ok(scope) => scope,
        Err(e) => return err_outcome(deny_home_unresolved_message(&e)),
    };
    tmark!("seal_scope_built");

    let ctx = {
        let mut ctx = ToolCtx::new(
            config.codebase.clone(),
            config.gait_dir.clone(),
            config.session.clone(),
        )
        .with_scope(seal_scope.clone());
        ctx = ctx.with_timeouts(&local_config);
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
    let tools = builtin_tools(ctx, vec![], vec![], vec![], Repos::production());
    let tool = match tools.iter().find(|t| t.name() == config.tool) {
        Some(t) => t,
        None => return err_outcome(format!("unknown tool: {}", config.tool)),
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
        ));
    }

    // Schema-guided coercion (string -> scalar, float -> int) needs the tool's
    // parameters schema, so it lives here, after the tool is resolved.
    let args_json = crate::tools::coerce_scalar_params(args_json, tool.parameters());

    // App-level deny-policy gate, check-before-serve: it covers only the read,
    // write and apply_patch tools, never `shell`. The kernel layer is separate:
    // on Linux the pre-seal walk collects the deny globs into Landlock paths,
    // and on macOS the Seatbelt profile emits regex `deny` rules (sandbox.rs
    // `build_sbpl`), checked at open time.
    let proactive_denial =
        classify_proactive_denial(&config.tool, &impulse, &config.codebase, &seal_scope);

    let rec = Recorder::buffering();

    // Landlock grants rules only to paths that exist when the seal is applied, so
    // the gait dir's write allows are created first (see `precreate_write_allows`).
    if config.seal {
        precreate_write_allows(&config.gait_dir, &config.session, &config.tool);
    }
    tmark!("precreate_write_allows");

    // Apply the seal BEFORE any tool I/O. The hand enforces the kernel sandbox
    // itself — this is irreversible.
    let seal_status = if config.seal {
        // Linux pre-seal step: expand the deny globs into exact paths by
        // walking the granted trees, before the seal (see the function's doc
        // comment for why this must not happen inside the seal).
        let seal_scope = match expand_scope_name_denies_for_seal(
            &config.tool,
            &seal_scope,
            &config.codebase,
            &config.gait_dir,
            &config.session,
            &local_config.sandbox,
            &gait_sandbox::glob_walk::WalkLimits::default(),
        ) {
            Ok(expanded) => expanded,
            // The typed error becomes a string only here, at its call site.
            Err(err) => return err_outcome(String::from(err)),
        };
        tmark!("name_deny_walk");
        let applied = crate::sandbox::platform_sandbox().apply(&seal_scope);
        tmark!("seal_applied");
        match settle_seal(local_config.sandbox.require, applied) {
            Ok(status) => status,
            Err(required) => return err_outcome(required),
        }
    } else {
        crate::sandbox::SandboxStatus::Noop
    };

    // Start telemetry only now: its exporter threads begin life under the seal
    // (a thread created before it would stay unconfined), so spans reach the
    // collector only if the seal's network policy allows it.
    crate::telemetry::init_deferred();
    tmark!("init_deferred");
    let span = crate::trace::hand_span(&config.tool, &config.session);

    // Emit the SandboxApplied event so the brain can log it.
    let scope_paths: Vec<String> = seal_scope
        .writable
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let (enforcement_str, reason) = match &seal_status {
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

    let mut execute_failed = false;
    let mut script_error: Option<String> = None;
    let mut result_json = if proactive_denial.is_some() {
        // Do NOT call tool.execute() — the whole point of check-before-serve is
        // that a denied path's content never reaches gait's own code, let alone
        // the model. No disk I/O happens for this call at all.
        serde_json::Value::String(
            "error: denied by sandbox deny policy (matches a configured secrets pattern)"
                .to_string(),
        )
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

    // Extract "__process" sideband if the shell tool spawned a detached process.
    // The shell tool embeds the ProcessRecord fields under this key so it can
    // travel through the execute() return value without a separate channel.
    let process_record: Option<ProcessRecordProto> = if let Some(obj) = result_json.as_object_mut()
    {
        if let Some(d) = obj.remove("__process") {
            let name = d
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pid = d.get("pid").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let pgid = d.get("pgid").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let started_at = d.get("started_at").and_then(|v| v.as_u64()).unwrap_or(0);
            let cmd = d
                .get("cmd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let cwd = d
                .get("cwd")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let log_path = d
                .get("log_path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(ProcessRecordProto {
                name,
                pid,
                pgid,
                started_at,
                cmd,
                cwd,
                log_path,
                // Owning session id (Task 6 — Review Correction [E]): the registry
                // record must remember which parent session to wake/notify on exit.
                session: config.session.clone(),
            })
        } else {
            None
        }
    } else {
        None
    };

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
        // the old generic denial with no hint. Path claims need the outer
        // (pre-seal-expansion) scope: classify_denial_by_path matches globs
        // directly, which is the same mechanism the file tools use.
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
        process: process_record,
        final_content,
        whitelist_match_items: vec![],
        sandbox_denied,
        is_error: if execute_failed || script_error.is_some() {
            failed
        } else {
            None
        },
    };
    hand_response::Outcome::Feedback(feedback)
}

// ── build_scope_from_impulse ──────────────────────────────────────────────────

/// Hard floor: read_deny/write_deny are ALWAYS sourced from the hand's own
/// locally-loaded SandboxConfig, never from `impulse.requested` — a brain
/// (sealed, network-facing, distrusted) must not be able to supply or widen
/// these two fields regardless of what it sends over the wire. This is what
/// makes the deny policy a floor rather than a claim.
fn local_deny_policy(
    cfg: &gait_types::config::GaitConfig,
    gait_dir: &Path,
    codebase: &Path,
) -> Result<
    (crate::sandbox::DenyPolicy, crate::sandbox::DenyPolicy),
    gait_sandbox::sandbox::ceiling::DenyHomeUnresolved,
> {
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
) -> Result<
    (crate::sandbox::DenyPolicy, crate::sandbox::DenyPolicy),
    gait_sandbox::sandbox::ceiling::DenyHomeUnresolved,
> {
    let home = var("HOME")
        .and_then(|v| v.into_string().ok())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(native_home);
    let (mut read, mut write) = (
        gait_sandbox::sandbox::ceiling::split_deny_patterns_with_home(
            &cfg.sandbox.deny.read,
            home.as_deref(),
            codebase,
        )?,
        gait_sandbox::sandbox::ceiling::split_deny_patterns_with_home(
            &cfg.sandbox.deny.write,
            home.as_deref(),
            codebase,
        )?,
    );
    // The gait dir's own identity folders are read-denied here; their writes
    // are covered by the whole-gait-dir write deny below.
    read.subpaths.push(gait_dir.join("identity"));
    read.subpaths.push(gait_dir.join("identity-root"));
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
        read.subpaths.push(path.clone());
        write.subpaths.push(path);
    }
    // The whole gait dir is write-denied: its config (gait.jsonc sets
    // `providers`, so an agent cannot redirect a provider), identity, and the
    // control and audit files. The session's outputs and process logs are
    // carved back in by `gait_dir_write_allow`.
    write.subpaths.push(gait_dir.to_path_buf());
    Ok((read, write))
}

/// Create the write allows inside the gait dir before the seal is applied. The
/// outputs dir is created only when the session's worktree already exists:
/// `.active/<id>` itself is never created here, since its existence means the
/// parent exists to completion. A shell call also gets its process-log dir (a
/// detached shell writes its log there). A failure is ignored: the tool reports
/// its own.
fn precreate_write_allows(gait_dir: &Path, session: &str, tool: &str) {
    let mut dirs = Vec::new();
    if gait_state::session::live::worktree_dir(gait_dir, session).is_dir() {
        dirs.push(gait_state::session::live::outputs_dir(gait_dir, session));
    }
    if tool == "shell" {
        dirs.push(gait_dir.join("processes").join(session));
    }
    for dir in dirs {
        if std::fs::create_dir_all(&dir).is_err() {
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

impl From<SandboxRequired> for String {
    fn from(required: SandboxRequired) -> String {
        required.to_string()
    }
}

/// The pre-seal name-deny walk failed: the tool call is not run, even when
/// `sandbox.require` is off (the walk runs before the seal, so failing here
/// can never leave the call running unsealed with the globs silently dropped).
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.sandbox")]
enum NameDenyWalkCapped {
    #[error("{0}")]
    #[coded(code = "name_deny_walk_capped", class = Logical)]
    Capped(gait_sandbox::glob_walk::WalkCapHit),
    /// An unlistable directory that equals or contains a walk root (e.g. a
    /// 0711 parent of the codebase): denying it wholesale would take the
    /// grant away and break the shell, so the call fails loudly instead,
    /// naming the directory.
    #[error(
        "name-deny walk could not list directory {dir}, which contains a granted \
         root; narrow the scope or drop the deny glob"
    )]
    #[coded(code = "name_deny_unlistable_root", class = Logical)]
    UnlistableRoot { dir: PathBuf },
}

impl From<NameDenyWalkCapped> for String {
    fn from(err: NameDenyWalkCapped) -> String {
        format!(
            "error[{}]: {}. This tool call was not run. Do not retry it; tell the user to \
             narrow the scope or drop the deny glob.",
            coded_error::CodedError::code(&err),
            err
        )
    }
}

impl From<gait_sandbox::glob_walk::WalkError> for NameDenyWalkCapped {
    fn from(err: gait_sandbox::glob_walk::WalkError) -> Self {
        match err {
            gait_sandbox::glob_walk::WalkError::Capped(hit) => NameDenyWalkCapped::Capped(hit),
            gait_sandbox::glob_walk::WalkError::UnlistableRoot { dir } => {
                NameDenyWalkCapped::UnlistableRoot { dir }
            }
        }
    }
}

/// The paths a sealed call of ANY tool in the session could change whatever
/// this call's own scope says: the sandbox config's writable grants (tool
/// independent; `~/` and `$CODEBASE` expanded as the shell tool's scope does),
/// the codebase, the gait dir, /tmp and the parent of the per-call TMPDIR. If
/// home cannot be resolved the guard is `/`, which makes every root fresh
/// (fail closed).
#[cfg(target_os = "linux")]
fn fixed_guards(
    sandbox_cfg: &gait_types::config::SandboxConfig,
    codebase: &Path,
    gait_dir: &Path,
    session: &str,
) -> Vec<PathBuf> {
    let home = gait_sandbox::sandbox::ceiling::native_home().ok();
    let mut guards: Vec<PathBuf> = Vec::new();
    for p in &sandbox_cfg.writable {
        if let Some(rest) = p.strip_prefix("$CODEBASE/") {
            guards.push(codebase.join(rest));
        } else if p == "$CODEBASE" {
            guards.push(codebase.to_path_buf());
        } else if p == "~" || p.starts_with("~/") {
            match &home {
                Some(h) if p == "~" => guards.push(h.clone()),
                Some(h) => guards.push(h.join(&p[2..])),
                None => guards.push(PathBuf::from("/")),
            }
        } else {
            guards.push(PathBuf::from(p));
        }
    }
    // The write grants the user made in this session (recorded by the spine
    // when a shell call is built): a tool that cannot write there itself must
    // still not serve those trees from the cache, because a shell call, a
    // detached one included, can create files there at any time. An unreadable
    // record fails closed.
    match gait_sandbox::glob_walk::read_write_guards(&gait_dir.join(".active").join(session)) {
        Ok(recorded) => guards.extend(recorded),
        Err(()) => guards.push(PathBuf::from("/")),
    }
    guards.push(codebase.to_path_buf());
    guards.push(gait_dir.to_path_buf());
    guards.push(PathBuf::from("/tmp"));
    if let Some(tmpdir) = std::env::var_os("TMPDIR") {
        if let Some(parent) = Path::new(&tmpdir).parent() {
            guards.push(parent.to_path_buf());
        }
    }
    guards
}

/// [`fixed_guards`] plus this call's own writables (for the shell tool these
/// include the user's once and session unlock grants).
#[cfg(target_os = "linux")]
fn fresh_guards(
    scope: &crate::sandbox::SandboxScope,
    sandbox_cfg: &gait_types::config::SandboxConfig,
    codebase: &Path,
    gait_dir: &Path,
    session: &str,
) -> Vec<PathBuf> {
    let mut guards = scope.writable.clone();
    guards.extend(fixed_guards(sandbox_cfg, codebase, gait_dir, session));
    guards
}

/// Linux pre-seal step: expand the scope's deny globs into exact paths by
/// walking the granted trees (plus the codebase, the gait dir and `$HOME`),
/// and seal with the expanded clone. The file tools (`read`, `write`,
/// `apply_patch`) classify globs directly and are returned unchanged; the
/// read-only tools (`grep`, `ls`, `glob`) walk only the read side; every
/// other sealed tool (`shell`, detached shell, `code`) walks both. A cap hit
/// fails the call loudly here, before any command runs and independently of
/// `sandbox.require` — it must never be raised inside the seal, where
/// `settle_seal` would turn it into an unsealed run when `require` is off.
/// On non-Linux platforms the scope is returned unchanged (macOS enforces
/// globs in the SBPL profile instead).
fn expand_scope_name_denies_for_seal(
    tool: &str,
    scope: &crate::sandbox::SandboxScope,
    codebase: &Path,
    gait_dir: &Path,
    session: &str,
    sandbox_cfg: &gait_types::config::SandboxConfig,
    limits: &gait_sandbox::glob_walk::WalkLimits,
) -> Result<crate::sandbox::SandboxScope, NameDenyWalkCapped> {
    #[cfg(target_os = "linux")]
    {
        use gait_sandbox::glob_walk::{
            expand_anchored, expand_name_denies, load_or_build, stable_roots, walk_cache_key,
        };
        use gait_sandbox::sandbox::ceiling::{compile_deny_glob, unsupported_deny_globs};

        // The file tools match globs directly (classify_denial_by_path); a
        // walk would add nothing and cost a tree walk per call.
        if matches!(tool, "read" | "write" | "apply_patch") {
            return Ok(scope.clone());
        }
        // Only-read tools walk only the read side; shell (detached or not)
        // and code can read and write, so they walk both.
        let walk_write = !matches!(tool, "grep" | "ls" | "glob");

        for pattern in unsupported_deny_globs(&scope.read_deny.globs)
            .into_iter()
            .chain(unsupported_deny_globs(&scope.write_deny.globs))
        {
            crate::err_line!(
                "[hand] warning: gait.sandbox.glob_unenforced: deny glob `{pattern}` \
                 has an unsupported shape and is not enforced"
            );
        }

        let read_globs: Vec<_> = scope
            .read_deny
            .globs
            .iter()
            .filter_map(|p| compile_deny_glob(p))
            .collect();
        let write_globs: Vec<_> = scope
            .write_deny
            .globs
            .iter()
            .filter_map(|p| compile_deny_glob(p))
            .collect();
        if read_globs.is_empty() && write_globs.is_empty() {
            return Ok(scope.clone());
        }

        // The walk roots: the granted readable/writable trees plus the
        // codebase and the gait dir. `$HOME` is NOT a walk root: a bare `/`
        // (the `read_all` grant) or a `~` grant must not turn into a
        // whole-home walk (see `without_home_roots`).
        // A bare `/` (the `read_all` grant) is not walked — a secret outside
        // these roots is not covered by name, as documented.
        let mut roots: Vec<PathBuf> = scope
            .readable
            .iter()
            .chain(scope.writable.iter())
            .filter(|p| !p.as_os_str().is_empty() && p.parent().is_some())
            .cloned()
            .collect();
        roots.push(codebase.to_path_buf());
        roots.push(gait_dir.to_path_buf());
        roots.retain(|p| p != Path::new("/"));
        // A root that is `$HOME` (or contains it) is not name-walked: the walk
        // of a whole home costs tens of seconds per sealed call. The anchored
        // globs still cover the credential paths under it.
        let (roots, home_roots) = gait_sandbox::glob_walk::without_home_roots(roots);
        for root in &home_roots {
            crate::err_line!(
                "[hand] warning: gait.sandbox.name_deny_home_skipped: {} is the home \
                 directory or contains it, so deny globs like `**/.env` are not \
                 expanded under it; the anchored denies still apply",
                root.display()
            );
        }

        let mut sealed = scope.clone();
        // A directory the walk could not list is denied wholesale: read and
        // write deny subpaths BOTH take it (nothing inside it is reachable
        // by name, so denying the dir itself is fail-closed). The read and
        // write walks both run, so the union is deduplicated first and one
        // warning line is printed per DISTINCT unlistable directory.
        let mut unlistable: Vec<PathBuf> = Vec::new();
        // The read and write sides usually need the same tree walk; the walk
        // is the cost, so it runs once and both sides take it.
        let same_name_globs = walk_write
            && gait_sandbox::glob_walk::tree_walk_patterns(&read_globs)
                == gait_sandbox::glob_walk::tree_walk_patterns(&write_globs);
        // The stable part of the walk comes from the session cache; the fresh
        // part is walked every call, exactly as before. Accepted limits, said
        // here: the cache is per session, so a file created in a stable tree
        // MID-session (by the user, apt or another process, or through a
        // writable bind mount) is not denied by name until the NEXT session.
        // The sealed hand itself cannot create one. Anchored credential denies
        // are unaffected (they never walk).
        // The fresh guards: every path whose contents a sealed call of ANY
        // tool in this session could change. Not just this call's writables
        // (a grep's scope has none, but a later shell call in the same
        // session can create files): the codebase, the gait dir, /tmp, the
        // per-call TMPDIR's parent, and the configured writable grants of the
        // sandbox config — tool-independent — expanded the same way the shell
        // tool's scope is built from them (`~/` -> home, `$CODEBASE` ->
        // codebase).
        let guards = fresh_guards(scope, sandbox_cfg, codebase, gait_dir, session);
        let (stable, fresh_roots) = stable_roots(&roots, &guards);
        let session_dir = gait_dir.join(".active").join(session);
        let mut merged: Option<gait_sandbox::glob_walk::WalkResult> = None;
        if !stable.is_empty() && !read_globs.is_empty() {
            // <gait dir>/.active/<session>/walk-cache-<hash of key>.json —
            // one file per key, so calls of different tools (different stable
            // roots) do not overwrite each other's entry and thrash the
            // cache. A missing dir (a call with no session dir yet) or an
            // unreadable/unwritable cache is never an error and never a
            // skipped walk: `load_or_build` walks fresh and carries on.
            //
            // A sealed call cannot poison this cache: the session dir sits
            // under the gait dir, which a sealed hand cannot write (only its
            // own outputs dir is carved back in), so no integrity check is
            // needed.
            let key = walk_cache_key(
                &stable,
                &gait_sandbox::glob_walk::tree_walk_patterns(&read_globs),
                &gait_sandbox::glob_walk::tree_walk_patterns(&write_globs),
                limits,
            );
            let cache_path =
                session_dir.join(gait_sandbox::glob_walk::cache_file_name(&key));
            let read_globs_ref = &read_globs;
            let stable_ref = &stable;
            let limits_ref = limits;
            let (cached, outcome) = load_or_build(&cache_path, &key, stable.len(), || {
                expand_name_denies(read_globs_ref, stable_ref, limits_ref)
                    .map(gait_sandbox::glob_walk::WalkResult::from)
            })?;
            match &outcome {
                gait_sandbox::glob_walk::CacheOutcome::Built { millis, .. } => crate::err_line!(
                    "[hand] note: gait.sandbox.walk_cache: built ({} roots, {} ms)",
                    stable.len(),
                    millis
                ),
                gait_sandbox::glob_walk::CacheOutcome::Hit { .. } => crate::err_line!(
                    "[hand] note: gait.sandbox.walk_cache: hit ({} roots)",
                    stable.len()
                ),
            }
            merged = Some(cached);
        }
        let all_roots: Vec<PathBuf> = stable
            .iter()
            .cloned()
            .chain(fresh_roots.iter().cloned())
            .collect();
        if !read_globs.is_empty() {
            let mut read_exp = match &merged {
                Some(cached) => {
                    let mut exp: gait_sandbox::glob_walk::Expansion = cached.clone().into();
                    let fresh_exp = expand_name_denies(&read_globs, &fresh_roots, limits)?;
                    exp.denied.extend(fresh_exp.denied);
                    exp.unlistable.extend(fresh_exp.unlistable);
                    exp.denied.sort();
                    exp.denied.dedup();
                    exp.unlistable.sort();
                    exp.unlistable.dedup();
                    exp
                }
                None => expand_name_denies(&read_globs, &all_roots, limits)?,
            };
            let anchored = expand_anchored(&read_globs, &all_roots, limits)?;
            read_exp.denied.extend(anchored.denied);
            read_exp.unlistable.extend(anchored.unlistable);
            sealed.read_deny.subpaths.extend(read_exp.denied);
            unlistable.extend(read_exp.unlistable);
        }
        if walk_write && !write_globs.is_empty() {
            let mut write_exp = if same_name_globs {
                match &merged {
                    Some(cached) => {
                        let mut exp: gait_sandbox::glob_walk::Expansion = cached.clone().into();
                        let fresh_exp = expand_name_denies(&write_globs, &fresh_roots, limits)?;
                        exp.denied.extend(fresh_exp.denied);
                        exp.unlistable.extend(fresh_exp.unlistable);
                        exp.denied.sort();
                        exp.denied.dedup();
                        exp.unlistable.sort();
                        exp.unlistable.dedup();
                        exp
                    }
                    None => expand_name_denies(&write_globs, &all_roots, limits)?,
                }
            } else {
                expand_name_denies(&write_globs, &all_roots, limits)?
            };
            let anchored = expand_anchored(&write_globs, &all_roots, limits)?;
            write_exp.denied.extend(anchored.denied);
            write_exp.unlistable.extend(anchored.unlistable);
            sealed.write_deny.subpaths.extend(write_exp.denied);
            unlistable.extend(write_exp.unlistable);
        }
        unlistable.sort();
        unlistable.dedup();
        for dir in &unlistable {
            crate::err_line!(
                "[hand] warning: gait.sandbox.name_deny_dir_unlistable: could not list \
                 directory {}; denying it whole",
                dir.display()
            );
        }
        sealed.read_deny.subpaths.extend(unlistable.iter().cloned());
        sealed
            .write_deny
            .subpaths
            .extend(unlistable.iter().cloned());
        Ok(sealed)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (tool, codebase, gait_dir, limits);
        Ok(scope.clone())
    }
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
/// is currently the ONLY thing enforcing gait's secrets-denylist feature — see
/// the doc comment at this function's call site in `run_hand` for why
/// (on Linux the pre-seal walk turns the globs into Landlock denies; on macOS
/// the SBPL regex rules are emitted too; this check is the app-level gate that
/// runs before the tool touches disk).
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

/// Compare a known target path against a deny policy, using the `glob` crate
/// for pattern matching. The path is denied if it matches as written OR if its
/// fully-resolved form (symlinks followed) matches a resolved deny subpath or
/// deny glob; a target that cannot be resolved is denied ("unresolvable path").
/// Returns the first matched pattern string, or `None` if the path isn't
/// denied by any pattern. This is the ONLY classification mechanism
/// available — the kernel doesn't report which rule fired even when it does
/// enforce something, so gait must do this comparison itself using data it
/// already has locally.
pub(super) fn classify_denial_by_path(
    target: &Path,
    deny: &DenyPolicy,
    allow_in_deny: &[PathBuf],
) -> Option<String> {
    let resolved = crate::sandbox::resolve_links(target);
    if resolved.is_none() {
        return Some("unresolvable path".to_owned());
    }
    let resolved = resolved.unwrap();
    let as_written = |subpath: &Path| target.starts_with(subpath);
    let as_resolved = |subpath: &Path| {
        crate::sandbox::resolve_links(subpath).is_some_and(|sp| resolved.starts_with(&sp))
    };
    for subpath in &deny.subpaths {
        if as_written(subpath) || as_resolved(subpath) {
            // A target inside an `allow_in_deny` path is exempt when that
            // allow path itself lies inside this deny subpath — compare the
            // RESOLVED forms on both sides, so a symlink that merely *sits*
            // inside the allowed directory but points out of it (e.g. at the
            // gait dir's own config) is still denied.
            let exempt = allow_in_deny.iter().any(|allow| {
                crate::sandbox::resolve_links(allow).is_some_and(|resolved_allow| {
                    crate::sandbox::resolve_links(subpath).is_some_and(|resolved_deny| {
                        resolved_allow.starts_with(&resolved_deny)
                            && resolved.starts_with(&resolved_allow)
                    })
                })
            });
            if exempt {
                continue;
            }
            return Some(subpath.to_string_lossy().into_owned());
        }
    }
    for pattern in &deny.globs {
        if let Some(compiled) = gait_sandbox::sandbox::ceiling::compile_deny_glob(pattern) {
            // `covers` includes the path's ancestors, so a deny on a
            // directory (by name or with a trailing `/**`) denies everything
            // inside it, matching the wholesale denial the Linux walk gives
            // a matched directory.
            if compiled.covers(target) || compiled.covers(&resolved) {
                return Some(pattern.clone());
            }
        } else {
            // Fallback for shapes the new matcher rejects (no literal first
            // segment, a mid-pattern `**`): the old plain `glob::Pattern`
            // behaviour, so the file-tool check is never weaker than before.
            if let Ok(compiled) = glob::Pattern::new(pattern) {
                if compiled.matches_path_with(target, glob::MatchOptions::new())
                    || compiled.matches_path_with(&resolved, glob::MatchOptions::new())
                {
                    return Some(pattern.clone());
                }
            }
        }
    }
    None
}

/// The writable paths inside the gait dir's write deny: this session's tool
/// outputs and its process logs. Everything else under the gait dir is denied.
/// Set by the hand from its own layout, never from `impulse.requested`.
fn gait_dir_write_allow(gait_dir: &Path, session: &str) -> Vec<PathBuf> {
    vec![
        gait_state::session::live::outputs_dir(gait_dir, session),
        gait_dir.join("processes").join(session),
    ]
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
) -> Result<SandboxScope, gait_sandbox::sandbox::ceiling::DenyHomeUnresolved> {
    let (read_deny, write_deny) = local_deny_policy(local_config, gait_dir, codebase)?;

    let Some(s) = impulse.requested.as_ref() else {
        return Ok(SandboxScope {
            read_deny,
            write_deny,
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
        read_deny,
        write_deny,
        write_allow_in_deny: gait_dir_write_allow(gait_dir, session),
    })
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
                    "{prefix}sandbox denied network for this command; pattern \"{pattern}\" would grant it, but shell_whitelist doesn't match compound commands (yours has {} segments: \"{cmd}\"). Try running \"{first}\" verbatim, or use the shell tool's cwd param instead of \"cd &&\".",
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
        )
        .unwrap();
        assert!(!loaded(other.path()).sandbox.require);
    }

    #[test]
    fn classify_denial_by_path_matches_glob_and_subpath() {
        let deny = DenyPolicy {
            subpaths: vec![PathBuf::from("/ws/repo/.ssh")],
            globs: vec!["**/.env*".to_string()],
        };
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/repo/.env"), &deny, &[]),
            Some("**/.env*".to_string())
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

    #[test]
    fn an_unsupported_glob_falls_back_to_the_old_matcher_in_the_file_tool_check() {
        // A trailing `/**` compiles under the new matcher; a pattern with no
        // literal first segment does not. The file-tool check must still deny
        // with the old plain `glob::Pattern` behaviour — never weaker than main.
        let deny = DenyPolicy {
            subpaths: vec![],
            globs: vec![
                "/ws/.structmux-*/**".to_string(),
                "*/.env".to_string(),
                "/a/**/b".to_string(),
            ],
        };
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/.structmux-a"), &deny, &[]),
            Some("/ws/.structmux-*/**".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/.structmux-a/x"), &deny, &[]),
            Some("/ws/.structmux-*/**".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/repo/.env"), &deny, &[]),
            Some("*/.env".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/a/x/y/b"), &deny, &[]),
            Some("/a/**/b".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/ws/repo/src/main.rs"), &deny, &[]),
            None
        );
    }

    #[test]
    fn a_single_segment_wildcard_deny_does_not_cross_a_slash() {
        let deny = DenyPolicy {
            subpaths: vec![],
            globs: vec!["/h/.gait-*/auth.json".to_string()],
        };
        assert_eq!(
            classify_denial_by_path(Path::new("/h/.gait-a/auth.json"), &deny, &[]),
            Some("/h/.gait-*/auth.json".to_string())
        );
        assert_eq!(
            classify_denial_by_path(Path::new("/h/.gait-a/b/auth.json"), &deny, &[]),
            None,
            "a `*` in a single deny segment must not match across a `/`"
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
        let deny = DenyPolicy {
            subpaths: vec![secret_dir.clone()],
            globs: vec![],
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
        let deny_via_link = DenyPolicy {
            subpaths: vec![link_dir.path().join("mirror")],
            globs: vec![],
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

        let deny = DenyPolicy {
            subpaths: vec![gait_dir.path().to_path_buf()],
            globs: vec![],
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

        let deny = DenyPolicy {
            subpaths: vec![gait_dir.path().to_path_buf()],
            globs: vec![],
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
        let deny = DenyPolicy {
            subpaths: vec![identity.clone(), gait_dir.path().to_path_buf()],
            globs: vec![],
        };

        assert!(
            classify_denial_by_path(&identity, &deny, &[allow]).is_some(),
            "the allow path must not exempt a deny subpath it doesn't lie inside"
        );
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
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env*".to_string()],
            },
            ..SandboxScope::default()
        };

        let denial = classify_proactive_denial("read", &impulse, codebase, &scope)
            .expect("must classify .env as denied");
        assert_eq!(denial.dimension, "read");
        assert_eq!(denial.pattern, "**/.env*");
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
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env*".to_string()],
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
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env*".to_string()],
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
        let deny = DenyPolicy {
            subpaths: vec![base.path().join("secrets")],
            globs: vec![],
        };
        assert!(classify_denial_by_path(&base.path().join("Secrets/x"), &deny, &[]).is_some());
        assert!(classify_denial_by_path(&base.path().join("SECRETS/x"), &deny, &[]).is_some());

        // (b) deny subpath written with the WRONG case: the resolved path has
        // the on-disk case, so the real target is still denied.
        let deny_upper = DenyPolicy {
            subpaths: vec![base.path().join("SECRETS")],
            globs: vec![],
        };
        assert!(
            classify_denial_by_path(&base.path().join("secrets/x"), &deny_upper, &[]).is_some()
        );

        // (c) deny glob on the directory: wrong-case spelling of the target is denied.
        let deny_glob = DenyPolicy {
            subpaths: vec![],
            globs: vec!["**/secrets/**".to_string()],
        };
        assert!(classify_denial_by_path(&base.path().join("SECRETS/x"), &deny_glob, &[]).is_some());

        // (d) deny glob on a file: wrong-case spelling of the file is denied.
        let deny_file = DenyPolicy {
            subpaths: vec![],
            globs: vec!["**/secret.env".to_string()],
        };
        assert!(
            classify_denial_by_path(&base.path().join("SECRET.ENV"), &deny_file, &[]).is_some()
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
                read_deny: DenyPolicy {
                    subpaths: vec![base.path().join("secrets")],
                    globs: vec![],
                },
                write_deny: DenyPolicy {
                    subpaths: vec![base.path().join("secrets")],
                    globs: vec![],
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

    #[cfg(unix)]
    #[test]
    fn a_name_deny_covers_the_subtree_of_a_matched_directory_in_the_file_tool_check() {
        let base = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(base.path().join("secretdir/inner")).unwrap();
        std::fs::write(base.path().join("secretdir/inner/x"), "s").unwrap();
        std::fs::write(base.path().join("secretdir/y"), "s").unwrap();
        std::fs::write(base.path().join("open.txt"), "o").unwrap();

        let deny_glob = DenyPolicy {
            subpaths: vec![],
            globs: vec!["**/secretdir".to_string()],
        };

        // The matched directory itself and everything beneath it are denied;
        // an unrelated sibling is not.
        assert!(
            classify_denial_by_path(&base.path().join("secretdir"), &deny_glob, &[]).is_some(),
            "the matched directory is denied"
        );
        assert!(
            classify_denial_by_path(&base.path().join("secretdir/y"), &deny_glob, &[]).is_some(),
            "a direct child of the matched directory is denied"
        );
        assert!(
            classify_denial_by_path(&base.path().join("secretdir/inner/x"), &deny_glob, &[])
                .is_some(),
            "a grandchild of the matched directory is denied"
        );
        assert!(
            classify_denial_by_path(&base.path().join("open.txt"), &deny_glob, &[]).is_none(),
            "an unrelated sibling stays readable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_anchored_glob_matches_through_a_symlinked_home() {
        let real_home = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(real_home.path().join(".gait-a")).unwrap();
        std::fs::write(real_home.path().join(".gait-a/auth.json"), "s").unwrap();

        let link_parent = tempfile::TempDir::new().unwrap();
        let home_link = link_parent.path().join("home");
        std::os::unix::fs::symlink(real_home.path(), &home_link).unwrap();

        // The deny is configured with the symlinked spelling of HOME (as it
        // would be if HOME or the codebase is reached through a symlink);
        // the canonical literal prefix must still match the canonical path.
        let deny_glob = DenyPolicy {
            subpaths: vec![],
            globs: vec![format!("{}/.gait-*/auth.json", home_link.display())],
        };

        assert!(
            classify_denial_by_path(&home_link.join(".gait-a/auth.json"), &deny_glob, &[])
                .is_some(),
            "the symlinked spelling of the target is denied"
        );
        assert!(
            classify_denial_by_path(&real_home.path().join(".gait-a/auth.json"), &deny_glob, &[])
                .is_some(),
            "the canonical spelling of the target is denied"
        );
        assert!(
            classify_denial_by_path(&home_link.join(".gait-a/other"), &deny_glob, &[]).is_none()
        );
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
            read_deny: Some(ProtoDenyPolicy {
                subpaths: vec![],
                globs: vec![],
            }),
            write_deny: Some(ProtoDenyPolicy {
                subpaths: vec![],
                globs: vec![],
            }),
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
        )
        .unwrap();

        // The hand must have sourced read_deny/write_deny from its OWN local
        // SandboxConfig (loaded independently, not from `impulse`), not from the
        // (empty, attacker-controlled) wire value above. With no local config
        // override, that means the built-in default secrets patterns are present.
        assert!(
            !scope.read_deny.globs.is_empty(),
            "read_deny must come from local config, not the wire — got empty"
        );
    }

    #[test]
    fn identity_folders_are_denied_to_read_and_write() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let (read, write) =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let key = dir.path().join("identity").join("device.jwk.json");
        assert!(classify_denial_by_path(&key, &read, &[]).is_some());
        assert!(classify_denial_by_path(&key, &write, &[]).is_some());
        let root = dir.path().join("identity-root").join("root.jwk.json");
        assert!(classify_denial_by_path(&root, &read, &[]).is_some());
        assert!(classify_denial_by_path(&dir.path().join("notes.txt"), &read, &[]).is_none());
    }

    #[test]
    fn the_sealed_hand_cannot_write_the_gait_dir_gait_jsonc() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let (_read, write) =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        assert!(classify_denial_by_path(&dir.path().join("gait.jsonc"), &write, &[]).is_some());
        // The whole gait dir is denied, not only its config file.
        assert!(
            classify_denial_by_path(&dir.path().join("processes.jsonl"), &write, &[]).is_some()
        );
        let outside = tempfile::TempDir::new().unwrap();
        assert!(classify_denial_by_path(&outside.path().join("notes.txt"), &write, &[]).is_none());
    }

    #[test]
    fn gait_dir_write_allow_is_the_session_outputs_and_processes_dir() {
        use gait_proto::gait::sandbox::v1::{Impulse, Scope};
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let expected = vec![
            gait_state::session::live::outputs_dir(dir.path(), "s1"),
            dir.path().join("processes").join("s1"),
        ];
        let no_request = build_scope_from_impulse(
            &Impulse::default(),
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            "s1",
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
        let (_read, write) =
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
                classify_denial_by_path(&p, &write, &allow).is_some(),
                "{} must be write-denied",
                p.display()
            );
        }
    }

    #[test]
    fn the_sealed_hand_may_write_its_own_outputs_and_process_logs() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let (_read, write) =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(dir.path(), "s1");
        let g = dir.path();
        let own = [
            gait_state::session::live::outputs_dir(g, "s1").join("tools/c1/shell.txt"),
            g.join("processes/s1/n.log"),
        ];
        for p in &own {
            assert!(
                classify_denial_by_path(p, &write, &allow).is_none(),
                "{} must stay writable",
                p.display()
            );
        }
        let others = [g.join("processes/s2/n.log"), g.join(".active/s2/outputs/x")];
        for p in &others {
            assert!(
                classify_denial_by_path(p, &write, &allow).is_some(),
                "{} must be write-denied",
                p.display()
            );
        }
    }

    #[test]
    fn a_new_top_level_entry_in_the_gait_dir_is_denied_by_default() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let (_read, write) =
            local_deny_policy(&loaded(dir.path()), dir.path(), Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(dir.path(), "s1");
        assert!(
            classify_denial_by_path(&dir.path().join("brand-new-thing/x"), &write, &allow)
                .is_some()
        );
    }

    #[test]
    fn the_floor_follows_a_moved_or_symlinked_gait_dir() {
        let real = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(real.path()).unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let link = elsewhere.path().join("gd-link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let (_read, write) =
            local_deny_policy(&loaded(&link), &link, Path::new("/codebase")).unwrap();
        for spelling in [real.path().to_path_buf(), link.clone()] {
            let allow = gait_dir_write_allow(&spelling, "s1");
            for p in [spelling.join("gait.jsonc"), spelling.join("agents/x")] {
                assert!(
                    classify_denial_by_path(&p, &write, &allow).is_some(),
                    "{} must be write-denied",
                    p.display()
                );
            }
            for p in [
                gait_state::session::live::outputs_dir(&spelling, "s1").join("tools/c1/shell.txt"),
                spelling.join("processes/s1/n.log"),
            ] {
                assert!(
                    classify_denial_by_path(&p, &write, &allow).is_none(),
                    "{} must stay writable",
                    p.display()
                );
            }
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
        std::fs::create_dir_all(g.join("processes/s1")).unwrap();
        let (_read, write) = local_deny_policy(&loaded(g), g, Path::new("/codebase")).unwrap();
        let allow = gait_dir_write_allow(g, "s1");
        for name in top_level_names(g) {
            let entry = g.join(&name);
            let ancestor = allow.iter().any(|a| a.starts_with(&entry));
            assert!(
                ancestor || classify_denial_by_path(&entry, &write, &allow).is_some(),
                "top-level entry {name} is neither write-denied nor an ancestor of an allow path: add it to the hand's allow set or leave it denied on purpose"
            );
        }
    }

    #[test]
    fn identity_dirs_stay_read_denied() {
        let dir = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(dir.path()).unwrap();
        let g = dir.path();
        let (read, _write) = local_deny_policy(&loaded(g), g, Path::new("/codebase")).unwrap();
        assert!(read.subpaths.contains(&g.join("identity")));
        assert!(read.subpaths.contains(&g.join("identity-root")));
        assert!(classify_denial_by_path(&g.join("identity/device.jwk.json"), &read, &[]).is_some());
        assert!(
            classify_denial_by_path(&g.join("identity-root/root.jwk.json"), &read, &[]).is_some()
        );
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
        let (read, write) = local_deny_policy_with(
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            var,
            || gait_sandbox::sandbox::ceiling::native_home().ok(),
        )
        .unwrap();
        let key = machine.path().join("services").join("some.jwk.json");
        assert!(
            classify_denial_by_path(&key, &read, &[]).is_some(),
            "read of machine dir must be denied"
        );
        assert!(
            classify_denial_by_path(&key, &write, &[]).is_some(),
            "write of machine dir must be denied"
        );
        assert!(
            classify_denial_by_path(&machine.path().join("enrolments.json"), &read, &[]).is_some()
        );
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
        let (read_deny, write_deny) =
            local_deny_policy_with(&loaded(gait.path()), gait.path(), ws.path(), var, || {
                gait_sandbox::sandbox::ceiling::native_home().ok()
            })
            .unwrap();
        let machine = home.path().join(".local/share/machine-identity");
        assert!(!machine.exists());
        assert!(read_deny.subpaths.contains(&machine));
        let scope = SandboxScope {
            read_deny,
            write_deny,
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
        let (read, _) = local_deny_policy_with(
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            var,
            || gait_sandbox::sandbox::ceiling::native_home().ok(),
        )
        .unwrap();
        assert!(classify_denial_by_path(Path::new("/spine/m/x"), &read, &[]).is_some());
    }

    #[test]
    fn default_deny_entries_with_tilde_deny_absolute_home_paths() {
        let gait = tempfile::TempDir::new().unwrap();
        gait_ops::workspace::run_init(gait.path()).unwrap();
        let home = tempfile::TempDir::new().unwrap();
        let home_path = home.path().to_path_buf();
        let var = move |k: &str| (k == "HOME").then(|| home_path.clone().into_os_string());
        let (read, write) = local_deny_policy_with(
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
                classify_denial_by_path(p, &read, &[]).is_some(),
                "read of {} must be denied by default tilde-deny patterns",
                p.display()
            );
            assert!(
                classify_denial_by_path(p, &write, &[]).is_some(),
                "write of {} must be denied by default tilde-deny patterns",
                p.display()
            );
        }
        let plain = home.path().join("notes/plain.txt");
        assert!(
            classify_denial_by_path(&plain, &read, &[]).is_none(),
            "read of {} must not be denied",
            plain.display()
        );
        assert!(
            classify_denial_by_path(&plain, &write, &[]).is_none(),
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
        let (read, write) = local_deny_policy_with(
            &loaded(dir.path()),
            dir.path(),
            Path::new("/codebase"),
            |_| None,
            || None,
        )
        .unwrap();
        assert!(classify_denial_by_path(Path::new("/codebase/secret/k"), &read, &[]).is_some());
        assert!(classify_denial_by_path(Path::new("/codebase/other"), &read, &[]).is_none());
        assert!(
            classify_denial_by_path(Path::new("/codebase/secret/k"), &write, &[]).is_none(),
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

    #[cfg(target_os = "linux")]
    #[test]
    fn the_walk_adds_existing_name_matches_to_the_deny_subpaths() {
        let ws = tempfile::TempDir::new().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/.env"), "s").unwrap();
        let scope = SandboxScope {
            readable: vec![root.clone()],
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env".to_string()],
            },
            ..SandboxScope::default()
        };
        let sealed = expand_scope_name_denies_for_seal(
            "shell",
            &scope,
            &root,
            ws.path(),
            "s1",
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits::default(),
        )
        .expect("a small tempdir walk must not hit any cap");
        assert!(
            sealed.read_deny.subpaths.contains(&root.join("a/b/.env")),
            "the pre-existing match must be an exact deny subpath, got {:?}",
            sealed.read_deny.subpaths
        );
    }

    /// A readable system tree (never a temp dir) and the name of one file in it.
    #[cfg(target_os = "linux")]
    fn stable_system_tree() -> (PathBuf, String) {
        let root = ["/usr/share/zoneinfo", "/usr/share/doc", "/usr/include"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_dir())
            .expect("a system tree to use as the stable root");
        let name = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .find(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .expect("a regular file in the system tree");
        (root.canonicalize().unwrap(), name)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_cached_stable_walk_gives_the_same_denies_as_a_full_walk() {
        // A real system tree is the stable part (a temp tree never is: temp is
        // a fresh guard); a temp tree is the writable part.
        let (sys_root, sys_name) = stable_system_tree();
        let ws = tempfile::TempDir::new().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("w")).unwrap();
        std::fs::write(root.join("w/.env"), "s").unwrap();
        let deny = DenyPolicy {
            subpaths: vec![],
            globs: vec!["**/.env".to_string(), format!("**/{sys_name}")],
        };
        let scope = SandboxScope {
            readable: vec![root.clone(), sys_root.clone()],
            writable: vec![root.join("w")],
            read_deny: deny.clone(),
            write_deny: deny.clone(),
            ..SandboxScope::default()
        };
        // A cache path in a session dir that does not exist yet: the cache
        // must be built anyway (never a skipped walk, never an error).
        let gait_dir = ws.path().join("gait");
        let session = "s1";
        let session_dir = gait_dir.join(".active").join(session);
        // The old shared cache file is gone: each key gets its own file.
        let old_cache = session_dir.join("walk-cache.json");
        assert!(!old_cache.exists());
        let sealed = expand_scope_name_denies_for_seal(
            "shell",
            &scope,
            &root,
            &gait_dir,
            session,
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits::default(),
        )
        .expect("a small temp tree walk must not hit any cap");
        assert!(
            std::fs::read_dir(&session_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .any(|e| e.file_name().to_string_lossy().starts_with("walk-cache-")),
            "a per-key cache file must be written on a build"
        );
        // The cached result equals what a full fresh walk of every root
        // produces: the reference run uses a different gait dir and session,
        // so its cache has never been built and its walk is fully fresh.
        let fresh_scope = SandboxScope {
            readable: vec![root.clone(), sys_root.clone()],
            writable: vec![root.join("w")],
            read_deny: deny.clone(),
            write_deny: deny,
            ..SandboxScope::default()
        };
        let fresh = expand_scope_name_denies_for_seal(
            "shell",
            &fresh_scope,
            &root,
            &ws.path().join("fresh-gait"),
            "fresh-session",
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits::default(),
        )
        .unwrap();
        let mut cached_denies = sealed.read_deny.subpaths.clone();
        let mut fresh_denies = fresh.read_deny.subpaths.clone();
        cached_denies.sort();
        cached_denies.dedup();
        fresh_denies.sort();
        fresh_denies.dedup();
        assert_eq!(
            cached_denies, fresh_denies,
            "a cached stable walk must deny exactly what a full walk denies"
        );
        assert!(
            cached_denies.iter().any(|d| d.starts_with(&sys_root)),
            "the stable tree match must be denied: {cached_denies:?}"
        );
        assert!(
            cached_denies.contains(&root.join("w/.env")),
            "the writable tree's match must be denied (walked fresh): {cached_denies:?}"
        );
        // A second call over the same session serves the stable part from
        // the cache and still denies everything.
        let second = expand_scope_name_denies_for_seal(
            "shell",
            &scope,
            &root,
            &gait_dir,
            session,
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits::default(),
        )
        .unwrap();
        let mut second_denies = second.read_deny.subpaths.clone();
        second_denies.sort();
        second_denies.dedup();
        assert_eq!(second_denies, cached_denies);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_read_only_call_walks_the_codebase_fresh() {
        // A read-only call (grep) has an empty `scope.writable`; the codebase,
        // the gait dir and temp must STILL be fresh guards: a later shell call
        // in the same session can create files there, and a grep that served
        // them from the cache would never see the new name denies.
        let scope = SandboxScope {
            writable: vec![],
            ..SandboxScope::default()
        };
        let codebase = PathBuf::from("/work/code");
        let gait_dir = PathBuf::from("/work/gait");
        let guards = fresh_guards(
            &scope,
            &gait_types::config::SandboxConfig::default(),
            &codebase,
            &gait_dir,
            "s1",
        );
        assert!(guards.contains(&codebase), "{guards:?}");
        assert!(guards.contains(&gait_dir), "{guards:?}");
        assert!(guards.contains(&PathBuf::from("/tmp")), "{guards:?}");
        // The guards keep those trees out of the stable part, whatever the
        // call's own writables are.
        let (stable, fresh) = gait_sandbox::glob_walk::stable_roots(
            &[codebase.clone(), gait_dir.clone(), PathBuf::from("/usr")],
            &guards,
        );
        assert!(
            !stable.contains(&codebase) && !stable.contains(&gait_dir),
            "{stable:?}"
        );
        // Nonexistent test paths cannot canonicalize, so they are fresh too.
        assert!(
            fresh.contains(&codebase) && fresh.contains(&gait_dir),
            "{fresh:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_recorded_write_grant_makes_its_tree_fresh_for_every_tool() {
        let (sys_root, sys_name) = stable_system_tree();
        let ws = tempfile::TempDir::new().unwrap();
        let root = ws.path().canonicalize().unwrap();
        let gait_dir = root.join("gait");
        let deny = DenyPolicy {
            subpaths: vec![],
            globs: vec![format!("**/{sys_name}")],
        };
        // A read-only tool (grep): readable root only, no writables.
        let grep_scope = SandboxScope {
            readable: vec![sys_root.clone()],
            read_deny: deny,
            ..SandboxScope::default()
        };
        let run = || {
            expand_scope_name_denies_for_seal(
                "grep",
                &grep_scope,
                &root,
                &gait_dir,
                "s1",
                &gait_types::config::SandboxConfig::default(),
                &gait_sandbox::glob_walk::WalkLimits::default(),
            )
            .unwrap()
        };
        let cache_files = || {
            std::fs::read_dir(gait_dir.join(".active/s1"))
                .map(|d| {
                    d.flatten()
                        .filter(|e| e.file_name().to_string_lossy().starts_with("walk-cache-"))
                        .count()
                })
                .unwrap_or(0)
        };
        run();
        assert_eq!(cache_files(), 1, "without a grant the tree is cached");
        // A shell call's write grant over the tree is recorded by the spine;
        // from then on the grep walks it fresh and builds no new entry.
        assert!(gait_sandbox::glob_walk::record_write_guards(
            &gait_dir.join(".active/s1"),
            &[sys_root.clone()],
        ));
        // Directly: the recorded grant is a guard and makes the tree fresh.
        let guards = fixed_guards(
            &gait_types::config::SandboxConfig::default(),
            &root,
            &gait_dir,
            "s1",
        );
        assert!(guards.contains(&sys_root), "{guards:?}");
        assert!(
            gait_sandbox::glob_walk::stable_roots(&[sys_root.clone()], &guards)
                .0
                .is_empty(),
            "a granted tree must not be a stable root"
        );
        let before = cache_files();
        let sealed = run();
        assert_eq!(cache_files(), before, "no cache entry for a granted tree");
        assert!(
            sealed.read_deny.subpaths.iter().any(|d| d.starts_with(&sys_root)),
            "the granted tree is still name-denied: {:?}",
            sealed.read_deny.subpaths
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_config_writable_grants_are_fresh_guards_for_every_tool() {
        let cfg = gait_types::config::SandboxConfig {
            writable: vec!["$CODEBASE/out".to_string(), "/srv/share".to_string()],
            ..Default::default()
        };
        let guards = fresh_guards(
            &SandboxScope::default(),
            &cfg,
            Path::new("/work/code"),
            Path::new("/work/gait"),
            "s1",
        );
        assert!(
            guards.contains(&PathBuf::from("/work/code/out")),
            "{guards:?}"
        );
        assert!(guards.contains(&PathBuf::from("/srv/share")), "{guards:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn one_tree_walk_serves_both_the_read_and_the_write_deny() {
        let ws = tempfile::TempDir::new().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a")).unwrap();
        std::fs::write(root.join("a/.env"), "s").unwrap();
        let deny = DenyPolicy {
            subpaths: vec![],
            globs: vec!["**/.env".to_string()],
        };
        let scope = SandboxScope {
            readable: vec![root.clone()],
            writable: vec![root.clone()],
            read_deny: deny.clone(),
            write_deny: deny,
            ..SandboxScope::default()
        };
        let sealed = expand_scope_name_denies_for_seal(
            "shell",
            &scope,
            &root,
            ws.path(),
            "s1",
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits::default(),
        )
        .unwrap();
        assert!(sealed.read_deny.subpaths.contains(&root.join("a/.env")));
        assert!(sealed.write_deny.subpaths.contains(&root.join("a/.env")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_walk_cap_hit_fails_the_call_even_without_require() {
        let ws = tempfile::TempDir::new().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::write(root.join("x"), "s").unwrap();
        std::fs::write(root.join("y"), "s").unwrap();
        let scope = SandboxScope {
            readable: vec![root.clone()],
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env".to_string()],
            },
            ..SandboxScope::default()
        };
        // require is not an input to the pre-seal walk: a cap hit fails the
        // call before the seal, so a require=false hand can never run unsealed
        // with the globs silently dropped.
        let err = expand_scope_name_denies_for_seal(
            "shell",
            &scope,
            &root,
            ws.path(),
            "s1",
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits {
                max_entries: 1,
                max_millis: 5_000,
            },
        )
        .expect_err("a cap hit must fail the call");
        let err = String::from(err);
        assert!(
            err.contains("error[gait.sandbox.name_deny_walk_capped]"),
            "cap hit must carry the coded error: {err}"
        );
        assert!(
            err.contains("readable"),
            "cap hit must say what to do: {err}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_unlistable_directory_is_denied_whole_and_does_not_fail_the_call() {
        if unsafe { libc::geteuid() } == 0 {
            // Root can list a 000 directory; the failure cannot be reproduced.
            return;
        }
        let ws = tempfile::TempDir::new().unwrap();
        let root = ws.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("sealed")).unwrap();
        std::fs::write(root.join("sealed/.env"), "x").unwrap();
        let path = root.join("sealed");
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o000);
        std::fs::set_permissions(&path, perms.clone()).unwrap();
        // Restore the mode before the tempdir drops: dropping a tempdir with
        // a 000 directory inside would itself fail to clean up.
        struct Restore<'a>(&'a Path, std::fs::Permissions);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, self.1.clone());
            }
        }
        let _restore = Restore(&path, {
            let mut p = std::fs::metadata(&path).unwrap().permissions();
            p.set_mode(0o755);
            p
        });
        let scope = SandboxScope {
            readable: vec![root.clone()],
            read_deny: DenyPolicy {
                subpaths: vec![],
                globs: vec!["**/.env".to_string()],
            },
            ..SandboxScope::default()
        };
        let sealed = expand_scope_name_denies_for_seal(
            "shell",
            &scope,
            &root,
            ws.path(),
            "s1",
            &gait_types::config::SandboxConfig::default(),
            &gait_sandbox::glob_walk::WalkLimits::default(),
        )
        .expect("an unlistable directory must not fail the call");
        assert!(
            sealed.read_deny.subpaths.contains(&path),
            "the unlistable directory must be denied whole (read side): {:?}",
            sealed.read_deny.subpaths
        );
        assert!(
            sealed.write_deny.subpaths.contains(&path),
            "the unlistable directory must be denied whole (write side): {:?}",
            sealed.write_deny.subpaths
        );
    }
}

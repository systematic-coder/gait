use crate::permissions::simple_command::BLANKS;
use crate::permissions::{command_patterns, split_commands};
use crate::tools::ToolCtx;
use crate::tools::ToolError;
use crate::types::{PermissionRequest, Tool, ToolPermission};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

#[allow(dead_code)]
#[derive(Deserialize, JsonSchema)]
struct ShellParams {
    /// Shell command to execute
    cmd: String,
    /// Why this command is needed (optional)
    #[serde(default)]
    reason: String,
    /// Working directory for this call only (relative to the codebase root).
    cwd: Option<String>,
    /// Run as a background process; returns immediately. On Linux it may be stopped when this turn ends.
    /// Output goes to a per-session log file.
    #[serde(default)]
    detached: bool,
    /// Name for this process (used in registry and log filename).
    /// Auto-generated as "process-<uuid8>" if omitted.
    name: Option<String>,
}
#[allow(dead_code)]
#[derive(schemars::JsonSchema)]
struct ShellOutput {
    output: String,
    exit_code: i32,
}

/// Result of bounded shell execution (for verified_goal and internal verifier).
#[derive(Debug, Clone)]
pub struct ShellExecution {
    /// Exit code if the process spawned and ran; None for spawn/timeout errors.
    pub exit_code: Option<i32>,
    /// Bounded captured output (stdout + stderr).
    pub output: String,
}

pub struct ShellTool {
    ctx: ToolCtx,
    parameters: Value,
    output_schema: Value,
}

impl ShellTool {
    pub fn new(ctx: ToolCtx) -> Self {
        let parameters = crate::tools::inject_filter(
            crate::tools::make_schema::<ShellParams>(),
            crate::types::OutputFilter::Both,
        );
        Self {
            ctx,
            parameters,
            output_schema: crate::tools::make_schema::<ShellOutput>(),
        }
    }
}

#[async_trait::async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }
    fn description(&self) -> &str {
        "Run a shell command in the codebase. Use cwd for a different working directory; it applies only to this call. Relative paths resolve from the codebase root. Large output is saved to a session file; use parse to return only relevant lines."
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }

    fn output_filter(&self) -> crate::types::OutputFilter {
        crate::types::OutputFilter::Parse
    }

    fn output_schema(&self) -> Option<&Value> {
        Some(&self.output_schema)
    }

    fn permission(&self, args: &serde_json::Value) -> ToolPermission {
        let cmd = args.get("cmd").and_then(|v| v.as_str()).unwrap_or("");
        // One simple command is one request, however many `;` or `|` sit inside
        // its quotes. Anything else is split on its operators, and every
        // segment must be allowed (a pipeline is allowed stage by stage).
        let segs = if crate::permissions::simple_command::is_simple_command(cmd) {
            vec![cmd.trim_matches(BLANKS).to_string()]
        } else {
            let split = split_commands(cmd);
            if split.is_empty() {
                vec![cmd.trim_matches(BLANKS).to_string()]
            } else {
                split
            }
        };
        // A command that runs inside `$(..)` or backticks is asked about too,
        // so a deny rule still sees it. (The outer segment is not simple, so
        // no wildcard allow covers it and the call is asked in any case.)
        let nested: Vec<String> = crate::permissions::simple_command::nested_commands(cmd)
            .iter()
            .flat_map(|inner| split_commands(inner))
            .collect();
        let requests = segs
            .iter()
            .chain(nested.iter())
            .map(|seg| PermissionRequest {
                display: seg.clone(),
                patterns: command_patterns(seg)
                    .into_iter()
                    .map(|p| format!("shell:{}", p))
                    .collect(),
            })
            .collect();
        ToolPermission::RequiresApproval(requests)
    }

    async fn execute(&self, args: Value, rec: &dyn crate::types::Rec) -> Result<Value, ToolError> {
        let params: ShellParams = serde_json::from_value(args)
            .map_err(|e| crate::tools::ToolError::InvalidParams(e.to_string()))?;

        // Every call is independent: a relative `cwd` resolves against the codebase
        // root, an absolute `cwd` is used as-is, and an omitted `cwd` IS the root —
        // never "wherever an earlier call happened to land." Nothing carries forward
        // between calls; the per-result `[cwd: ...]` echo below is how the model
        // learns where a command actually ran.
        let root = &self.ctx.codebase_path;
        let run_dir = match params
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(req) => {
                let p = std::path::Path::new(req);
                let target = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    root.join(p)
                };
                match std::fs::canonicalize(&target) {
                    Ok(dir) if dir.is_dir() => {
                        // canonicalize()+is_dir() only prove the path resolves — they say
                        // nothing about the kernel sandbox scope. A path outside scope can
                        // still pass this check (canonicalize is metadata-only and typically
                        // allowed broadly even when data access is scoped), so it must be
                        // rejected here with a clean, immediately-attributable error rather
                        // than let the kernel sandbox reject the subprocess itself later.
                        if let Some(scope) = &self.ctx.scope {
                            let in_scope = scope.read_all
                                || scope.readable.iter().any(|r| dir.starts_with(r))
                                || scope.writable.iter().any(|w| dir.starts_with(w));
                            if !in_scope {
                                let error = format!("cd: outside sandbox scope: {}", dir.display());
                                let model = serde_json::json!({ "output": error, "exit_code": 1 });
                                return Err(ToolError::Failed { model, error });
                            }
                        }
                        // Record via the Recorder: appends a plain historical `Cwd` event to
                        // the session transcript and publishes it live (stderr via the
                        // StdioSink, and to any REPL subscriber). Nothing folds this back into
                        // an authoritative "current directory" for later calls anymore — it's
                        // audit trail only. cwd event is best-effort: shell executed
                        // successfully, do not fail on record error.
                        let _ = rec.record(crate::proto::events::cwd(&dir.to_string_lossy()));
                        dir
                    }
                    _ => {
                        let error = format!("cd: no such directory: {}", req);
                        let model = serde_json::json!({ "output": error, "exit_code": 1 });
                        return Err(ToolError::Failed { model, error });
                    }
                }
            }
            None => root.clone(),
        };
        let cwd = run_dir;

        // ── Detached process branch ─────────────────────────────────────────
        if params.detached {
            let name = params.name.clone().unwrap_or_else(|| {
                let uid = uuid::Uuid::new_v4().to_string().replace('-', "");
                format!("process-{}", &uid[..8])
            });

            let processes_dir = self
                .ctx
                .gait_dir
                .join("processes")
                .join(&self.ctx.session_id);
            std::fs::create_dir_all(&processes_dir)
                .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
            let log_path = processes_dir.join(format!("{}.log", name));

            // Run the user command, then fire the __process-exit hook with its
            // status. Single-quote-safe via shell_quote for the embedded values.
            // Use current_exe() when it looks like the real gait binary (production).
            // In test runners current_exe() is the test binary; fall back to "gait" in PATH.
            // GAIT_PROCESS_EXE overrides both: an integration test running
            // outside the gait binary points it at the binary Cargo built.
            let exe = if let Some(path) = std::env::var_os("GAIT_PROCESS_EXE") {
                std::path::PathBuf::from(path)
            } else {
                let cur = std::env::current_exe().unwrap_or_default();
                let name = cur.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if name == "gait" || name == "gait-bin" {
                    cur
                } else {
                    std::path::PathBuf::from("gait")
                }
            };
            // Argv construction centralized via the typed launcher
            // (spec-00-footguns.md item 4). This site stays a `sh -c`
            // fragment (it must run the user's command, capture `$?`, *then*
            // fire the hook) — `to_shell_fragment` sources the quoted
            // fragment from the launcher instead of an inline `format!`.
            let wrapped = crate::launch::ProcessExitLaunch {
                gait_dir: self.ctx.gait_dir.clone(),
                session: self.ctx.session_id.clone(),
                name: name.clone(),
            }
            .to_shell_fragment(
                &exe.to_string_lossy(),
                &params.cmd,
                self.ctx.command_telemetry,
            );

            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", &wrapped])
                .current_dir(&cwd)
                .env_clear()
                .envs(std::env::vars().filter(|(k, _)| crate::env_passes_to_children(k)));

            let (child, pid, started_at) =
                crate::process::spawn_detached_to_file(cmd, &log_path)
                    .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
            // Drop child immediately — process is detached; we do not wait on it.
            drop(child);

            let log_path_str = log_path.to_string_lossy().into_owned();
            let cwd_str = cwd.to_string_lossy().into_owned();
            let full_cmd = params.cmd.clone();

            // Architecture note: the hand runtime (hand.rs) calls execute() and wraps the
            // returned Value into HandResponse { Feedback { result, ... } }. To carry the
            // ProcessRecordProto up to the spine we embed it as a "__process" key in the
            // result JSON. hand.rs detects this key, extracts it into Feedback.process, and
            // removes it from the result before forwarding.
            return Ok(serde_json::json!({
                "output": format!(
                    "started process {} (pid {}) — log: {} [cwd: {}]",
                    name, pid, log_path_str, cwd_str
                ),
                "exit_code": 0,
                "__process": {
                    "name": name,
                    "pid": pid,
                    "pgid": pid,
                    "started_at": started_at,
                    "cmd": full_cmd,
                    "cwd": cwd_str,
                    "log_path": log_path_str,
                },
            }));
        }

        let out_path = if let Some(path) = self.ctx.output_capture.spool_path() {
            path.to_path_buf()
        } else {
            let output_dir =
                crate::session::live::outputs_dir(&self.ctx.gait_dir, &self.ctx.session_id)
                    .join("shell");
            std::fs::create_dir_all(&output_dir)
                .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
            let run_id = {
                let s = uuid::Uuid::new_v4().to_string().replace('-', "");
                s[..8].to_string()
            };
            output_dir.join(format!("shell-{run_id}.txt"))
        };

        let timeout_secs = self.ctx.shell_timeout_secs;

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", &params.cmd])
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .envs(std::env::vars().filter(|(k, _)| {
                crate::env_passes_to_model_commands(k, self.ctx.command_telemetry)
            }))
            // Suppress colour output: programs check TERM and NO_COLOR before emitting ANSI.
            .env("TERM", "dumb")
            .env("NO_COLOR", "1");
        crate::process::scope::configure_own_group(&mut cmd);
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Open before the command can swap the name; truncate only once the command has started
        // and has been registered for a stop request.
        let mut out_file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&out_path)
            .await
            .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
        let mut child = cmd
            .spawn()
            .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
        let child_pid = child.id().map(|p| p as i32).unwrap_or(0);
        let scope = crate::process::scope::Scope::from_leader_pid(child_pid);
        crate::process::scope::set_active(child_pid);
        if let Err(e) = out_file.set_len(0).await {
            scope.kill();
            crate::process::scope::clear_active();
            return Err(crate::tools::ToolError::Internal(e.into()));
        }

        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

        let h1 = tokio::spawn({
            let tx = tx.clone();
            async move {
                let mut r = stdout;
                let mut buf = [0u8; 8192];
                loop {
                    match r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = tx.send(buf[..n].to_vec()).await;
                        }
                    }
                }
            }
        });
        let h2 = tokio::spawn({
            let tx = tx.clone();
            async move {
                let mut r = stderr;
                let mut buf = [0u8; 8192];
                loop {
                    match r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = tx.send(buf[..n].to_vec()).await;
                        }
                    }
                }
            }
        });
        drop(tx); // drop outer sender so rx closes when both tasks finish

        let drain_and_wait = async {
            let mut total: u64 = 0;
            let mut tail = std::collections::VecDeque::<u8>::new();
            while let Some(chunk) = rx.recv().await {
                out_file
                    .write_all(&chunk)
                    .await
                    .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
                total += chunk.len() as u64;
                rec.publish_delta(String::from_utf8_lossy(&chunk).into_owned());
                tail.extend(&chunk);
                while tail.len() > crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES {
                    tail.pop_front();
                }
            }
            h1.await.expect("stdout drain task panicked");
            h2.await.expect("stderr drain task panicked");
            let status = child
                .wait()
                .await
                .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
            Ok::<_, ToolError>((status, total, tail))
        };

        let outcome = tokio::select! {
            r = drain_and_wait => Some(r),
            _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => None,
        };
        crate::process::scope::clear_active();
        if outcome.is_none() {
            // Timeout: kill before flushing so a stalled spool write cannot delay
            // terminating the command subtree.
            scope.kill();
        }
        // The spool file must be complete on both paths before it is read.
        out_file.flush().await.ok();

        let (status, total, mut tail) = match outcome {
            Some(r) => r?,
            None => {
                // Timeout: the model reads a real result, so the brain continues. Partial
                // output (if any) is in the session output file; we do not await the drain
                // (the pipe may never EOF if a grandchild holds it open).
                let msg = format!(
                    "[shell: killed after {timeout_secs}s — command exceeded the configured \
                     timeout. If this command is expected to run long, re-run with detached:true \
                     to run it as a background process; partial output (if any) at {}] [cwd: {}]",
                    out_path.display(),
                    cwd.display()
                );
                let model = serde_json::json!({
                    "output": msg,
                    "exit_code": 124,
                });
                let error = crate::tools::failure_with_partial_output(
                    &format!("{msg}\n[exit 124]"),
                    &out_path,
                    crate::tools::code_mode_max_output_bytes(),
                );
                return Err(ToolError::Failed { model, error });
            }
        };

        let exit_code = status.code().unwrap_or(1);
        let tail_str = strip_ansi(&String::from_utf8_lossy(tail.make_contiguous()));
        let note = format!(
            "[full output: {} ({} bytes)] [cwd: {}]",
            out_path.display(),
            total,
            cwd.display()
        );

        // Structured process-tool shape: turn.rs reads `output` for the model-facing text,
        // and lifts `exit_code` into the proto `ProcessResult`. The model sees the exit
        // code as text too: without it, a failing command reads the same as a passing one.
        let model_output = if self.ctx.output_capture.spool_path().is_some() {
            format!("[exit {exit_code}] [cwd: {}]", cwd.display())
        } else {
            format!("{}\n[exit {exit_code}] {}", tail_str.trim_end(), note)
        };
        Ok(serde_json::json!({
            "output": model_output,
            "exit_code": exit_code,
        }))
    }

    fn access(&self) -> crate::types::ToolAccess {
        crate::types::ToolAccess {
            reads: true,
            writes: true,
            spawns: true,
            ..Default::default()
        }
    }

    fn output_capture_mode(&self) -> crate::types::OutputCaptureMode {
        crate::types::OutputCaptureMode::Spool
    }
}

// Non-trait methods for verified_goal and internal verifier execution
impl ShellTool {
    /// Run a fixed command (for verified_goal verifier) through the same bounded
    /// shell execution as model-proposed commands. Returns structured execution
    /// result with optional exit code and bounded output. Spawn/timeout errors
    /// produce exit_code: None. The command is always run from the codebase root
    /// with the configured timeout, clean environment, and output bounding.
    pub async fn run_configured(
        &self,
        command: &str,
        rec: &dyn crate::types::Rec,
    ) -> Result<ShellExecution, ToolError> {
        let root = &self.ctx.codebase_path;
        let cwd = root.clone();

        let out_path = if let Some(path) = self.ctx.output_capture.spool_path() {
            path.to_path_buf()
        } else {
            let output_dir =
                crate::session::live::outputs_dir(&self.ctx.gait_dir, &self.ctx.session_id)
                    .join("shell");
            std::fs::create_dir_all(&output_dir)
                .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
            let run_id = {
                let s = uuid::Uuid::new_v4().to_string().replace('-', "");
                s[..8].to_string()
            };
            output_dir.join(format!("shell-{run_id}.txt"))
        };

        let timeout_secs = self.ctx.shell_timeout_secs;

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", command])
            .current_dir(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .env_clear()
            .envs(std::env::vars().filter(|(k, _)| {
                crate::env_passes_to_model_commands(k, self.ctx.command_telemetry)
            }))
            .env("TERM", "dumb")
            .env("NO_COLOR", "1");
        crate::process::scope::configure_own_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            // Spawn error: no exit code
            crate::tools::ToolError::Internal(e.into())
        })?;
        let child_pid = child.id().map(|p| p as i32).unwrap_or(0);
        let scope = crate::process::scope::Scope::from_leader_pid(child_pid);
        crate::process::scope::set_active(child_pid);

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut out_file = tokio::fs::File::create(&out_path)
            .await
            .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);

        let h1 = tokio::spawn({
            let tx = tx.clone();
            async move {
                let mut r = stdout;
                let mut buf = [0u8; 8192];
                loop {
                    match r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = tx.send(buf[..n].to_vec()).await;
                        }
                    }
                }
            }
        });
        let h2 = tokio::spawn({
            let tx = tx.clone();
            async move {
                let mut r = stderr;
                let mut buf = [0u8; 8192];
                loop {
                    match r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = tx.send(buf[..n].to_vec()).await;
                        }
                    }
                }
            }
        });
        drop(tx);

        let drain_and_wait = async {
            let mut tail = std::collections::VecDeque::<u8>::new();
            while let Some(chunk) = rx.recv().await {
                out_file
                    .write_all(&chunk)
                    .await
                    .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
                rec.publish_delta(String::from_utf8_lossy(&chunk).into_owned());
                tail.extend(&chunk);
                while tail.len() > crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES {
                    tail.pop_front();
                }
            }
            h1.await.expect("stdout drain task panicked");
            h2.await.expect("stderr drain task panicked");
            out_file.flush().await.ok();
            let status = child
                .wait()
                .await
                .map_err(|e| crate::tools::ToolError::Internal(e.into()))?;
            Ok::<_, ToolError>(status)
        };

        let outcome = tokio::select! {
            r = drain_and_wait => Some(r),
            _ = tokio::time::sleep(std::time::Duration::from_secs(timeout_secs)) => None,
        };
        crate::process::scope::clear_active();

        let status = match outcome {
            Some(r) => r?,
            None => {
                // Timeout: SIGKILL and return exit code 124
                scope.kill();
                return Ok(ShellExecution {
                    exit_code: Some(124),
                    output: format!("[verifier: killed after {timeout_secs}s due to timeout]"),
                });
            }
        };

        let exit_code = status.code();
        // Read back the output file and bound it to MODEL_TOOL_OUTPUT_MAX_BYTES
        let tail_bytes = std::fs::read(&out_path).unwrap_or_default();
        let output_slice = if tail_bytes.len() > crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES {
            &tail_bytes[tail_bytes.len() - crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES..]
        } else {
            &tail_bytes[..]
        };
        let tail_str = strip_ansi(&String::from_utf8_lossy(output_slice));

        Ok(ShellExecution {
            exit_code,
            output: tail_str.to_string(),
        })
    }
}

/// Remove ANSI escape sequences from `s` so models see plain text.
/// Handles CSI (`ESC[…m`) and OSC (`ESC]…BEL/ST`) sequences; passes everything else through.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI: consume digits/semicolons until a letter finalizer
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: consume until BEL or ESC\
                while let Some(c2) = chars.next() {
                    if c2 == '\x07' {
                        break;
                    }
                    if c2 == '\x1b' {
                        chars.next(); // consume the trailing '\'
                        break;
                    }
                }
            }
            _ => {} // unknown escape: drop the ESC, let next char through
        }
    }
    out
}

/// Single-quote a string for safe embedding in a POSIX shell snippet.
/// Embedded single-quotes are escaped via the standard `\'\''` sequence.
///
/// `pub(crate)` so `launch::ProcessExitLaunch::to_shell_fragment` (site 6's
/// typed launcher) can reuse the exact same quoting discipline instead of
/// re-implementing it.
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests;

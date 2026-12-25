use crate::tools::ToolCtx;
use crate::tools::ToolError;
use crate::types::{ExecutionMode, Tool};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::io::Write as _;
use std::path::PathBuf;

#[derive(Deserialize, JsonSchema)]
struct GrepParams {
    /// The regex pattern to search for in file contents
    pattern: String,
    /// Directory or file to search (relative to codebase root). Defaults to entire codebase.
    path: Option<String>,
    /// File glob pattern to include (e.g. "*.rs", "*.{ts,tsx}")
    include: Option<String>,
}

pub struct GrepTool {
    ctx: ToolCtx,
    parameters: Value,
}

impl GrepTool {
    pub fn new(ctx: ToolCtx) -> Self {
        let parameters = crate::tools::inject_filter(
            crate::tools::make_schema::<GrepParams>(),
            crate::types::OutputFilter::Both,
        );
        Self { ctx, parameters }
    }
}

/// Returns None if rg cannot be started (caller falls back to regex_search).
/// Returns Some(matches) — possibly empty — when rg ran and produced an authoritative result.
/// rg exit codes: 0 = matches found, 1 = no matches; any other code is an error
/// carrying rg's stderr, never an empty result.
async fn rg_search(
    program: &std::path::Path,
    pattern: &str,
    search_path: &std::path::Path,
    include: Option<&str>,
    timeout_secs: u64,
    output_path: &std::path::Path,
    excluded_root: &std::path::Path,
) -> anyhow::Result<Option<bool>> {
    if search_path.starts_with(excluded_root) {
        std::fs::File::create(output_path)?;
        return Ok(Some(false));
    }

    let mut cmd = tokio::process::Command::new(program);
    cmd.args([
        "-nH",
        "--hidden",
        "--no-heading",
        "--no-messages",
        "--regexp",
        pattern,
    ]);
    if let Some(inc) = include {
        cmd.args(["--glob", inc]);
    }
    if let Some(exclusion) = rg_exclusion_glob(search_path, excluded_root) {
        cmd.args(["--glob", &exclusion]);
    }
    cmd.arg(search_path);
    cmd.current_dir(if search_path.is_dir() {
        search_path
    } else {
        search_path.parent().unwrap_or(search_path)
    });
    // Without this, a timeout only bounds the *wait* — tokio's default is to
    // NOT kill the child on drop, so dropping the timed-out output() future
    // leaves rg running as an orphan reaped whenever it eventually exits on
    // its own. That's the exact process-escape class this plan exists to fix.
    cmd.kill_on_drop(true);
    let output_file = std::fs::File::create(output_path)?;
    cmd.stdout(std::process::Stdio::from(output_file))
        .stderr(std::process::Stdio::piped());

    // `output()` would replace the stdout file with a pipe, so the matches
    // written before a timeout would be lost; spawn and read stderr ourselves.
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        // NotFound (rg not installed) and PermissionDenied (a blocked PATH
        // folder) both mean rg could not be started at all — fall back.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            return Ok(None)
        }
        Err(error) => return Err(error.into()),
    };
    let mut stderr_pipe = child.stderr.take();
    let status = match tokio::time::timeout(
        std::time::Duration::from_secs(timeout_secs),
        child.wait(),
    )
    .await
    {
        Ok(Ok(status)) => status,
        Ok(Err(error)) => return Err(error.into()),
        Err(_) => anyhow::bail!("ripgrep search timed out after {timeout_secs}s"),
    };
    let mut stderr = Vec::new();
    if let Some(pipe) = stderr_pipe.as_mut() {
        tokio::io::AsyncReadExt::read_to_end(pipe, &mut stderr).await?;
    }
    match status.code() {
        Some(0) => Ok(Some(true)),
        Some(1) => Ok(Some(false)),
        // rg exits 2 when any file it met was unreadable (a denied file
        // under the seal), even when it still wrote matches. Matches it did
        // write are a usable answer; only a failure with nothing found is an error.
        _ if output_path_has_content(output_path) => Ok(Some(true)),
        _ => {
            let stderr = String::from_utf8_lossy(&stderr);
            let message = format!("ripgrep failed ({status}): {}", stderr.trim());
            if stderr.contains("error parsing glob") {
                return Err(RgGlobRejected(message).into());
            }
            anyhow::bail!(message)
        }
    }
}

/// rg refused the include glob. Carries rg's own message, which is what is
/// reported unless the stricter `compile_include` also rejects the glob.
#[derive(Debug)]
struct RgGlobRejected(String);

impl std::fmt::Display for RgGlobRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RgGlobRejected {}

fn output_path_has_content(output_path: &std::path::Path) -> bool {
    std::fs::metadata(output_path).is_ok_and(|m| m.len() > 0)
}

/// The one place that validates a grep pattern, with the one message both
/// engines share: a bad pattern is rejected before any search runs.
fn invalid_regex_error(pattern: &str) -> Option<anyhow::Error> {
    regex::Regex::new(pattern)
        .err()
        .map(|error| anyhow::anyhow!("Invalid regex pattern: {error}"))
}

fn rg_exclusion_glob(
    search_path: &std::path::Path,
    excluded_root: &std::path::Path,
) -> Option<String> {
    let search_root = if search_path.is_dir() {
        search_path
    } else {
        search_path.parent()?
    };
    let relative = excluded_root.strip_prefix(search_root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    let relative = relative.to_string_lossy().replace('\\', "/");
    let escaped = relative
        .chars()
        .fold(String::new(), |mut escaped, character| {
            if matches!(character, '*' | '?' | '[' | ']' | '{' | '}') {
                escaped.push('\\');
            }
            escaped.push(character);
            escaped
        });
    Some(format!("!{escaped}/**"))
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some(relative_close) = pattern[open + 1..].find('}') else {
        return vec![pattern.to_string()];
    };
    let close = open + 1 + relative_close;
    let choices = &pattern[open + 1..close];
    if !choices.contains(',') {
        return vec![pattern.to_string()];
    }

    choices
        .split(',')
        .flat_map(|choice| {
            let expanded = format!("{}{}{}", &pattern[..open], choice, &pattern[close + 1..]);
            expand_braces(&expanded)
        })
        .collect()
}

fn compile_include(include: Option<&str>) -> anyhow::Result<Vec<glob::Pattern>> {
    include
        .map(expand_braces)
        .unwrap_or_default()
        .into_iter()
        .map(|pattern| {
            glob::Pattern::new(&pattern)
                .map_err(|error| anyhow::anyhow!("Invalid include glob: {error}"))
        })
        .collect()
}

fn included(patterns: &[glob::Pattern], path: &std::path::Path, root: &std::path::Path) -> bool {
    if patterns.is_empty() {
        return true;
    }
    let relative = path.strip_prefix(root).unwrap_or(path);
    patterns.iter().any(|pattern| {
        pattern.matches_path(relative)
            || relative
                .file_name()
                .is_some_and(|name| pattern.matches_path(std::path::Path::new(name)))
    })
}

fn regex_search(
    pattern: &str,
    search_path: &std::path::Path,
    include: Option<&str>,
    output_path: &std::path::Path,
    excluded_root: &std::path::Path,
) -> anyhow::Result<(bool, usize)> {
    let re = regex::Regex::new(pattern).map_err(|_| {
        invalid_regex_error(pattern).expect("an invalid pattern must produce an error")
    })?;
    let include = compile_include(include)?;
    let mut output = std::io::BufWriter::new(std::fs::File::create(output_path)?);
    let mut found = false;
    let mut skipped = 0usize;
    let search_root = if search_path.is_dir() {
        search_path
    } else {
        search_path.parent().unwrap_or(search_path)
    };
    let files = walkdir::WalkDir::new(search_path)
        .into_iter()
        .filter_entry(|entry| !entry.path().starts_with(excluded_root));
    for entry in files {
        // A walk or read failure is a failed search, not "no match": it must
        // surface as an error. Binary (non-UTF-8) files are not text to search.
        let entry = entry.map_err(|error| anyhow::anyhow!("grep walk failed: {error}"))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !included(&include, path, search_root) {
            continue;
        }
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            // Binary files are not text; a permission-denied file is one the
            // sandbox withholds. Skipping it must not fail the whole
            // grep, but it is counted so the result can say so.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::InvalidData | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    skipped += 1;
                }
                continue;
            }
            Err(error) => {
                anyhow::bail!("grep could not read {}: {error}", path.display())
            }
        };
        for (i, line) in content.lines().enumerate() {
            if re.is_match(line) {
                found = true;
                writeln!(output, "{}:{}:{}", path.display(), i + 1, line)?;
            }
        }
    }
    output.flush()?;
    Ok((found, skipped))
}

fn grep_error_result(
    output_path: &std::path::Path,
    error: &anyhow::Error,
) -> Result<Value, ToolError> {
    let mut output = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(output_path)
        .map_err(|write_error| ToolError::Internal(write_error.into()))?;
    writeln!(output, "\n[grep error: {error}]")
        .map_err(|write_error| ToolError::Internal(write_error.into()))?;
    output
        .flush()
        .map_err(|write_error| ToolError::Internal(write_error.into()))?;
    let msg = format!("[grep error: {error}]");
    let failure = crate::tools::failure_with_partial_output(
        &msg,
        output_path,
        crate::tools::code_mode_max_output_bytes(),
    );
    Err(ToolError::Failed {
        model: Value::String(msg),
        error: failure,
    })
}

#[async_trait::async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> &str {
        "Search for a regex pattern across files in the codebase. Returns matching lines with file and line number."
    }
    fn parameters(&self) -> &Value {
        &self.parameters
    }
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    fn output_filter(&self) -> crate::types::OutputFilter {
        crate::types::OutputFilter::Parse
    }

    async fn execute(&self, args: Value, _rec: &dyn crate::types::Rec) -> Result<Value, ToolError> {
        self.search(std::path::Path::new("rg"), args).await
    }

    fn access(&self) -> crate::types::ToolAccess {
        crate::types::ToolAccess {
            reads: true,
            ..Default::default()
        }
    }

    fn output_capture_mode(&self) -> crate::types::OutputCaptureMode {
        crate::types::OutputCaptureMode::Spool
    }

    fn scope_targets(&self, args: &serde_json::Value) -> Vec<(PathBuf, crate::types::Dimension)> {
        // `path` constrains the search root. No explicit path = codebase root (in ceiling).
        // `pattern` is a regex pattern, not a concrete path — not checked here.
        let resolved = match args.get("path").and_then(|v| v.as_str()) {
            Some(p) if std::path::Path::new(p).is_absolute() => PathBuf::from(p),
            Some(p) => self.ctx.codebase_path.join(p),
            None => return vec![],
        };
        vec![(resolved, crate::types::Dimension::Read)]
    }
}

impl GrepTool {
    /// The whole grep run, parameterized over which `rg` binary to start.
    /// Tests pass a fake rg here; `execute` passes the real one.
    async fn search(&self, rg_program: &std::path::Path, args: Value) -> Result<Value, ToolError> {
        let params: GrepParams = serde_json::from_value(args)
            .map_err(|e| crate::tools::ToolError::InvalidParams(e.to_string()))?;

        let resolved = match &params.path {
            Some(p) if std::path::Path::new(p).is_absolute() => PathBuf::from(p),
            Some(p) => self.ctx.codebase_path.join(p),
            None => self.ctx.codebase_path.clone(),
        };

        let timeout_secs = self.ctx.tool_timeout_secs;
        let output_path = match self.ctx.output_capture.spool_path() {
            Some(path) => path.to_path_buf(),
            None => crate::tools::prepare_tool_output_path(
                &self.ctx.gait_dir,
                &self.ctx.session_id,
                self.name(),
            )
            .map_err(|error| crate::tools::ToolError::Internal(error.into()))?,
        };
        // Start every run from an empty output file: without this, an early
        // error path (checked below) would append to the capture placeholder.
        // Later engines truncate again themselves; a timed-out rg's partial
        // matches are appended to by `grep_error_result` after the truncation
        // it performs, so they survive.
        std::fs::File::create(&output_path)
            .map_err(|error| crate::tools::ToolError::Internal(error.into()))?;
        let excluded_root =
            crate::session::live::outputs_dir(&self.ctx.gait_dir, &self.ctx.session_id);
        // The pattern is checked once, before either engine runs, so a bad
        // pattern is reported the same whether rg or the fallback searches.
        if let Some(error) = invalid_regex_error(&params.pattern) {
            return grep_error_result(&output_path, &error);
        }
        let rg_result = rg_search(
            rg_program,
            &params.pattern,
            &resolved,
            params.include.as_deref(),
            timeout_secs,
            &output_path,
            &excluded_root,
        )
        .await;
        // Set only by the fallback engine; rg gives no count of the files it
        // could not read, so the skip trailer is fallback-only.
        let mut skipped = 0usize;
        let found = match rg_result {
            Err(error) => {
                // rg accepts glob syntax the `glob` crate refuses. Only when
                // rg itself rejected the include glob do we validate it with
                // the stricter engine and, if that also fails, report the
                // include error instead of rg's.
                if params.include.is_some() && error.downcast_ref::<RgGlobRejected>().is_some() {
                    if let Err(include_error) = compile_include(params.include.as_deref()) {
                        return grep_error_result(&output_path, &include_error);
                    }
                }
                return grep_error_result(&output_path, &error);
            }
            Ok(result) => match result {
                Some(found) => found, // rg ran — authoritative (even if empty)
                None => match regex_search(
                    &params.pattern,
                    &resolved,
                    params.include.as_deref(),
                    &output_path,
                    &excluded_root,
                ) {
                    Ok((found, skipped_in_walk)) => {
                        skipped = skipped_in_walk;
                        found
                    }
                    Err(error) => return grep_error_result(&output_path, &error),
                }, // rg unavailable/errored — fall back
            },
        };
        // Files the sandbox withheld by name are skipped, never silently: the
        // count is reported as one final line, with or without matches.
        let trailer = (skipped > 0).then(|| {
            format!("[grep] {skipped} files were not readable under the sandbox and were skipped.")
        });

        if !found {
            let mut no_match = String::from("No files found");
            if let Some(trailer) = &trailer {
                no_match.push('\n');
                no_match.push_str(trailer);
            }
            // The finalize pipeline replaces the model text with the spooled
            // file contents, so the trailer must live in the file as well as
            // the returned string.
            crate::tools::archive_text(output_path, &no_match)
                .map_err(|error| crate::tools::ToolError::Internal(error.into()))?;
            return Ok(Value::String(no_match));
        }

        if let Some(trailer) = &trailer {
            let mut output = std::fs::OpenOptions::new()
                .append(true)
                .open(&output_path)
                .map_err(|error| crate::tools::ToolError::Internal(error.into()))?;
            // Matches are written with `writeln!`, so the file already ends in
            // a newline and the trailer lands as its last line.
            writeln!(output, "{trailer}")
                .map_err(|error| crate::tools::ToolError::Internal(error.into()))?;
        }
        let tail = trailer
            .map(|trailer| format!("\n{trailer}"))
            .unwrap_or_default();
        crate::tools::full_output_for_existing(output_path.clone())
            .map_err(|error| crate::tools::ToolError::Internal(error.into()))?;
        Ok(Value::String(format!(
            "[grep output captured at {}]{tail}",
            output_path.display()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolCtx;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn make_ctx(dir: &TempDir) -> ToolCtx {
        ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "test".into(),
        )
    }

    async fn execute_finalized(dir: &TempDir, args: serde_json::Value) -> serde_json::Value {
        let output_path =
            crate::session::live::outputs_dir(dir.path(), "test").join("tools/test/grep.txt");
        std::fs::create_dir_all(output_path.parent().unwrap()).unwrap();
        let capture = crate::tools::OutputCapture::create(output_path).unwrap();
        let tool = GrepTool::new(make_ctx(dir).with_output_spool(capture.path().to_path_buf()));
        let raw = tool
            .execute(args, &crate::Recorder::detached())
            .await
            .unwrap();
        crate::tools::archive_and_prepare_model_value(raw, capture)
            .unwrap()
            .0
    }

    #[tokio::test]
    async fn finds_pattern_in_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("foo.rs"),
            "fn main() {\n    println!(\"hello world\");\n}",
        )
        .unwrap();

        let result = execute_finalized(&dir, serde_json::json!({ "pattern": "println" })).await;
        let text = result.as_str().unwrap();
        assert!(text.contains("foo.rs"), "got: {text}");
        assert!(text.contains("println"), "got: {text}");
    }

    #[tokio::test]
    async fn returns_no_files_found_when_no_match() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let result =
            execute_finalized(&dir, serde_json::json!({ "pattern": "zzz_not_present" })).await;
        let text = result.as_str().unwrap();
        assert!(text.contains("No files found"));
        assert!(text.contains("[full output:"));
    }

    #[tokio::test]
    async fn empty_pattern_archives_every_match_but_bounds_model_preview() {
        let dir = TempDir::new().unwrap();
        let match_count = 5_000;
        let content = (0..match_count)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join("many.txt"), content).unwrap();

        let result = execute_finalized(
            &dir,
            serde_json::json!({ "pattern": "", "include": "*.txt" }),
        )
        .await;
        let text = result.as_str().unwrap();
        assert!(text.contains("Tool output truncated by Gait"));
        assert!(text.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES);
        let full_output = crate::tools::full_output_from_text(text, dir.path(), "test")
            .expect("model preview should expose the complete output file");
        let full = std::fs::read_to_string(full_output.path).unwrap();
        assert_eq!(full.lines().count(), match_count);
        assert!(full.contains("line 4999"));
    }

    #[tokio::test]
    async fn respects_path_argument() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a.txt"), "needle").unwrap();
        std::fs::write(dir.path().join("b.txt"), "needle").unwrap();

        let result = execute_finalized(
            &dir,
            serde_json::json!({
                "pattern": "needle",
                "path": "sub"
            }),
        )
        .await;
        let text = result.as_str().unwrap();
        assert!(text.contains("a.txt"), "got: {text}");
        assert!(!text.contains("b.txt"), "got: {text}");
    }

    #[test]
    fn schema_has_parse_array_field() {
        let tool = GrepTool::new(ToolCtx::new(
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp"),
            "test".into(),
        ));
        let params = tool.parameters();
        assert_eq!(
            params["properties"]["parse"]["type"].as_str().unwrap(),
            "array",
            "parse should be array type: {}",
            params
        );
    }
    #[tokio::test]
    async fn rg_search_times_out_on_hung_process() {
        // A pattern that would make `rg` hang forever isn't practical to construct
        // portably, so we exercise the timeout path directly: 0-second timeout
        // guarantees the `tokio::time::timeout` wrapper fires before `rg` (which
        // always takes >0ms to fork+exec) can return. This only exercises the
        // timeout branch if `rg` is actually on PATH — if it's absent, rg_search
        // takes the "rg not installed" branch instead and returns Ok(None), which
        // would fail the assertions below with a confusing message. Skip cleanly
        // in that case rather than false-failing.
        if tokio::process::Command::new("rg")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            eprintln!("skipping: rg not on PATH");
            return;
        }
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle").unwrap();
        let result = rg_search(
            std::path::Path::new("rg"),
            "needle",
            dir.path(),
            None,
            0,
            &dir.path().join("grep-output.txt"),
            &dir.path().join("excluded"),
        )
        .await;
        assert!(result.is_err(), "expected timeout error, got: {result:?}");
        assert!(
            result.unwrap_err().to_string().contains("timed out"),
            "error should mention timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_rg_that_may_not_be_started_falls_back() {
        // A non-executable fake rg fails to start with PermissionDenied when a
        // PATH folder is blocked; the caller must fall back to its own search.
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle").unwrap();
        let fake_rg = dir.path().join("fake-rg");
        std::fs::write(&fake_rg, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o644)).unwrap();
        let output_path = dir.path().join("grep-output.txt");
        let excluded = dir.path().join("excluded");
        let result = rg_search(
            &fake_rg,
            "needle",
            dir.path(),
            None,
            30,
            &output_path,
            &excluded,
        )
        .await
        .unwrap();
        assert_eq!(result, None, "an unstartable rg must fall back, not error");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_reports_an_rg_failure_instead_of_no_files_found() {
        // A fake rg that fails the way a sealed rg does: exit 2 with a message.
        // The search must come back as an error carrying that message, never as
        // "No files found".
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle").unwrap();
        let fake_rg = dir.path().join("fake-rg");
        std::fs::write(&fake_rg, "#!/bin/sh\necho 'fake rg: boom' >&2\nexit 2\n").unwrap();
        std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output_path = dir.path().join("grep-output.txt");
        let excluded = dir.path().join("excluded");
        let result = rg_search(
            &fake_rg,
            "needle",
            dir.path(),
            None,
            30,
            &output_path,
            &excluded,
        )
        .await;
        let error = result.expect_err("an rg exit 2 must be an error, not an empty result");
        assert!(
            error.to_string().contains("fake rg: boom"),
            "the error must carry rg's stderr: {error}"
        );
    }

    #[test]
    fn regex_fallback_honors_include_and_excludes_session_outputs() {
        let dir = TempDir::new().unwrap();
        let output_root = crate::session::live::outputs_dir(dir.path(), "test");
        std::fs::create_dir_all(&output_root).unwrap();
        std::fs::write(dir.path().join("keep.rs"), "needle").unwrap();
        std::fs::write(dir.path().join("skip.txt"), "needle").unwrap();
        std::fs::write(output_root.join("old.rs"), "needle").unwrap();
        let output_path = output_root.join("grep.txt");

        assert!(
            regex_search(
                "needle",
                dir.path(),
                Some("*.rs"),
                &output_path,
                &output_root,
            )
            .unwrap()
            .0
        );

        let output = std::fs::read_to_string(output_path).unwrap();
        assert!(output.contains("keep.rs"));
        assert!(!output.contains("skip.txt"));
        assert!(!output.contains("old.rs"));
    }

    #[test]
    fn regex_fallback_expands_braced_include() {
        let dir = TempDir::new().unwrap();
        let output_root = dir.path().join("excluded");
        std::fs::write(dir.path().join("one.ts"), "needle").unwrap();
        std::fs::write(dir.path().join("two.tsx"), "needle").unwrap();
        std::fs::write(dir.path().join("skip.js"), "needle").unwrap();
        let output_path = dir.path().join("grep.txt");

        assert!(
            regex_search(
                "needle",
                dir.path(),
                Some("*.{ts,tsx}"),
                &output_path,
                &output_root,
            )
            .unwrap()
            .0
        );

        let output = std::fs::read_to_string(output_path).unwrap();
        assert!(output.contains("one.ts"));
        assert!(output.contains("two.tsx"));
        assert!(!output.contains("skip.js"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skipped_unreadable_files_are_counted_in_the_result() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("open.txt"), "needle").unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "needle").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
        let output_root = dir.path().join("excluded");
        let output_path = dir.path().join("grep.txt");

        // Fallback engine: the unreadable file is skipped but counted.
        let (found, skipped) =
            regex_search("needle", dir.path(), None, &output_path, &output_root).unwrap();
        assert!(found);
        assert_eq!(skipped, 1, "the unreadable file must be counted");

        // End-to-end: only when rg is absent does execute take the fallback,
        // and then the result text must carry the skip trailer.
        if tokio::process::Command::new("rg")
            .arg("--version")
            .output()
            .await
            .is_ok()
        {
            eprintln!("rg present; end-to-end trailer check skipped");
            return;
        }
        let result = execute_finalized(&dir, serde_json::json!({ "pattern": "needle" })).await;
        let text = result.as_str().unwrap();
        assert!(
            // The finalize pipeline replaces the tool text with the spooled
            // file contents (plus a "[full output: ...]" note), so assert on
            // the trailer line itself, after the matches.
            text.contains("[grep] 1 files were not readable under the sandbox and were skipped."),
            "got: {text}"
        );
        assert!(text.contains("open.txt:1:needle"), "got: {text}");
    }

    #[test]
    fn a_directory_walk_failure_is_still_an_error() {
        let dir = TempDir::new().unwrap();
        let missing = dir.path().join("does-not-exist");
        let output_path = dir.path().join("grep.txt");

        let result = regex_search("needle", &missing, None, &output_path, &dir.path());
        let error = result.expect_err("a walk failure must be an error, not an empty result");
        assert!(
            error.to_string().contains("grep walk failed"),
            "error should explain the walk failure: {error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bad_input_is_reported_the_same_with_rg() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "needle").unwrap();
        let output_path = dir.path().join("grep.txt");
        let capture = crate::tools::OutputCapture::create(output_path).unwrap();
        let tool = GrepTool::new(make_ctx(&dir).with_output_spool(capture.path().to_path_buf()));

        let make_fake_rg = |script: &str| {
            let fake_rg = dir.path().join("fake-rg");
            std::fs::write(&fake_rg, script).unwrap();
            std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o755)).unwrap();
            fake_rg
        };
        async fn run(
            tool: &GrepTool,
            rg: &std::path::Path,
            args: serde_json::Value,
        ) -> Result<serde_json::Value, ToolError> {
            tool.search(rg, args).await
        }

        // A bad regex is rejected before rg runs, with the same message.
        let rg = make_fake_rg("#!/bin/sh\necho boom >&2\nexit 2\n");
        let err = run(&tool, &rg, serde_json::json!({ "pattern": "(" }))
            .await
            .expect_err("a bad pattern must be an error");
        let msg = match err {
            ToolError::Failed { model, .. } => model.as_str().unwrap().to_string(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(
            msg.starts_with("[grep error: Invalid regex pattern: "),
            "got: {msg}"
        );

        // A bad include is validated only when rg rejects it, so the message
        // is the include one even though rg failed on the glob too.
        let rg = make_fake_rg(
            "#!/bin/sh\necho \"rg: error parsing glob '[': unclosed character class\" >&2\nexit 2\n",
        );
        let err = run(
            &tool,
            &rg,
            serde_json::json!({ "pattern": "a", "include": "[" }),
        )
        .await
        .expect_err("a bad include must be an error");
        let msg = match err {
            ToolError::Failed { model, .. } => model.as_str().unwrap().to_string(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(
            msg.starts_with("[grep error: Invalid include glob: "),
            "got: {msg}"
        );

        // An include rg accepts but the glob crate refuses is not rewritten:
        // rg's own failure stands.
        let rg = make_fake_rg("#!/bin/sh\necho boom >&2\nexit 2\n");
        let err = run(
            &tool,
            &rg,
            serde_json::json!({ "pattern": "a", "include": "**.rs" }),
        )
        .await
        .expect_err("an rg failure must be an error");
        let msg = match err {
            ToolError::Failed { model, .. } => model.as_str().unwrap().to_string(),
            other => panic!("unexpected error: {other:?}"),
        };
        assert!(msg.contains("ripgrep failed"), "got: {msg}");
        assert!(msg.contains("boom"), "got: {msg}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_bad_pattern_error_holds_no_capture_marker() {
        let dir = TempDir::new().unwrap();
        let output_path = dir.path().join("grep.txt");
        let capture = crate::tools::OutputCapture::create(output_path).unwrap();
        let tool = GrepTool::new(make_ctx(&dir).with_output_spool(capture.path().to_path_buf()));
        let fake_rg = dir.path().join("fake-rg");
        std::fs::write(&fake_rg, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let err = tool
            .search(&fake_rg, serde_json::json!({ "pattern": "(" }))
            .await
            .expect_err("a bad pattern must be an error");
        let (model, error) = match err {
            ToolError::Failed { model, error } => (model, error),
            other => panic!("unexpected error: {other:?}"),
        };
        let model_text = model.as_str().unwrap();
        assert!(
            !model_text.contains("gait-output-unused"),
            "model must not hold the placeholder: {model_text}"
        );
        assert!(
            error.starts_with("[grep error: Invalid regex pattern: "),
            "got: {error}"
        );
        assert!(
            !error.contains("gait-output-unused"),
            "error must not hold the placeholder: {error}"
        );
        let file_content = std::fs::read_to_string(capture.path()).unwrap();
        assert_eq!(
            file_content,
            format!("\n{}\n", model_text),
            "capture file must hold only the error line"
        );
    }
}

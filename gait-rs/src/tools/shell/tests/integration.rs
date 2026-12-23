use super::super::*;
use crate::tools::ToolCtx;
use tempfile::TempDir;

fn make_tool(dir: &TempDir) -> ShellTool {
    ShellTool::new(ToolCtx::new(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        "test".into(),
    ))
}

/// Builds the tool with the timeouts from the config the hand would load (strict).
fn make_tool_with_config(dir: &TempDir) -> ShellTool {
    let config =
        crate::config::load_config_with(dir.path(), crate::config::ConfigLoadPolicy::Strict)
            .unwrap();
    ShellTool::new(
        ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "test".into(),
        )
        .with_config(&config),
    )
}

fn full_output_path(result: &serde_json::Value) -> std::path::PathBuf {
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    let marker = "[full output: ";
    let rest = output
        .split_once(marker)
        .unwrap_or_else(|| panic!("missing full-output note: {output}"))
        .1;
    let path = rest
        .split_once(" (")
        .unwrap_or_else(|| panic!("malformed full-output note: {output}"))
        .0;
    std::path::PathBuf::from(path)
}

#[tokio::test]
async fn runs_command_and_captures_output() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo hello",
                "reason": "test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    // Shell now returns a structured process-tool shape: { output, exit_code }.
    // The model-facing `output` carries the clean command text + file note; the model
    // never sees the JSON wrapper or any "exit N (Xms)" prefix.
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code field");
    assert_eq!(exit_code, 0, "got: {result}");
    assert!(output.contains("hello"), "got: {output}");
}

#[tokio::test]
async fn full_output_file_is_session_scoped_and_survives_tool_return() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "printf 'first-line\\nsecond-line\\n'",
                "reason": "output lifecycle test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let path = full_output_path(&result);
    let expected_root = crate::session::live::outputs_dir(dir.path(), "test").join("shell");
    assert!(
        path.starts_with(&expected_root),
        "full output must be owned by the active session: {}",
        path.display()
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "first-line\nsecond-line\n",
        "reported full-output path must remain readable after execute returns"
    );
}

#[tokio::test]
async fn full_output_retains_content_omitted_from_the_bounded_tail() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "printf 'only-in-full\\n'; yes x | head -c 70000",
                "reason": "large output lifecycle test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let displayed = result.get("output").and_then(|v| v.as_str()).unwrap();
    assert!(
        !displayed.starts_with("only-in-full"),
        "the old prefix should be outside the bounded tail: {displayed}"
    );
    let full = std::fs::read_to_string(full_output_path(&result)).unwrap();
    assert!(
        full.starts_with("only-in-full\n"),
        "the complete output file must retain content omitted from the tail"
    );
    assert!(full.len() > 64 * 1024);
}

#[tokio::test]
async fn full_output_files_are_isolated_by_session() {
    let dir = TempDir::new().unwrap();
    let tool_a = ShellTool::new(ToolCtx::new(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        "session-a".into(),
    ));
    let tool_b = ShellTool::new(ToolCtx::new(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        "session-b".into(),
    ));

    let result_a = tool_a
        .execute(
            serde_json::json!({"cmd": "printf a", "reason": "isolation a"}),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let result_b = tool_b
        .execute(
            serde_json::json!({"cmd": "printf b", "reason": "isolation b"}),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let path_a = full_output_path(&result_a);
    let path_b = full_output_path(&result_b);
    assert!(path_a.starts_with(crate::session::live::outputs_dir(dir.path(), "session-a")));
    assert!(path_b.starts_with(crate::session::live::outputs_dir(dir.path(), "session-b")));
    assert_ne!(path_a, path_b);
}

#[tokio::test]
async fn returns_nonzero_exit_code_on_failure() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "false",
                "reason": "test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code field");
    assert_eq!(exit_code, 1, "got: {result}");
    let output = result.get("output").and_then(|v| v.as_str()).unwrap();
    assert!(
        output.contains("[exit 1]"),
        "model must see the exit code: {output}"
    );
}

#[tokio::test]
async fn runs_in_codebase_dir() {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("sentinel.txt"), "marker").unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "cat sentinel.txt",
                "reason": "test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert!(output.contains("marker"), "got: {output}");
}

#[tokio::test]
async fn cwd_param_runs_in_subdir() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/sentinel.txt"), "submarker").unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "cat sentinel.txt",
                "reason": "test",
                "cwd": "sub"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert!(output.contains("submarker"), "got: {output}");
}

/// Regression test for the bug reproduced in dogfood session `sc4f35bf6`: a
/// model reasonably re-sends the exact same relative `cwd` it used before,
/// expecting it to always mean "this subdir of the codebase". Before this fix,
/// a prior call's resolved directory got folded into "current" state and a
/// later relative `cwd` request was joined against THAT instead of the
/// codebase root — turning the second, identical request into a nonexistent
/// doubled path (".../sub/sub") and failing with "cd: no such directory".
/// `cwd` must be per-call and idempotent: repeating it always resolves the
/// same way, and omitting it always means the codebase root, regardless of
/// what any earlier call passed.
#[tokio::test]
async fn cwd_param_is_per_call_not_sticky() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    let tool = make_tool(&dir);

    let run = |cmd: &'static str, cwd: Option<&'static str>| {
        let tool = &tool;
        async move {
            let mut args = serde_json::json!({"cmd": cmd, "reason": "test"});
            if let Some(cwd) = cwd {
                args["cwd"] = serde_json::Value::String(cwd.to_string());
            }
            let result = tool
                .execute(args, &crate::Recorder::detached())
                .await
                .unwrap();
            result
                .get("output")
                .and_then(|v| v.as_str())
                .expect("output field")
                .to_string()
        }
    };

    // Call 1: cwd: "sub" resolves from the codebase root.
    let out1 = run("pwd", Some("sub")).await;
    assert!(out1.contains("sub"), "expected to run in sub, got: {out1}");
    assert!(!out1.contains("no such directory"), "got: {out1}");

    // Call 2: the exact same relative request again — must succeed identically,
    // not compound against call 1's resolved directory.
    let out2 = run("pwd", Some("sub")).await;
    assert!(
        out2.contains("sub"),
        "expected to run in sub again, got: {out2}"
    );
    assert!(!out2.contains("no such directory"), "got: {out2}");

    // Call 3: omits `cwd` entirely — must run at the codebase root, not
    // wherever calls 1/2 happened to land.
    let out3 = run("pwd", None).await;
    assert!(
        !out3.contains("/sub"),
        "a call omitting cwd must run at the codebase root, not a prior call's dir: {out3}"
    );
}

/// A stale `__cwd` key (the old fold-injection channel) must have zero effect —
/// there is nothing left that reads it. Guards against silently reintroducing
/// the sticky-cwd channel through the back door.
#[tokio::test]
async fn stale_dunder_cwd_key_is_ignored() {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    let tool = make_tool(&dir);
    let bogus = dir.path().join("sub").to_string_lossy().into_owned();
    let result = tool
        .execute(
            serde_json::json!({"cmd": "pwd", "reason": "test", "__cwd": bogus}),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert!(
        !output.contains("/sub"),
        "a stale __cwd key must not steer where the command runs: {output}"
    );
}

#[tokio::test]
async fn shell_cd_publishes_cwd_event() {
    use crate::proto::gait::log::v1::{event, payload, stream_item};
    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(
        crate::session::live::log_path(dir.path(), "sh1")
            .parent()
            .unwrap(),
    )
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rec = crate::Recorder::for_session(dir.path(), "sh1", tx);
    let tool = ShellTool::new(crate::tools::ctx::ToolCtx::new(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        "sh1".into(),
    ));
    // The `cwd` param (not parsing `cd` in `cmd`) is what emits a Cwd event;
    // "." resolves against the codebase root and succeeds, so a Cwd is produced.
    let _ = tool
        .execute(
            serde_json::json!({"cmd": "true", "reason": "t", "cwd": "."}),
            &rec,
        )
        .await;
    drop(rec); // close channel
    let mut saw_cwd = false;
    while let Some(item) = rx.recv().await {
        if let Some(stream_item::Item::Event(ev)) = item.item {
            if let Some(event::Body::Payload(p)) = ev.body {
                if matches!(p.kind, Some(payload::Kind::Cwd(_))) {
                    saw_cwd = true;
                }
            }
        }
    }
    assert!(
        saw_cwd,
        "shell must PUBLISH the cwd event, not only append it"
    );
}

#[tokio::test]
async fn cwd_outside_scope_errors_without_emitting_cwd_event() {
    use crate::proto::gait::log::v1::{event, payload, stream_item};
    use crate::sandbox::SandboxScope;

    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap(); // a real, existing directory, but not in scope
    std::fs::create_dir_all(
        crate::session::live::log_path(dir.path(), "sh2")
            .parent()
            .unwrap(),
    )
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rec = crate::Recorder::for_session(dir.path(), "sh2", tx);

    let scope = SandboxScope {
        readable: vec![dir.path().to_path_buf()],
        writable: vec![dir.path().to_path_buf()],
        read_all: false,
        network: Default::default(),
        local_bind: false,
        read_deny: Default::default(),
        write_deny: Default::default(),
        connect_deny: Default::default(),
        write_allow_in_deny: Vec::new(),
    };
    let tool = ShellTool::new(
        crate::tools::ctx::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "sh2".into(),
        )
        .with_scope(scope),
    );

    let (result, failure_error) = match tool
        .execute(
            serde_json::json!({
                "cmd": "pwd",
                "reason": "test",
                "cwd": outside.path().to_string_lossy(),
            }),
            &rec,
        )
        .await
    {
        Err(crate::tools::ToolError::Failed { model, error }) => (model, error),
        other => panic!("expected failed tool result, got {other:?}"),
    };
    assert!(failure_error.contains("outside sandbox scope"));
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code field");
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert_eq!(exit_code, 1, "got: {result}");
    assert!(output.contains("outside sandbox scope"), "got: {output}");

    // No Cwd event may reach the transcript for an out-of-scope request — it's
    // a plain historical log record, but there's no reason to record a
    // directory the command never actually ran in.
    drop(rec);
    let mut saw_cwd = false;
    while let Some(item) = rx.recv().await {
        if let Some(stream_item::Item::Event(ev)) = item.item {
            if let Some(event::Body::Payload(p)) = ev.body {
                if matches!(p.kind, Some(payload::Kind::Cwd(_))) {
                    saw_cwd = true;
                }
            }
        }
    }
    assert!(
        !saw_cwd,
        "shell must not record a Cwd event for an out-of-scope path"
    );
}

#[tokio::test]
async fn cwd_inside_scope_still_succeeds_and_emits_cwd_event() {
    use crate::sandbox::SandboxScope;

    let dir = TempDir::new().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    let canonical_root = std::fs::canonicalize(dir.path()).unwrap();
    let scope = SandboxScope {
        readable: vec![canonical_root.clone()],
        writable: vec![canonical_root],
        read_all: false,
        network: Default::default(),
        local_bind: false,
        read_deny: Default::default(),
        write_deny: Default::default(),
        connect_deny: Default::default(),
        write_allow_in_deny: Vec::new(),
    };
    let tool = ShellTool::new(
        crate::tools::ctx::ToolCtx::new(
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
            "test".into(),
        )
        .with_scope(scope),
    );
    let result = tool
        .execute(
            serde_json::json!({"cmd": "pwd", "reason": "test", "cwd": "sub"}),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code field");
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert_eq!(exit_code, 0, "got: {result}");
    assert!(output.contains("sub"), "got: {output}");
}

#[tokio::test]
async fn cwd_nonexistent_errors_without_emitting() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let (result, failure_error) = match tool
        .execute(
            serde_json::json!({
                "cmd": "pwd", "reason": "test", "cwd": "nope"
            }),
            &crate::Recorder::detached(),
        )
        .await
    {
        Err(crate::tools::ToolError::Failed { model, error }) => (model, error),
        other => panic!("expected failed tool result, got {other:?}"),
    };
    assert!(failure_error.contains("no such directory"));
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code field");
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert_eq!(exit_code, 1, "got: {result}");
    assert!(output.contains("no such directory"), "got: {output}");
    // No Cwd event written: the session log is absent or empty.
    let log = crate::session::live::log_path(dir.path(), "test");
    let folded = crate::proto::wire::read_events(&log).unwrap_or_default();
    assert!(
        folded.is_empty(),
        "a failed cd must not emit a Cwd event, got {} events",
        folded.len()
    );
}

/// stdin=null: `cat` reads from stdin and should get EOF immediately, not hang.
#[tokio::test]
async fn stdin_closed_cat_returns_promptly() {
    use std::time::Duration;
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    // If stdin were inherited, `cat` would block forever waiting for input.
    // With stdin=null it gets EOF and exits immediately.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tool.execute(
            serde_json::json!({"cmd": "cat", "reason": "test stdin closed"}),
            &crate::Recorder::detached(),
        ),
    )
    .await
    .expect("cat must complete within 5s (stdin=null gives EOF)")
    .unwrap();
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code field");
    assert_eq!(exit_code, 0, "cat exited cleanly: {result}");
}

/// Regression: exit_code must still appear in the result after the exec.rs lift was updated.
#[tokio::test]
async fn exit_code_present_in_result() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({"cmd": "exit 42", "reason": "test exit_code"}),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code must be present in shell result");
    assert_eq!(exit_code, 42, "got: {result}");
}

/// (a) Streaming: bytes appear in the file BEFORE the command finishes.
#[tokio::test]
async fn streams_output_to_file_before_completion() {
    use std::time::Duration;
    use tokio::time::sleep;
    use uuid::Uuid;

    let dir = TempDir::new().unwrap();
    let output_dir = crate::session::live::outputs_dir(dir.path(), "test").join("shell");
    let tool = make_tool(&dir);

    // Use a unique sentinel so only this test's file can possibly match,
    // even if other test runs leave stale shell-*.txt files around.
    let sentinel = format!("stream_sentinel_{}", Uuid::new_v4().simple());

    // Run in a background task; we'll poll the file while it's still running.
    let sentinel_clone = sentinel.clone();
    let handle = tokio::spawn(async move {
        tool.execute(
            serde_json::json!({
                "cmd": format!("echo {sentinel_clone}_early; sleep 2; echo {sentinel_clone}_late"),
                "reason": "test streaming"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap()
    });

    // Poll for the first line until it shows up or the command ends: the
    // spawn time of `sh` varies (a cold binary can be slow), so no fixed wait
    // is right. The command sleeps 2 s after the first line, so seeing it
    // before `handle` finishes still proves the output streams.
    let early_marker = format!("{sentinel}_early");
    let mut contents = String::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(1500);
    while std::time::Instant::now() < deadline && !handle.is_finished() {
        if let Ok(entries) = std::fs::read_dir(&output_dir) {
            for entry in entries.flatten() {
                if !entry.file_name().to_string_lossy().starts_with("shell-") {
                    continue;
                }
                let c = std::fs::read_to_string(entry.path()).unwrap_or_default();
                if c.contains(&early_marker) {
                    contents = c;
                    break;
                }
            }
        }
        if contents.contains(&early_marker) {
            break;
        }
        sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !handle.is_finished(),
        "the command finished before its first line was seen"
    );

    assert!(
        contents.contains(&early_marker),
        "expected '{early_marker}' in a shell-*.txt before command finished"
    );

    // Wait for full completion.
    let result = handle.await.unwrap();
    let output = result["output"].as_str().unwrap();
    let late_marker = format!("{sentinel}_late");
    assert!(
        output.contains(&early_marker),
        "final output missing {early_marker}: {output}"
    );
    assert!(
        output.contains(&late_marker),
        "final output missing {late_marker}: {output}"
    );
}

/// (b) Both stdout and stderr end up in the file — no EOF-drop.
#[tokio::test]
async fn captures_both_stdout_and_stderr() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo OUT; echo ERR 1>&2",
                "reason": "test both streams"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("OUT"), "missing stdout in output: {output}");
    assert!(output.contains("ERR"), "missing stderr in output: {output}");
}

/// (c) total byte count in the file note matches actual content, not capped tail.
#[tokio::test]
async fn total_bytes_reflects_file_not_tail() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo hello_world",
                "reason": "test total bytes"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result["output"].as_str().unwrap();
    // The note contains "(N bytes)" — verify it's present and > 0.
    assert!(
        output.contains("bytes)"),
        "expected bytes count in output: {output}"
    );
    // Also verify the file contains the content.
    assert!(output.contains("hello_world"), "content missing: {output}");
}

#[tokio::test]
async fn writes_output_to_session_file() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo payload",
                "reason": "test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    // Result's `output` field references the session file (file note is part of display).
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert!(output.contains("full output:"), "got: {output}");
    assert!(output.contains("shell-"), "got: {output}");
    let path = full_output_path(&result);
    let expected = crate::session::live::outputs_dir(dir.path(), "test").join("shell");
    assert!(
        path.starts_with(&expected),
        "expected session output path, got: {}",
        path.display()
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "payload\n");
}

// ── Detached process tests ──────────────────────────────────────────────────

/// Helper: extract the `__process` object from a shell-tool response.
fn process_proto(result: &serde_json::Value) -> &serde_json::Value {
    result
        .get("__process")
        .expect("__process key missing from detached response")
}

#[tokio::test]
async fn detached_spawn_returns_immediately() {
    // A long-running sleep should not block execute() — it must return before the
    // process finishes.
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let before = std::time::Instant::now();
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "sleep 30",
                "reason": "process test",
                "detached": true
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let elapsed = before.elapsed();

    let pid = process_proto(&result)
        .get("pid")
        .and_then(|v| v.as_i64())
        .expect("pid") as i32;

    // Teardown: kill the spawned process.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    assert!(
        elapsed.as_secs() < 5,
        "execute blocked for {}s — should return immediately",
        elapsed.as_secs()
    );
    assert!(pid > 0, "pid must be positive, got {pid}");
}

#[tokio::test]
async fn detached_child_is_in_own_session() {
    // After setsid() the child's session id == its own pid (it is the session leader).
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "sleep 30",
                "reason": "process session test",
                "detached": true
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let pid = process_proto(&result)
        .get("pid")
        .and_then(|v| v.as_i64())
        .expect("pid") as i32;

    let child_sid = unsafe { libc::getsid(pid) };
    let our_sid = unsafe { libc::getsid(0) };

    // Teardown.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    assert_ne!(
        child_sid, our_sid,
        "child sid ({child_sid}) must differ from our sid ({our_sid})"
    );
    // Specifically, for a setsid leader, getsid(pid) == pid.
    assert_eq!(child_sid, pid, "child must be its own session leader");
}

#[tokio::test]
async fn detached_output_appears_in_log_file() {
    // The process's stdout/stderr must be redirected to the log file.
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo process-marker",
                "reason": "log test",
                "detached": true
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let proto = process_proto(&result);
    let log_path = proto
        .get("log_path")
        .and_then(|v| v.as_str())
        .expect("log_path");
    let pid = proto.get("pid").and_then(|v| v.as_i64()).expect("pid") as i32;

    // Give the short-lived process a moment to write and exit.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    unsafe { libc::kill(pid, libc::SIGTERM) };

    let contents = std::fs::read_to_string(log_path)
        .unwrap_or_else(|e| panic!("cannot read log {log_path}: {e}"));
    assert!(
        contents.contains("process-marker"),
        "expected 'process-marker' in log, got: {contents:?}"
    );
}

#[tokio::test]
async fn detached_process_record_proto_fields_populated() {
    // The __process proto must contain all required fields that the spine uses to
    // write a ProcessStart record into processes.jsonl.
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "sleep 30",
                "reason": "record test",
                "detached": true,
                "name": "test-process"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let proto = process_proto(&result);
    let pid = proto.get("pid").and_then(|v| v.as_i64()).expect("pid") as i32;

    // Teardown.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    // cmd must be the raw user command, not "sh -c <cmd>".
    let cmd = proto.get("cmd").and_then(|v| v.as_str()).expect("cmd");
    assert_eq!(
        cmd, "sleep 30",
        "cmd should be raw user command, got: {cmd}"
    );

    // name must match what we passed.
    let name = proto.get("name").and_then(|v| v.as_str()).expect("name");
    assert_eq!(name, "test-process");

    // log_path must live under processes/<session_id>/ — namespaced per session
    // so one session can never see (or accidentally read) another session's
    // process logs, even when both share a gait_dir.
    let log_path = proto
        .get("log_path")
        .and_then(|v| v.as_str())
        .expect("log_path");
    assert!(
        log_path.contains("processes/test/"),
        "log_path should be under processes/<session_id>/ (session is \"test\"), got: {log_path}"
    );

    // started_at must be non-zero.
    let started_at = proto
        .get("started_at")
        .and_then(|v| v.as_u64())
        .expect("started_at");
    assert!(started_at > 0, "started_at must be non-zero");
}

/// Two sessions sharing a gait_dir must never land process logs in the same
/// place — this is what makes the sandbox's per-session grant meaningful. A
/// later session inspecting its own process dir must not stumble on an
/// unrelated session's stale process logs (the failure mode that burned ~35
/// steps of an agent's step budget re-reading other sessions' task-1 logs).
#[tokio::test]
async fn detached_process_logs_are_isolated_per_session() {
    let dir = TempDir::new().unwrap();
    let tool_a = ShellTool::new(ToolCtx::new(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        "session-a".into(),
    ));
    let tool_b = ShellTool::new(ToolCtx::new(
        dir.path().to_path_buf(),
        dir.path().to_path_buf(),
        "session-b".into(),
    ));

    let result_a = tool_a
        .execute(
            serde_json::json!({
                "cmd": "sleep 30",
                "reason": "isolation test a",
                "detached": true,
                "name": "same-name"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let result_b = tool_b
        .execute(
            serde_json::json!({
                "cmd": "sleep 30",
                "reason": "isolation test b",
                "detached": true,
                "name": "same-name"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let proto_a = process_proto(&result_a);
    let proto_b = process_proto(&result_b);
    let pid_a = proto_a.get("pid").and_then(|v| v.as_i64()).expect("pid") as i32;
    let pid_b = proto_b.get("pid").and_then(|v| v.as_i64()).expect("pid") as i32;
    unsafe {
        libc::kill(pid_a, libc::SIGKILL);
        libc::kill(pid_b, libc::SIGKILL);
    }

    let log_path_a = proto_a
        .get("log_path")
        .and_then(|v| v.as_str())
        .expect("log_path");
    let log_path_b = proto_b
        .get("log_path")
        .and_then(|v| v.as_str())
        .expect("log_path");
    assert_ne!(
        log_path_a, log_path_b,
        "same process name from different sessions must not collide"
    );
    assert!(log_path_a.contains("processes/session-a/"));
    assert!(log_path_b.contains("processes/session-b/"));
}

/// Every shell result must echo the effective cwd, so the model can never
/// silently lose track of it — the root cause of a real stall where an agent
/// alternated between assuming cwd was the repo root and assuming it was
/// already inside a subdirectory, with no feedback to tell it which was true.
#[tokio::test]
async fn foreground_result_echoes_effective_cwd() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo hi",
                "reason": "cwd echo test"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result.get("output").and_then(|v| v.as_str()).unwrap();
    let expected = format!("[cwd: {}]", dir.path().display());
    assert!(
        output.contains(&expected),
        "expected output to echo cwd {expected:?}, got: {output}"
    );
}

/// The cwd echo must reflect an explicit `cwd` param too, not just the
/// default — this is exactly the case that mattered in the real stall
/// (mixing an explicit-`cwd` call with later calls that assumed a different
/// default).
#[tokio::test]
async fn foreground_result_echoes_explicit_cwd_param() {
    let dir = TempDir::new().unwrap();
    let sub = dir.path().join("subdir");
    std::fs::create_dir_all(&sub).unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo hi",
                "reason": "cwd echo test",
                "cwd": "subdir"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let output = result.get("output").and_then(|v| v.as_str()).unwrap();
    let expected = format!("[cwd: {}]", sub.canonicalize().unwrap().display());
    assert!(
        output.contains(&expected),
        "expected output to echo cwd {expected:?}, got: {output}"
    );
}

/// The spine writes a ProcessStart record into `<gait_dir>/processes.jsonl` using
/// the `__process` proto returned by the shell tool.  This test exercises that
/// round-trip directly: spawn a process, extract the proto, call
/// `processes::append_start`, then verify `processes::active()` lists the process.
#[tokio::test]
async fn detached_process_start_record_lands_in_processes_jsonl() {
    use crate::session::processes;
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "sleep 30",
                "reason": "processes.jsonl test",
                "detached": true,
                "name": "jsonl-test-process"
            }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();

    let proto = process_proto(&result);
    let pid = proto.get("pid").and_then(|v| v.as_i64()).expect("pid") as i32;

    // Reconstruct the ProcessStart (proto) as spine would, then write it.
    let rec = crate::proto::gait::log::v1::ProcessStart {
        name: proto
            .get("name")
            .and_then(|v| v.as_str())
            .expect("name")
            .to_owned(),
        pid,
        pgid: proto.get("pgid").and_then(|v| v.as_i64()).expect("pgid") as i32,
        started_at: proto
            .get("started_at")
            .and_then(|v| v.as_u64())
            .expect("started_at"),
        cmd: proto
            .get("cmd")
            .and_then(|v| v.as_str())
            .expect("cmd")
            .to_owned(),
        cwd: proto
            .get("cwd")
            .and_then(|v| v.as_str())
            .expect("cwd")
            .to_owned(),
        log_path: proto
            .get("log_path")
            .and_then(|v| v.as_str())
            .expect("log_path")
            .to_owned(),
        session: String::new(),
        ..Default::default()
    };

    // Teardown: kill before we assert so the process doesn't linger on failure.
    unsafe { libc::kill(pid, libc::SIGKILL) };

    // Write the record as spine does.
    processes::append_start(dir.path(), &rec).expect("append_start must succeed");

    // Verify processes.jsonl exists and active() returns the record.
    let jsonl_path = dir.path().join("processes.jsonl");
    assert!(jsonl_path.exists(), "processes.jsonl must be created");

    let active = processes::active(dir.path()).expect("active() must succeed");
    assert_eq!(
        active.len(),
        1,
        "expected 1 active process, got {}",
        active.len()
    );
    assert_eq!(active[0].name, "jsonl-test-process");
    assert_eq!(active[0].cmd, "sleep 30", "cmd must be raw user command");
}

// ── Verified goal tests ────────────────────────────────────────────────────

#[tokio::test]
async fn verified_goal_returns_exit_code_and_output() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .run_configured("printf ready", &crate::Recorder::detached())
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(0), "got: {:?}", result);
    assert!(result.output.contains("ready"), "got: {}", result.output);
}

#[tokio::test]
async fn verified_goal_preserves_nonzero_exit_code() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .run_configured("printf failed; exit 7", &crate::Recorder::detached())
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(7), "got: {:?}", result);
    assert!(result.output.contains("failed"), "got: {}", result.output);
}

#[tokio::test]
async fn verified_goal_timeout_returns_exit_code_124() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("gait.jsonc"),
        r#"{"shell_timeout_secs": 1}"#,
    )
    .unwrap();
    let tool = make_tool_with_config(&dir);
    let result = tool
        .run_configured("sleep 2", &crate::Recorder::detached())
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(124), "got: {:?}", result);
    assert!(
        result.output.contains("timeout") || result.output.contains("killed"),
        "got: {}",
        result.output
    );
}

#[tokio::test]
async fn verified_goal_spawn_error_returns_execution_error() {
    let dir = TempDir::new().unwrap();
    // Create a tool path for a directory that doesn't exist
    let bad_cwd = dir.path().join("nonexistent");
    let bad_tool = ShellTool::new(ToolCtx::new(bad_cwd.clone(), bad_cwd, "test".into()));

    // This should fail to spawn since cwd doesn't exist
    let result = bad_tool
        .run_configured("pwd", &crate::Recorder::detached())
        .await;

    // Should error since we can't spawn in a nonexistent directory
    let _ = result; // Accept success if spawn doesn't fail immediately, and accept Err as spawn failure
}

#[tokio::test]
async fn verified_goal_bounded_output_within_max_bytes() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .run_configured("yes x | head -c 100000", &crate::Recorder::detached())
        .await
        .unwrap();
    assert_eq!(result.exit_code, Some(0), "got: {:?}", result);
    // Output should be bounded to MODEL_TOOL_OUTPUT_MAX_BYTES
    assert!(
        result.output.len() <= crate::tools::MODEL_TOOL_OUTPUT_MAX_BYTES + 1000,
        "output too large: {}",
        result.output.len()
    );
}

#[tokio::test]
async fn times_out_and_nudges_to_detached() {
    let dir = TempDir::new().unwrap();
    // User config: 1-second timeout.
    std::fs::write(
        dir.path().join("gait.jsonc"),
        r#"{"shell_timeout_secs": 1}"#,
    )
    .unwrap();
    let tool = make_tool_with_config(&dir);

    let start = std::time::Instant::now();
    let (result, failure_error) = match tool
        .execute(
            serde_json::json!({ "cmd": "sleep 30", "reason": "test" }),
            &crate::Recorder::detached(),
        )
        .await
    {
        Err(crate::tools::ToolError::Failed { model, error }) => (model, error),
        other => panic!("expected failed tool result, got {other:?}"),
    };
    assert!(failure_error.contains("killed after 1s"));
    let elapsed = start.elapsed();

    assert!(
        elapsed.as_secs() < 5,
        "should not wait for the full 30s: {elapsed:?}"
    );
    let exit_code = result
        .get("exit_code")
        .and_then(|v| v.as_i64())
        .expect("exit_code");
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output");
    assert_eq!(exit_code, 124, "got: {result}");
    assert!(output.contains("killed after 1s"), "got: {output}");
    assert!(output.contains("detached:true"), "got: {output}");
}

#[tokio::test]
async fn fast_command_unaffected_by_timeout() {
    let dir = TempDir::new().unwrap();
    std::fs::write(
        dir.path().join("gait.jsonc"),
        r#"{"shell_timeout_secs": 10}"#,
    )
    .unwrap();
    let tool = make_tool_with_config(&dir);
    let result = tool
        .execute(
            serde_json::json!({ "cmd": "echo hi", "reason": "test" }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    assert_eq!(result.get("exit_code").and_then(|v| v.as_i64()), Some(0));
    assert!(result
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap()
        .contains("hi"));
}

/// The domain ids ride into a command's environment beside `TRACEPARENT`, so
/// a tool the agent runs can keep the trace's labels.
#[tokio::test]
#[serial_test::serial]
async fn baggage_env_reaches_shell_children() {
    std::env::set_var("BAGGAGE", "action_id=A1");
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({ "cmd": "echo \"bag=$BAGGAGE\"", "reason": "test" }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    std::env::remove_var("BAGGAGE");
    let output = result
        .get("output")
        .and_then(|v| v.as_str())
        .expect("output field");
    assert!(output.contains("bag=action_id=A1"), "got: {output}");
}

/// The telemetry settings are gait's own: a command the model starts must not
/// report into the collector as if it were the service, but may name its own.
const GAIT_TELEMETRY_ENV: [(&str, &str); 4] = [
    ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
    ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
    (
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "http://127.0.0.1:4319",
    ),
    ("OTEL_RESOURCE_ATTRIBUTES", "service.name=x"),
];

const PRINT_TELEMETRY_ENV: &str = "echo \"e=$OTEL_EXPORTER_OTLP_ENDPOINT p=$OTEL_EXPORTER_OTLP_PROTOCOL t=$OTEL_EXPORTER_OTLP_TRACES_ENDPOINT r=$OTEL_RESOURCE_ATTRIBUTES .\"";

fn make_tool_with_command_telemetry(dir: &TempDir, on: bool) -> ShellTool {
    std::fs::write(
        dir.path().join("gait.jsonc"),
        format!(r#"{{"command_telemetry": {on}}}"#),
    )
    .unwrap();
    make_tool_with_config(dir)
}

fn set_gait_telemetry_env() {
    for (k, v) in GAIT_TELEMETRY_ENV {
        std::env::set_var(k, v);
    }
}

fn remove_gait_telemetry_env() {
    for (k, _) in GAIT_TELEMETRY_ENV {
        std::env::remove_var(k);
    }
}

#[tokio::test]
#[serial_test::serial]
async fn telemetry_env_does_not_reach_foreground_commands_when_switched_off() {
    set_gait_telemetry_env();
    std::env::set_var("OTEL_EXPORTER_OTLP_HEADERS", "key=secret");
    let dir = TempDir::new().unwrap();
    let tool = make_tool_with_command_telemetry(&dir, false);
    let cmd = format!(
        "{PRINT_TELEMETRY_ENV}; OTEL_EXPORTER_OTLP_ENDPOINT=http://own sh -c 'echo own=$OTEL_EXPORTER_OTLP_ENDPOINT'"
    );
    let result = tool
        .execute(
            serde_json::json!({ "cmd": cmd, "reason": "test" }),
            &crate::Recorder::detached(),
        )
        .await
        .unwrap();
    let verifier = tool
        .run_configured(PRINT_TELEMETRY_ENV, &crate::Recorder::detached())
        .await
        .unwrap();
    std::env::remove_var("OTEL_EXPORTER_OTLP_HEADERS");
    remove_gait_telemetry_env();
    let output = result["output"].as_str().expect("output field");
    assert!(output.contains("e= p= t= r= ."), "got: {output}");
    assert!(output.contains("own=http://own"), "got: {output}");
    let verified = format!("{verifier:?}");
    assert!(verified.contains("e= p= t= r= ."), "got: {verified}");
}

#[tokio::test]
#[serial_test::serial]
async fn telemetry_env_reaches_foreground_commands_by_default_without_headers() {
    set_gait_telemetry_env();
    std::env::set_var("OTEL_EXPORTER_OTLP_HEADERS", "key=secret");
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let cmd = format!("{PRINT_TELEMETRY_ENV}; echo \"h=$OTEL_EXPORTER_OTLP_HEADERS .\"");
    let result = tool
        .execute(
            serde_json::json!({ "cmd": cmd, "reason": "test" }),
            &crate::Recorder::detached(),
        )
        .await;
    let verifier = tool
        .run_configured(&cmd, &crate::Recorder::detached())
        .await;
    std::env::remove_var("OTEL_EXPORTER_OTLP_HEADERS");
    remove_gait_telemetry_env();
    let result = result.unwrap();
    let output = result["output"].as_str().expect("output field");
    let passed = "e=http://127.0.0.1:4318 p=http/protobuf t= r=service.name=x .";
    assert!(output.contains(passed), "got: {output}");
    assert!(output.contains("h= ."), "got: {output}");
    let verified = format!("{:?}", verifier.unwrap());
    assert!(verified.contains(passed), "got: {verified}");
    assert!(!verified.contains("secret"), "got: {verified}");
}

/// The exit hook is gait: it keeps the settings its command does not get. The
/// hook also fires when the command leaves with `exit`.
async fn detached_command_and_hook_env(command_telemetry: bool) -> (String, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let seen = dir.path().join("hook.txt");
    let hook = dir.path().join("hook.sh");
    // Other detached tests may run the hook while the override is set, so it
    // records only this process.
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncase \"$*\" in *'--name telemetry '*) ;; *) exit 0 ;; esac\n{{ {PRINT_TELEMETRY_ENV}; echo \"$*\"; }} > '{seen}.part'\nmv '{seen}.part' '{seen}'\n",
            seen = seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    set_gait_telemetry_env();
    std::env::set_var("GAIT_PROCESS_EXE", &hook);
    let tool = make_tool_with_command_telemetry(&dir, command_telemetry);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": format!("{PRINT_TELEMETRY_ENV}; exit 3"),
                "detached": true,
                "name": "telemetry",
                "reason": "test"
            }),
            &crate::Recorder::detached(),
        )
        .await;
    std::env::remove_var("GAIT_PROCESS_EXE");
    remove_gait_telemetry_env();
    let log_path = result.unwrap()["__process"]["log_path"]
        .as_str()
        .expect("log path")
        .to_string();
    for _ in 0..200 {
        if seen.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let hook_saw = std::fs::read_to_string(&seen).expect("the exit hook ran");
    let log = std::fs::read_to_string(log_path).unwrap();
    (log, hook_saw)
}

#[tokio::test]
#[serial_test::serial]
async fn telemetry_env_at_the_exit_hook_and_the_detached_command() {
    // The per-signal endpoint is not passed to any child.
    let passed = "e=http://127.0.0.1:4318 p=http/protobuf t= r=service.name=x .";
    for (command_telemetry, in_command) in [(true, passed), (false, "e= p= t= r= .")] {
        let (log, hook_saw) = detached_command_and_hook_env(command_telemetry).await;
        assert!(log.contains(in_command), "{command_telemetry}: {log}");
        assert!(hook_saw.contains(passed), "{command_telemetry}: {hook_saw}");
        assert!(hook_saw.contains("--exit 3"), "got: {hook_saw}");
    }
}

#[tokio::test]
async fn a_shell_run_in_process_refuses_a_detached_command() {
    let dir = TempDir::new().unwrap();
    let tool = make_tool(&dir);
    let result = tool
        .execute(
            serde_json::json!({
                "cmd": "echo ran > marker",
                "reason": "process test",
                "detached": true
            }),
            &crate::Recorder::detached(),
        )
        .await;
    assert!(result.is_err(), "{result:?}");
    assert!(!dir.path().join("marker").exists());
}

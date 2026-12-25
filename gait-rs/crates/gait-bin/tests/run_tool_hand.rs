//! Integration test: `gait __run-tool` reads a binary Impulse on stdin, runs the
//! named built-in tool, writes a binary Feedback on stdout. Spawned as a
//! subprocess so the test exercises the real boundary code path (not an
//! in-process shortcut).
//!
//! Phase 2a: the first end-to-end proof that the brain→hand wire works for a
//! read-only tool call. The hand runs the real `ReadTool` against a temp
//! codebase; the test asserts the file content survives the binary protobuf hop.

use std::io::Write;
use std::process::{Command, Stdio};

use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, HandResponse, Impulse, NetworkScope, OutputCaptureMode,
    OutputPresentation, Scope,
};
use prost::Message;

fn feedback_from_output(out: std::process::Output) -> gait_proto::gait::sandbox::v1::Feedback {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let hand_resp =
        HandResponse::decode(out.stdout.as_slice()).expect("valid HandResponse from hand");
    match hand_resp.outcome {
        Some(hand_response::Outcome::Feedback(f)) => f,
        other => panic!("expected Feedback outcome, got {:?}", other),
    }
}

fn hand_response_from_output(out: std::process::Output) -> HandResponse {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    HandResponse::decode(out.stdout.as_slice()).expect("valid HandResponse from hand")
}

fn structured_output(feedback: gait_proto::gait::sandbox::v1::Feedback) -> String {
    let result = feedback.result.expect("Feedback.result must be set");
    let object = match result.kind {
        Some(pbjson_types::value::Kind::StructValue(s)) => s,
        other => panic!("expected structured result, got {other:?}"),
    };
    match object.fields.get("output").and_then(|v| v.kind.as_ref()) {
        Some(pbjson_types::value::Kind::StringValue(s)) => s.clone(),
        other => panic!("expected output string, got {other:?}"),
    }
}

#[test]
fn run_tool_executes_read_in_subprocess() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hi from hand").unwrap();

    // Build binary Impulse for a 'read' tool call.
    // The 'read' tool expects args keyed as `file_path` (per ReadParams in
    // tools/read.rs), so the args object must match that schema exactly.
    let args_struct: pbjson_types::Struct =
        serde_json::from_value(serde_json::json!({"file_path": "hello.txt"})).unwrap();
    let dir_str = dir.path().to_string_lossy().into_owned();
    let impulse = Impulse {
        tool: "read".into(),
        args: Some(args_struct),
        // Task 6: ship a `requested` scope that lists the tempdir as writable
        // so the hand applies a SandboxApplied seal end-to-end (read_all=true
        // means reads anywhere succeed, so the file_path lookup works).
        requested: Some(Scope {
            read_all: true,
            readable: vec![dir_str.clone()],
            writable: vec![dir_str.clone()],
            network: Some(NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            }),
            local_bind: false,
            read_deny: None,
            write_deny: None,
        }),
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: OutputCaptureMode::Returned as i32,
        output_presentation: OutputPresentation::Unspecified as i32,
    };
    let impulse_bytes = impulse.encode_to_vec();

    let exe = env!("CARGO_BIN_EXE_gait");
    let mut child = Command::new(exe)
        .args([
            "__run-tool",
            "--gait-dir",
            dir.path().to_str().unwrap(),
            "--codebase",
            dir.path().to_str().unwrap(),
            "--session",
            "stest123",
            "--tool",
            "read",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Write Impulse bytes to stdin, then drop to close the pipe so the hand
    // can finish reading and exit.
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&impulse_bytes).unwrap();
    drop(stdin);

    let feedback = feedback_from_output(child.wait_with_output().unwrap());
    // Result should be the file content wrapped in <file>...</file> (a string value).
    let result_proto = feedback.result.expect("Feedback.result must be set");
    let result_str = match result_proto.kind {
        Some(pbjson_types::value::Kind::StringValue(s)) => s,
        other => panic!("expected StringValue, got {:?}", other),
    };
    assert!(
        result_str.contains("hi from hand"),
        "file content should be in result, got: {:?}",
        result_str
    );
}

#[test]
fn returned_tool_rejects_a_supplied_spool_target() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hi from hand").unwrap();
    let spool = dir.path().join("unexpected-spool/output.txt");
    std::fs::create_dir_all(spool.parent().unwrap()).unwrap();
    let impulse = Impulse {
        tool: "read".into(),
        args: Some(serde_json::from_value(serde_json::json!({"file_path": "hello.txt"})).unwrap()),
        requested: None,
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: OutputCaptureMode::Returned as i32,
        output_presentation: OutputPresentation::Unspecified as i32,
    };

    let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
        .args([
            "__run-tool",
            "--gait-dir",
            dir.path().to_str().unwrap(),
            "--codebase",
            dir.path().to_str().unwrap(),
            "--session",
            "sreturned-mismatch",
            "--tool",
            "read",
            "--output-spool",
            spool.to_str().unwrap(),
            "--seal",
            "false",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&impulse.encode_to_vec())
        .unwrap();

    let response = hand_response_from_output(child.wait_with_output().unwrap());
    match response.outcome {
        Some(hand_response::Outcome::Error(error)) => assert!(
            error.message.contains("output capture mismatch"),
            "unexpected hand error: {}",
            error.message
        ),
        other => panic!("expected output-capture rejection, got {other:?}"),
    }
    assert!(
        !spool.exists(),
        "rejected tool must not touch the spool target"
    );
}

#[test]
fn run_tool_command_returns_exit_code_and_output() {
    let dir = tempfile::tempdir().unwrap();

    let args_struct: pbjson_types::Struct = serde_json::from_value(serde_json::json!({
        "cmd": "echo out; echo err >&2; exit 3",
        "cwd": "codebase",
        "env": {}
    }))
    .unwrap();
    let dir_str = dir.path().to_string_lossy().into_owned();
    let impulse = Impulse {
        tool: "__command".into(),
        args: Some(args_struct),
        requested: Some(Scope {
            read_all: true,
            readable: vec![dir_str.clone()],
            writable: vec![dir_str.clone()],
            network: Some(NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            }),
            local_bind: false,
            read_deny: None,
            write_deny: None,
        }),
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: OutputCaptureMode::Returned as i32,
        output_presentation: OutputPresentation::Unspecified as i32,
    };

    let exe = env!("CARGO_BIN_EXE_gait");
    let mut child = Command::new(exe)
        .args([
            "__run-tool",
            "--gait-dir",
            dir.path().to_str().unwrap(),
            "--codebase",
            dir.path().to_str().unwrap(),
            "--session",
            "stest123",
            "--tool",
            "__command",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&impulse.encode_to_vec()).unwrap();
    drop(stdin);

    let feedback = feedback_from_output(child.wait_with_output().unwrap());
    let result = feedback.result.expect("Feedback.result must be set");
    let object = match result.kind {
        Some(pbjson_types::value::Kind::StructValue(s)) => s,
        other => panic!("expected structured result, got {other:?}"),
    };
    match object.fields.get("exit_code").and_then(|v| v.kind.as_ref()) {
        Some(pbjson_types::value::Kind::NumberValue(n)) => assert_eq!(*n, 3.0),
        other => panic!("expected exit_code 3, got {other:?}"),
    }
    match object.fields.get("stdout").and_then(|v| v.kind.as_ref()) {
        Some(pbjson_types::value::Kind::StringValue(s)) => assert_eq!(s, "out\n"),
        other => panic!("expected stdout \"out\\n\", got {other:?}"),
    }
    match object.fields.get("stderr").and_then(|v| v.kind.as_ref()) {
        Some(pbjson_types::value::Kind::StringValue(s)) => assert_eq!(s, "err\n"),
        other => panic!("expected stderr \"err\\n\", got {other:?}"),
    }
}

#[test]
fn run_tool_command_refuses_variables() {
    let dir = tempfile::tempdir().unwrap();

    let args_struct: pbjson_types::Struct = serde_json::from_value(serde_json::json!({
        "cmd": "echo ran > marker",
        "cwd": "codebase",
        "env": {"LD_PRELOAD": "/x.so"}
    }))
    .unwrap();
    let dir_str = dir.path().to_string_lossy().into_owned();
    let impulse = Impulse {
        tool: "__command".into(),
        args: Some(args_struct),
        requested: Some(Scope {
            read_all: true,
            readable: vec![dir_str.clone()],
            writable: vec![dir_str.clone()],
            network: Some(NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            }),
            local_bind: false,
            read_deny: None,
            write_deny: None,
        }),
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: OutputCaptureMode::Returned as i32,
        output_presentation: OutputPresentation::Unspecified as i32,
    };

    let exe = env!("CARGO_BIN_EXE_gait");
    let mut child = Command::new(exe)
        .args([
            "__run-tool",
            "--gait-dir",
            dir.path().to_str().unwrap(),
            "--codebase",
            dir.path().to_str().unwrap(),
            "--session",
            "stest123",
            "--tool",
            "__command",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&impulse.encode_to_vec()).unwrap();
    drop(stdin);

    let feedback = feedback_from_output(child.wait_with_output().unwrap());
    let result = feedback.result.expect("Feedback.result must be set");
    let text = match result.kind {
        Some(pbjson_types::value::Kind::StringValue(s)) => s,
        other => panic!("expected StringValue, got {other:?}"),
    };
    assert!(
        text.contains("takes no variables"),
        "expected env refusal, got: {text:?}"
    );
    assert!(
        !dir.path().join("marker").exists(),
        "a refused configured command must not run"
    );
}

/// The reserved `__hook` name keeps only the exact `GAIT_*` allowlist the hand
/// defines: `GAIT_BRAIN_EXE` (the brain binary) and arbitrary variables like
/// `EXTRA` never reach the hook, but `GAIT_EVENT` and `GAIT_ARG_X` do. Then the
/// hand's own `--gait-dir`, `--codebase` and `--session` win over anything the
/// brain sent.
#[test]
fn run_tool_hook_drops_env_that_is_not_listed() {
    let dir = tempfile::tempdir().unwrap();

    let spawn_hand = |dir: &tempfile::TempDir, cmd: &str, env: serde_json::Value| {
        let args_struct: pbjson_types::Struct = serde_json::from_value(serde_json::json!({
            "cmd": cmd,
            "cwd": "codebase",
            "env": env
        }))
        .unwrap();
        let dir_str = dir.path().to_string_lossy().into_owned();
        let impulse = Impulse {
            tool: "__hook".into(),
            args: Some(args_struct),
            requested: Some(Scope {
                read_all: true,
                readable: vec![dir_str.clone()],
                writable: vec![dir_str],
                network: Some(NetworkScope {
                    mode: Mode::Deny as i32,
                    hosts: vec![],
                }),
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: OutputCaptureMode::Returned as i32,
            output_presentation: OutputPresentation::Unspecified as i32,
        };
        let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
            .args([
                "__run-tool",
                "--gait-dir",
                dir.path().to_str().unwrap(),
                "--codebase",
                dir.path().to_str().unwrap(),
                "--session",
                "shook123",
                "--tool",
                "__hook",
            ])
            .env_remove("GAIT_BRAIN_EXE")
            .env_remove("EXTRA")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&impulse.encode_to_vec())
            .unwrap();
        feedback_from_output(child.wait_with_output().unwrap())
    };

    let feedback = spawn_hand(
        &dir,
        r#"printf %s "$GAIT_EVENT:$GAIT_ARG_X:$GAIT_BRAIN_EXE:$EXTRA""#,
        serde_json::json!({
            "GAIT_EVENT": "e",
            "GAIT_ARG_X": "a",
            "GAIT_BRAIN_EXE": "/x",
            "EXTRA": "x"
        }),
    );
    let stdout = match feedback.result.as_ref().and_then(|v| v.kind.as_ref()) {
        Some(pbjson_types::value::Kind::StructValue(s)) => match s.fields.get("stdout") {
            Some(pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(s)),
            }) => s.clone(),
            other => panic!("expected stdout, got {other:?}"),
        },
        other => panic!("expected structured result, got {other:?}"),
    };
    assert_eq!(stdout, "e:a::");

    let feedback = spawn_hand(
        &dir,
        r#"printf %s "$GAIT_DIR|$GAIT_CODEBASE|$GAIT_SESSION_ID""#,
        serde_json::json!({
            "GAIT_DIR": "/x",
            "GAIT_CODEBASE": "/x",
            "GAIT_SESSION_ID": "/x"
        }),
    );
    let stdout = match feedback.result.as_ref().and_then(|v| v.kind.as_ref()) {
        Some(pbjson_types::value::Kind::StructValue(s)) => match s.fields.get("stdout") {
            Some(pbjson_types::Value {
                kind: Some(pbjson_types::value::Kind::StringValue(s)),
            }) => s.clone(),
            other => panic!("expected stdout, got {other:?}"),
        },
        other => panic!("expected structured result, got {other:?}"),
    };
    assert_eq!(
        stdout,
        format!(
            "{}|{}|{}",
            dir.path().display(),
            dir.path().display(),
            "shook123"
        ),
        "the hand's own gait dir, codebase and session id must win"
    );
}

/// b3: a hook always runs in the codebase, whatever `cwd` the brain sends —
/// including `"workspace"` (the gait dir) and a missing `cwd`.
#[test]
fn run_tool_hook_ignores_a_cwd_that_is_not_the_codebase() {
    let gait_dir = tempfile::tempdir().unwrap();
    let codebase = tempfile::tempdir().unwrap();
    std::fs::write(gait_dir.path().join("where"), "gait").unwrap();
    std::fs::write(codebase.path().join("where"), "code").unwrap();

    for cwd in [Some("workspace"), None] {
        let mut args = serde_json::json!({ "cmd": "cat where" });
        if let Some(cwd) = cwd {
            args["cwd"] = serde_json::json!(cwd);
        }
        let impulse = Impulse {
            tool: "__hook".into(),
            args: Some(serde_json::from_value(args).unwrap()),
            requested: Some(Scope {
                read_all: true,
                readable: vec![
                    gait_dir.path().to_string_lossy().into_owned(),
                    codebase.path().to_string_lossy().into_owned(),
                ],
                writable: vec![
                    gait_dir.path().to_string_lossy().into_owned(),
                    codebase.path().to_string_lossy().into_owned(),
                ],
                network: Some(NetworkScope {
                    mode: Mode::Deny as i32,
                    hosts: vec![],
                }),
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: OutputCaptureMode::Returned as i32,
            output_presentation: OutputPresentation::Unspecified as i32,
        };
        let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
            .args([
                "__run-tool",
                "--gait-dir",
                gait_dir.path().to_str().unwrap(),
                "--codebase",
                codebase.path().to_str().unwrap(),
                "--session",
                "shookcwd",
                "--tool",
                "__hook",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&impulse.encode_to_vec())
            .unwrap();
        let feedback = feedback_from_output(child.wait_with_output().unwrap());
        let stdout = match feedback.result.as_ref().and_then(|v| v.kind.as_ref()) {
            Some(pbjson_types::value::Kind::StructValue(s)) => match s.fields.get("stdout") {
                Some(pbjson_types::Value {
                    kind: Some(pbjson_types::value::Kind::StringValue(s)),
                }) => s.clone(),
                other => panic!("expected stdout, got {other:?}"),
            },
            other => panic!("expected structured result, got {other:?}"),
        };
        assert_eq!(
            stdout, "code",
            "a hook with cwd {cwd:?} must still run in the codebase"
        );
    }
}

#[test]
fn shell_output_and_tmpdir_survive_the_hand_subprocess() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let session_id = "sshell-output";
    let outputs = gait_state::session::live::outputs_dir(dir.path(), session_id);
    let process_tmp = outputs.join("process/integration");
    let output_spool = outputs.join("shell/integration/output.txt");
    std::fs::create_dir_all(&process_tmp).unwrap();
    std::fs::create_dir_all(output_spool.parent().unwrap()).unwrap();

    let args_struct: pbjson_types::Struct = serde_json::from_value(serde_json::json!({
        "cmd": "printf 'tmp=%s\\nfull-marker\\n' \"$TMPDIR\"",
        "reason": "session output integration"
    }))
    .unwrap();
    let impulse = Impulse {
        tool: "shell".into(),
        args: Some(args_struct),
        requested: Some(Scope {
            read_all: false,
            readable: vec![
                dir.path().to_string_lossy().into_owned(),
                outputs.to_string_lossy().into_owned(),
            ],
            writable: vec![
                dir.path().to_string_lossy().into_owned(),
                outputs.to_string_lossy().into_owned(),
            ],
            network: Some(NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            }),
            local_bind: false,
            read_deny: None,
            write_deny: None,
        }),
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: OutputCaptureMode::Spool as i32,
        output_presentation: OutputPresentation::Unspecified as i32,
    };

    let exe = env!("CARGO_BIN_EXE_gait");
    let mut child = Command::new(exe)
        .args([
            "__run-tool",
            "--gait-dir",
            dir.path().to_str().unwrap(),
            "--codebase",
            dir.path().to_str().unwrap(),
            "--session",
            session_id,
            "--tool",
            "shell",
            "--output-spool",
            output_spool.to_str().unwrap(),
        ])
        .env("HOME", home.path())
        .env("TMPDIR", &process_tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&impulse.encode_to_vec())
        .unwrap();

    let output = structured_output(feedback_from_output(child.wait_with_output().unwrap()));
    assert_eq!(
        output,
        format!("[exit 0] [cwd: {}]", dir.path().display()),
        "a spooling hand returns metadata while the spine owns finalization"
    );
    assert_eq!(
        std::fs::read_to_string(&output_spool).unwrap(),
        format!("tmp={}\nfull-marker\n", process_tmp.display()),
        "complete process output must remain in the supplied spool after hand exit"
    );
}

/// Regression: on Linux the spine appends `--cascade-group <handle>` to every
/// hand it enrolls (`Containment::configure_enrolled`). The hand's argument
/// parser rejected it, so the hand exited 2 before reading its input and every
/// relayed tool call failed ("missing a valid full-output reference"). The flag
/// must be accepted on every target; "0" is a harmless pgid handle (the hand
/// becomes its own group leader on Linux, a no-op elsewhere).
#[test]
fn the_hand_accepts_the_cascade_group_flag_the_spine_passes_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hi from a grouped hand").unwrap();
    let args_struct: pbjson_types::Struct =
        serde_json::from_value(serde_json::json!({"file_path": "hello.txt"})).unwrap();
    let dir_str = dir.path().to_string_lossy().into_owned();
    let impulse = Impulse {
        tool: "read".into(),
        args: Some(args_struct),
        requested: Some(Scope {
            read_all: true,
            readable: vec![dir_str.clone()],
            writable: vec![dir_str],
            network: Some(NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            }),
            local_bind: false,
            read_deny: None,
            write_deny: None,
        }),
        prefetch: None,
        shell_whitelist_patterns: vec![],
        output_capture_mode: OutputCaptureMode::Returned as i32,
        output_presentation: OutputPresentation::Unspecified as i32,
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
        .args([
            "__run-tool",
            "--gait-dir",
            dir.path().to_str().unwrap(),
            "--codebase",
            dir.path().to_str().unwrap(),
            "--session",
            "stest123",
            "--tool",
            "read",
            "--cascade-group",
            "0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(&impulse.encode_to_vec()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "hand rejected --cascade-group: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let feedback = feedback_from_output(out);
    let text = match feedback.result.expect("Feedback.result must be set").kind {
        Some(pbjson_types::value::Kind::StringValue(s)) => s,
        other => panic!("expected StringValue, got {other:?}"),
    };
    assert!(text.contains("hi from a grouped hand"), "got: {text:?}");
}

/// A hand whose reader is gone (both reply pipes closed) ends with its own
/// exit status, not a panic from printing to the closed stderr.
#[test]
fn run_tool_with_its_reader_gone_exits_with_status_1() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
        .args(["__run-tool", "--session", "sgone", "--tool", "read"])
        .arg("--gait-dir")
        .arg(dir.path())
        .arg("--codebase")
        .arg(dir.path())
        .args(["--seal", "false"])
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    // Closing stdin lets the hand answer, with nowhere left to answer to.
    drop(child.stdin.take());
    assert_eq!(child.wait().unwrap().code(), Some(1));
}

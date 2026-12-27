#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gait_proto::gait::log::v1::event;
use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, HandResponse, Impulse, NetworkScope, OutputCaptureMode,
    OutputPresentation, Scope,
};
use prost::Message;
use serde_json::Value;

fn scope(code: &Path, read_all: bool, extra: &[&Path]) -> Scope {
    let mut readable = vec![code.to_string_lossy().into_owned()];
    let mut writable = vec![code.to_string_lossy().into_owned()];
    for p in extra {
        readable.push(p.to_string_lossy().into_owned());
        writable.push(p.to_string_lossy().into_owned());
    }
    Scope {
        read_all,
        readable,
        writable,
        network: Some(NetworkScope {
            mode: Mode::Deny as i32,
            hosts: vec![],
        }),
        local_bind: false,
        read_deny: None,
        write_deny: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    gait: &Path,
    code: &Path,
    tool: &str,
    args: Value,
    presentation: OutputPresentation,
    requested: Option<Scope>,
    spool: &Path,
    seal: bool,
    path_env: Option<&str>,
) -> gait_proto::gait::sandbox::v1::Feedback {
    let home = tempfile::tempdir().unwrap();
    let impulse = Impulse {
        tool: tool.into(),
        args: Some(serde_json::from_value(args).unwrap()),
        requested,
        prefetch: None,
        output_capture_mode: OutputCaptureMode::Spool as i32,
        output_presentation: presentation as i32,
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_gait"));
    command
        .args(["__run-tool", "--gait-dir"])
        .arg(gait)
        .args(["--codebase"])
        .arg(code)
        .args(["--session", "failed-tool-hand", "--tool", tool])
        .env("HOME", home.path());
    command.args(["--output-spool"]).arg(spool);
    command.args(["--seal", if seal { "true" } else { "false" }]);
    if let Some(path) = path_env {
        command.env("PATH", path);
    }
    let mut child = command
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
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let response = HandResponse::decode(out.stdout.as_slice()).unwrap();
    match response.outcome {
        Some(hand_response::Outcome::Feedback(feedback)) => feedback,
        other => panic!("expected feedback, got {other:?}"),
    }
}

fn result(feedback: &gait_proto::gait::sandbox::v1::Feedback) -> Value {
    serde_json::to_value(feedback.result.as_ref().unwrap()).unwrap()
}

fn event_kinds(feedback: &gait_proto::gait::sandbox::v1::Feedback) -> Vec<String> {
    feedback
        .events
        .iter()
        .map(|event| match event.body.as_ref() {
            Some(event::Body::Payload(payload)) => {
                // Only the variant: payload fields can carry per-run temp paths.
                let kind = format!("{:?}", payload.kind);
                let variant = kind
                    .strip_prefix("Some(")
                    .and_then(|k| k.split('(').next())
                    .unwrap_or(&kind);
                format!("payload:{variant}")
            }
            Some(event::Body::Replace(_)) => "replace".into(),
            Some(event::Body::Redact(_)) => "redact".into(),
            None => "none".into(),
        })
        .collect()
}

fn assert_pair(
    model: &gait_proto::gait::sandbox::v1::Feedback,
    script: &gait_proto::gait::sandbox::v1::Feedback,
    model_result: Value,
    script_contains: &str,
) {
    assert_eq!(model.is_error, None);
    assert_eq!(result(model), model_result);
    assert_eq!(script.is_error, Some(true));
    let text = result(script).as_str().unwrap().to_owned();
    assert!(text.contains(script_contains), "script error: {text}");
    assert_eq!(event_kinds(model), event_kinds(script));
}

fn base() -> (tempfile::TempDir, tempfile::TempDir, Scope) {
    let gait = tempfile::tempdir().unwrap();
    let code = tempfile::tempdir().unwrap();
    let requested = scope(code.path(), false, &[gait.path()]);
    (gait, code, requested)
}

fn spool(gait: &Path, n: &str) -> PathBuf {
    // Under the session's outputs dir: a sealed call may write only there
    // inside the gait dir.
    let dir = gait_state::session::live::outputs_dir(gait, "failed-tool-hand").join("spools");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(n)
}

#[test]
fn grep_with_a_bad_pattern() {
    let (gait, code, requested) = base();
    let args = serde_json::json!({"pattern":"("});
    let m = run(
        gait.path(),
        code.path(),
        "grep",
        args.clone(),
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        None,
    );
    let model = result(&m).as_str().unwrap().to_owned();
    assert!(model.starts_with("[grep error: Invalid regex pattern: ") && model.ends_with(']'));
    assert_eq!(
        std::fs::read_to_string(spool(gait.path(), "m")).unwrap(),
        format!("\n{model}\n")
    );
    let s = run(
        gait.path(),
        code.path(),
        "grep",
        args.clone(),
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        None,
    );
    assert_pair(&m, &s, Value::String(model.clone()), &model);
}

#[test]
fn grep_with_a_bad_include_glob() {
    let (gait, code, requested) = base();
    let args = serde_json::json!({"pattern":"x","include":"["});
    let m = run(
        gait.path(),
        code.path(),
        "grep",
        args,
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        None,
    );
    let model = result(&m).as_str().unwrap().to_owned();
    assert!(model.starts_with("[grep error: Invalid include glob: "));
    assert_eq!(
        std::fs::read_to_string(spool(gait.path(), "m")).unwrap(),
        format!("\n{model}\n")
    );
    let s = run(
        gait.path(),
        code.path(),
        "grep",
        serde_json::json!({"pattern":"x","include":"["}),
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        None,
    );
    assert_pair(&m, &s, Value::String(model.clone()), &model);
}

#[test]
fn grep_timeout_keeps_partial_matches() {
    let (gait, code, requested) = base();
    let bin = tempfile::tempdir().unwrap();
    let rg = bin.path().join("rg");
    crate::write_executable::write_executable(
        &rg,
        "#!/bin/sh\nprintf 'a.txt:1:needle-partial\\n'\nexec sleep 30\n",
    );
    std::fs::write(gait.path().join("gait.jsonc"), "{\"tool_timeout_secs\":1}").unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let m = run(
        gait.path(),
        code.path(),
        "grep",
        serde_json::json!({"pattern":"needle"}),
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        Some(&path),
    );
    assert_eq!(
        result(&m),
        "[grep error: ripgrep search timed out after 1s]"
    );
    assert_eq!(
        std::fs::read_to_string(spool(gait.path(), "m")).unwrap(),
        format!(
            "a.txt:1:needle-partial\n\n{}\n",
            result(&m).as_str().unwrap()
        )
    );
    let s = run(
        gait.path(),
        code.path(),
        "grep",
        serde_json::json!({"pattern":"needle"}),
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        Some(&path),
    );
    assert_pair(&m, &s, result(&m), "ripgrep search timed out after 1s");
    assert!(result(&s)
        .as_str()
        .unwrap()
        .contains("a.txt:1:needle-partial"));
}

#[test]
fn shell_with_a_missing_cwd() {
    let (gait, code, requested) = base();
    let args = serde_json::json!({"cmd":"touch ran","reason":"t","cwd":"nope"});
    let m = run(
        gait.path(),
        code.path(),
        "shell",
        args.clone(),
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        None,
    );
    let expected =
        serde_json::json!({"output":"cd: no such directory: nope","exit_code":1.0,"not_run":true});
    let s = run(
        gait.path(),
        code.path(),
        "shell",
        serde_json::json!({"cmd":"touch ran","reason":"t","cwd":"nope"}),
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        None,
    );
    assert_pair(&m, &s, expected, "cd: no such directory: nope");
    assert!(!contains_named(gait.path(), "ran") && !contains_named(code.path(), "ran"));
}

fn contains_named(root: &Path, name: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        path.file_name().is_some_and(|n| n == name)
            || (path.is_dir() && contains_named(&path, name))
    })
}

#[test]
fn shell_with_a_cwd_outside_the_scope() {
    let (gait, code, requested) = base();
    let outside = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(outside.path()).unwrap();
    let args = serde_json::json!({"cmd":"touch must-not-run","reason":"t","cwd":cwd});
    let m = run(
        gait.path(),
        code.path(),
        "shell",
        args,
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        None,
    );
    let expected = format!("cd: outside sandbox scope: {}", cwd.display());
    let s = run(
        gait.path(),
        code.path(),
        "shell",
        serde_json::json!({"cmd":"touch must-not-run","reason":"t","cwd":cwd}),
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        None,
    );
    assert_pair(
        &m,
        &s,
        serde_json::json!({"output":expected,"exit_code":1.0,"not_run":true}),
        &expected,
    );
    assert!(!outside.path().join("must-not-run").exists());
}

struct HeldPid {
    path: PathBuf,
}
impl Drop for HeldPid {
    fn drop(&mut self) {
        if let Ok(pid) = std::fs::read_to_string(&self.path)
            .unwrap_or_default()
            .trim()
            .parse()
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

fn timeout_shell(seal: bool) {
    let (gait, code, mut requested) = base();
    if seal {
        requested.read_all = true;
        requested
            .writable
            .push(code.path().to_string_lossy().into_owned());
        requested
            .writable
            .push(gait.path().to_string_lossy().into_owned());
    }
    std::fs::write(gait.path().join("gait.jsonc"), "{\"shell_timeout_secs\":1}").unwrap();
    let held_path = code.path().join("held.pid");
    let command = format!(
        "echo partial-line; setsid sleep 20 & echo $! > {}; sleep 30",
        held_path.display()
    );
    let args = serde_json::json!({
        "cmd": command,
        "reason": "t",
        "cwd": "."
    });
    let msp = spool(gait.path(), "m");
    let held = HeldPid {
        path: code.path().join("held.pid"),
    };
    let m = run(
        gait.path(),
        code.path(),
        "shell",
        args.clone(),
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &msp,
        seal,
        None,
    );
    assert!(held.path.exists());
    let output = result(&m)["output"].as_str().unwrap().to_owned();
    assert!(
        output.starts_with("[shell: killed after 1s")
            && output.contains(msp.to_str().unwrap())
            && output.contains("[cwd: ")
    );
    assert_eq!(result(&m)["exit_code"], 124.0);
    assert!(std::fs::read_to_string(&msp)
        .unwrap()
        .contains("partial-line"));
    drop(held);
    std::fs::remove_file(code.path().join("held.pid")).unwrap();

    let ssp = spool(gait.path(), "s");
    let held = HeldPid {
        path: code.path().join("held.pid"),
    };
    let s = run(
        gait.path(),
        code.path(),
        "shell",
        args,
        OutputPresentation::CodemodeFull,
        Some(requested),
        &ssp,
        seal,
        None,
    );
    assert!(held.path.exists());
    let expected_script_output = output.replace(msp.to_str().unwrap(), ssp.to_str().unwrap());
    assert_pair(&m, &s, result(&m), &expected_script_output);
    assert!(result(&s).as_str().unwrap().contains("partial-line"));
    assert!(result(&s).as_str().unwrap().contains("[exit 124]"));
    if seal {
        for feedback in [&m, &s] {
            assert!(feedback.events.iter().any(|event| {
                matches!(
                    event.body.as_ref(),
                    Some(event::Body::Payload(payload))
                        if matches!(
                            payload.kind.as_ref(),
                            Some(gait_proto::gait::log::v1::payload::Kind::SandboxApplied(applied))
                                if applied.enforcement == 1
                        )
                )
            }));
        }
    }
    drop(held);
    std::fs::remove_file(code.path().join("held.pid")).unwrap();
}

#[test]
fn shell_timeout_keeps_partial_output() {
    timeout_shell(false);
}
#[test]
fn sealed_shell_timeout_keeps_partial_output() {
    timeout_shell(true);
}

#[test]
fn shell_that_exits_non_zero_is_a_result() {
    let (gait, code, requested) = base();
    let args = serde_json::json!({"cmd":"echo out; exit 3","reason":"t"});
    let m = run(
        gait.path(),
        code.path(),
        "shell",
        args.clone(),
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        None,
    );
    assert_eq!(m.is_error, None);
    assert_eq!(result(&m)["exit_code"], 3.0);
    let s = run(
        gait.path(),
        code.path(),
        "shell",
        args,
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        None,
    );
    assert_eq!(s.is_error, None);
    assert_eq!(result(&s)["exit_code"], 3.0);
    assert_eq!(event_kinds(&m), event_kinds(&s));
}

#[test]
fn grep_without_a_match_is_a_result() {
    let (gait, code, requested) = base();
    std::fs::write(code.path().join("one.txt"), "present\n").unwrap();
    let m = run(
        gait.path(),
        code.path(),
        "grep",
        serde_json::json!({"pattern":"absent-zzz"}),
        OutputPresentation::ModelPreview,
        Some(requested.clone()),
        &spool(gait.path(), "m"),
        false,
        None,
    );
    assert_eq!(m.is_error, None);
    assert_eq!(result(&m), "No files found");
    let s = run(
        gait.path(),
        code.path(),
        "grep",
        serde_json::json!({"pattern":"absent-zzz"}),
        OutputPresentation::CodemodeFull,
        Some(requested),
        &spool(gait.path(), "s"),
        false,
        None,
    );
    assert_eq!(s.is_error, None);
    assert_eq!(result(&s), "No files found");
    assert_eq!(event_kinds(&m), event_kinds(&s));
}

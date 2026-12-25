//! End-to-end test for `gait reply` (the `reply` op in src/ops/session.rs),
//! spawned as a subprocess. Follows the same subprocess-spawn convention as
//! run_tool_hand.rs in this same tests/ dir.
use std::path::Path;

fn make_session(ws: &Path, id: &str) -> std::path::PathBuf {
    let tx_path = gait_state::session::live::log_path(ws, id);
    std::fs::create_dir_all(tx_path.parent().unwrap()).unwrap();
    tx_path
}

fn seed_clarify(tx_path: &Path, item: gait_state::proto::gait::log::v1::ClarifyItem) {
    let body = gait_state::proto::events::clarify(&[item]);
    gait_state::proto::wire::append(tx_path, body).unwrap();
}

#[test]
fn cmd_reply_answers_pending_clarify_via_subprocess() {
    let ws = tempfile::TempDir::new().unwrap();
    let tx = make_session(ws.path(), "scli02");
    seed_clarify(
        &tx,
        gait_state::proto::gait::log::v1::ClarifyItem {
            id: "c1".into(),
            content: "which db?".into(),
            why: "ambiguous".into(),
            kind: gait_state::proto::gait::log::v1::ClarifyKind::Is as i32,
            options: vec![],
        },
    );
    let exe = env!("CARGO_BIN_EXE_gait");
    let output = std::process::Command::new(exe)
        .args([
            "reply",
            "--id",
            "scli02",
            "--message",
            "postgres",
            "--gait-dir",
        ])
        .arg(ws.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"sessionId": "scli02", "kind": "clarify", "id": "c1"})
    );
    let state = gait_state::session::log::session_state(&tx).unwrap();
    assert!(matches!(
        state,
        gait_state::session::log::SessionState::Idle
    ));
}

#[test]
fn cmd_reply_errors_when_nothing_pending_via_subprocess() {
    let ws = tempfile::TempDir::new().unwrap();
    // A session that exists (it has a log) with nothing pending. A session
    // with no log at all is "no such session" now that reply takes the lock.
    let tx = make_session(ws.path(), "scli03");
    std::fs::write(&tx, "").unwrap();
    let exe = env!("CARGO_BIN_EXE_gait");
    let output = std::process::Command::new(exe)
        .args([
            "reply",
            "--id",
            "scli03",
            "--message",
            "postgres",
            "--gait-dir",
        ])
        .arg(ws.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(65));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no pending"));
}

#[test]
fn reply_without_a_message_is_a_usage_error() {
    let ws = tempfile::TempDir::new().unwrap();
    let _tx = make_session(ws.path(), "scli04");
    let exe = env!("CARGO_BIN_EXE_gait");
    let output = std::process::Command::new(exe)
        .args(["reply", "--id", "scli04", "--gait-dir"])
        .arg(ws.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// End-to-end: `gait allow --scope once` lets through only the call the
/// granted pattern names. Reuses the run harness of `subagent_run.rs`, which
/// is linux-only (cgroups, /proc); the `use` lines are gated with the module.
#[cfg(target_os = "linux")]
mod allow_once_e2e {
    use crate::subagent_run::{context, shell, Role, Run};
    use serial_test::serial;
    use std::collections::HashMap;
    use std::fmt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Command, ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    /// Every `gait` call gets the harness env: the run's HOME, its identity
    /// dir, and any ambient GAIT_* variables removed.
    fn gait_cmd(run: &Run) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_gait"));
        c.env("HOME", run._tmp.path().join("home"))
            .env("GAIT_IDENTITY_DIR", run.identity.path());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GAIT_") {
                c.env_remove(&key);
            }
        }
        c
    }

    /// `(session id, state)` of the run's one session, from `gait ps`.
    fn ps_state(run: &Run) -> (String, String) {
        let out = gait_cmd(run)
            .arg("ps")
            .arg("--gait-dir")
            .arg(&run.gd)
            .current_dir(&run.code)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "gait ps failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let value: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
        let items = value["items"].as_array().expect("ps items").clone();
        assert_eq!(items.len(), 1, "expected one session, got {value}");
        (
            items[0]["sessionId"]
                .as_str()
                .unwrap_or_else(|| panic!("ps shape: {value}"))
                .to_string(),
            items[0]["state"].as_str().unwrap().to_string(),
        )
    }

    /// After a run or resume exited, the session must be awaiting permission;
    /// a different state fails with the exit status and stderr.
    fn assert_awaiting_permission(run: &Run, status: impl fmt::Display, stderr: String) -> String {
        let (session_id, state) = ps_state(run);
        let stdout = std::fs::read_to_string(run._tmp.path().join("stdout")).unwrap_or_default();
        let resume_stdout =
            std::fs::read_to_string(run._tmp.path().join("resume.stdout")).unwrap_or_default();
        let logs = crate::subagent_run::walk_logs(&run.gd).join("\n---\n");
        assert_eq!(
            state,
            "awaiting-permission",
            "exit {status}; stderr:\n{stderr}\nrun stdout:\n{stdout}\nresume stdout:\n{resume_stdout}\nlogs:\n{logs}\n{}",
            context(run)
        );
        session_id
    }

    fn wait_exit(mut child: std::process::Child, stderr_path: &Path) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "gait did not exit; stderr:\n{}",
                std::fs::read_to_string(stderr_path).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Resume the paused session with no prompt (no `--auto-approve`): a
    /// granted once-call runs, an ungranted one pauses and the process exits.
    fn resume(run: &Run, session_id: &str) -> (ExitStatus, String) {
        let stderr_path = run._tmp.path().join("resume.stderr");
        let stdout_path = run._tmp.path().join("resume.stdout");
        let child = gait_cmd(run)
            .arg("--gait-dir")
            .arg(&run.gd)
            .args(["run", "--session", session_id, "--inference", "fake"])
            .current_dir(&run.code)
            .stdin(Stdio::null())
            .stdout(Stdio::from(std::fs::File::create(&stdout_path).unwrap()))
            .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        let status = wait_exit(child, &stderr_path);
        let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
        (status, stderr)
    }

    fn allow(run: &Run, session_id: &str, pattern: &str) {
        let out = gait_cmd(run)
            .arg("allow")
            .args(["--id", session_id])
            .args(["--pattern", pattern])
            .args(["--scope", "once"])
            .arg("--gait-dir")
            .arg(&run.gd)
            .current_dir(&run.code)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "gait allow {pattern} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    #[serial]
    fn allow_once_lets_through_only_the_call_asked_about() {
        // step = number of tool results in the request. `rm b` is asked twice
        // (identical calls); only the granted one may run.
        let mut plan = HashMap::new();
        plan.insert((Role::Parent, 0), shell("rm a"));
        plan.insert((Role::Parent, 1), shell("rm b"));
        plan.insert((Role::Parent, 2), shell("rm b"));
        let mut run = Run::start_asking(plan);
        std::fs::write(run.code.join("a"), "a").unwrap();
        std::fs::write(run.code.join("b"), "b").unwrap();

        // 1. The run pauses on `rm a`; both files still exist.
        let status = run.finish();
        let stderr = std::fs::read_to_string(&run.stderr).unwrap_or_default();
        let session_id = assert_awaiting_permission(&run, status, stderr);
        assert!(
            run.code.join("a").exists(),
            "`a` was removed before the grant; {}",
            context(&run)
        );
        assert!(run.code.join("b").exists());

        // 2. Allow `shell:rm a` once and resume: gait removes `a` itself, then
        // the model's `rm b` pauses again.
        allow(&run, &session_id, "shell:rm a");
        let (status, stderr) = resume(&run, &session_id);
        let _ = assert_awaiting_permission(&run, status, stderr);
        assert!(
            !run.code.join("a").exists(),
            "the granted `rm a` did not run; {}",
            context(&run)
        );
        assert!(
            run.code.join("b").exists(),
            "`b` was removed without a grant; {}",
            context(&run)
        );

        // 3. Allow `shell:rm b` once and resume: `b` is removed, the identical
        // second ask pauses again — the once grant covered only the one call.
        allow(&run, &session_id, "shell:rm b");
        let (status, stderr) = resume(&run, &session_id);
        let _ = assert_awaiting_permission(&run, status, stderr);
        assert!(
            !run.code.join("b").exists(),
            "the granted `rm b` did not run; {}",
            context(&run)
        );
    }
}

//! A reader that went away (a closed pipe) must not end a run: the progress lines
//! and results written to it are dropped. std's `println!`/`eprintln!` panic on
//! EPIPE (Rust ignores SIGPIPE), which killed a `gait workflow run` under a worker.
use std::path::Path;
use std::process::{Command, Stdio};

pub(super) fn gait_dir_with_workflow(root: &Path) -> std::path::PathBuf {
    let dir = root.join("gd");
    std::fs::create_dir_all(dir.join("codebase")).unwrap();
    std::fs::create_dir_all(dir.join("workflows")).unwrap();
    for args in [
        &["init", "--initial-branch=main"][..],
        &["commit", "--allow-empty", "-m", "init"][..],
    ] {
        Command::new("git")
            .args(args)
            .current_dir(&dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t.com")
            .output()
            .unwrap();
    }
    std::fs::write(
        dir.join("workflows").join("w.js"),
        "await gait.wf.config({ name: \"w\" });\nawait gait.wf.shell({ id: \"s\", script: \"true\" });\n",
    )
    .unwrap();
    dir
}

/// A pipe whose reading end is already closed.
fn broken_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    Stdio::from(writer)
}

pub(super) fn gait(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gait"));
    cmd.args(args).arg("--gait-dir").arg(dir);
    cmd.env_remove("GAIT_DIR")
        .env_remove("TRACEPARENT")
        .env_remove("BAGGAGE");
    cmd.stdin(Stdio::null());
    cmd
}

#[test]
fn a_workflow_run_survives_a_closed_stderr() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let status = gait(&dir, &["workflow", "run", "w"])
        .stdout(Stdio::null())
        .stderr(broken_pipe())
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
}

#[test]
fn a_workflow_list_survives_a_closed_stdout() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let status = gait(&dir, &["workflow", "list"])
        .stdout(broken_pipe())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status:?}");
}

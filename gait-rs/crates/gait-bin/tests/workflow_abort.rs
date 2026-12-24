//! `gait workflow abort` against the real binary: a live run in another process is
//! stopped with what it started, and the log is written only once it has ended.
#![cfg(unix)]

use std::path::Path;
use std::process::Stdio;

use serde_json::Value;

use super::closed_pipe::{gait, gait_dir_with_workflow};
use super::run_lock::{wait_until, Gait, Leftover};

/// The events of a run's log.
fn events(run_dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(run_dir.join("log.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The entry of `run_id` in `gait workflow list`.
fn listed(root: &Path, dir: &Path, run_id: &str) -> Value {
    let output = gait(dir, &["workflow", "list"])
        .env("HOME", root)
        .output()
        .unwrap();
    let list: Value = serde_json::from_slice(&output.stdout).unwrap();
    list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["run_id"] == run_id)
        .unwrap_or_else(|| panic!("{run_id} not in {list}"))
        .clone()
}

#[test]
fn abort_stops_a_live_run_and_its_command() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let id_file = root.path().join("run.id");
    let lock_file = root.path().join("run.lock");
    let pid_file = root.path().join("command.pid");
    let script = format!(
        "sleep 600 & echo $! > '{0}.tmp' && mv '{0}.tmp' '{0}'; wait",
        pid_file.display()
    );
    std::fs::write(
        dir.join("workflows").join("w.js"),
        format!(
            "await gait.wf.config({{ name: \"w\" }});\nawait gait.wf.shell({{ id: \"s\", script: {} }});\n",
            serde_json::to_string(&script).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("workflows").join("next.js"),
        "await gait.wf.config({ name: \"next\" });\nawait gait.wf.shell({ id: \"s\", script: \"true\" });\n",
    )
    .unwrap();

    let mut run = Gait(
        gait(
            &dir,
            &[
                "workflow",
                "run",
                "--run-id-file",
                id_file.to_str().unwrap(),
                "--lock-file",
                lock_file.to_str().unwrap(),
                "w",
            ],
        )
        .env("HOME", root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    );
    wait_until("the run's command", || {
        let exited = run.0.try_wait().unwrap();
        assert!(exited.is_none(), "gait ended early: {exited:?}");
        pid_file.exists()
    });
    let command = Leftover(
        std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    );
    let run_id = std::fs::read_to_string(&id_file).unwrap();
    let run_dir = dir.join("workflow-runs").join(&run_id);
    let live = listed(root.path(), &dir, &run_id);
    assert_eq!(live["live"], true, "{live}");
    assert_eq!(live["status"], "running", "{live}");

    let abort = gait(&dir, &["workflow", "abort", &run_id])
        .env("HOME", root.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&abort.stderr);
    assert_eq!(abort.status.code(), Some(0), "{stderr}");
    let answer: Value = serde_json::from_slice(&abort.stdout).unwrap();
    assert_eq!(answer["action"], "aborted");

    // The aborted process is gone or ending: its lock file is free at once.
    let next = gait(
        &dir,
        &[
            "workflow",
            "run",
            "--lock-file",
            lock_file.to_str().unwrap(),
            "next",
        ],
    )
    .env("HOME", root.path())
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&next.stderr);
    assert_eq!(next.status.code(), Some(0), "{stderr}");

    let mut status = None;
    wait_until("the run to exit", || {
        status = run.0.try_wait().unwrap();
        status.is_some()
    });
    assert_eq!(status.unwrap().code(), Some(143));
    wait_until("the command to be gone", || {
        // SAFETY: signal 0 only asks whether the process exists.
        unsafe { libc::kill(command.0, 0) != 0 }
    });

    let dead = listed(root.path(), &dir, &run_id);
    assert_eq!(dead["live"], false, "{dead}");
    assert_eq!(dead["status"], "failed", "{dead}");
    let events = events(&run_dir);
    assert_eq!(
        events.last().unwrap()["workflowError"]["failedNode"],
        "s",
        "{events:?}"
    );
    assert!(!run_dir.join("stop_request").exists());
}

#[test]
fn a_run_s_own_commands_cannot_abort_it() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let id_file = root.path().join("run.id");
    let abort_from = |place: &str| {
        let command = format!(
            "'{}' workflow abort \"$WORKFLOW_ID\" --gait-dir '{}' 2> '{}'; true",
            env!("CARGO_BIN_EXE_gait"),
            dir.display(),
            root.path().join(place).display()
        );
        serde_json::to_string(&command).unwrap()
    };
    std::fs::write(
        dir.join("workflows").join("w.js"),
        format!(
            "await gait.wf.config({{ name: \"w\", record: {{ commands: [{{ id: \"r\", command: {} }}] }} }});\n\
             await gait.wf.shell({{ id: \"s\", script: {}, hooks: {{ before: {} }} }});\n",
            abort_from("record"),
            abort_from("step"),
            abort_from("hook")
        ),
    )
    .unwrap();

    let run = gait(
        &dir,
        &[
            "workflow",
            "run",
            "--run-id-file",
            id_file.to_str().unwrap(),
            "w",
        ],
    )
    .env("HOME", root.path())
    .output()
    .unwrap();

    let stderr = String::from_utf8_lossy(&run.stderr);
    assert_eq!(run.status.code(), Some(0), "{stderr}");
    for place in ["record", "hook", "step"] {
        let said = std::fs::read_to_string(root.path().join(place)).unwrap();
        assert!(said.contains("from inside it"), "{place}: {said}");
    }
    let run_id = std::fs::read_to_string(&id_file).unwrap();
    assert_eq!(listed(root.path(), &dir, &run_id)["status"], "done");
}

#[test]
fn abort_waits_for_the_lock_of_a_run_without_a_log() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let run_dir = dir.join("workflow-runs").join("w-1");
    std::fs::create_dir_all(&run_dir).unwrap();
    // This test is the engine: it holds the run's lock and has logged nothing.
    let engine = std::fs::File::create(run_dir.join("lock")).unwrap();
    engine.try_lock().unwrap();

    let mut abort = Gait(
        gait(&dir, &["workflow", "abort", "w-1"])
            .env("HOME", root.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let request = run_dir.join("stop_request");
    wait_until("the stop request", || {
        let exited = abort.0.try_wait().unwrap();
        assert!(exited.is_none(), "abort ended early: {exited:?}");
        request.exists()
    });
    assert!(!run_dir.join("log.jsonl").exists());

    drop(engine);
    let mut status = None;
    wait_until("abort to end", || {
        status = abort.0.try_wait().unwrap();
        status.is_some()
    });
    assert_eq!(status.unwrap().code(), Some(0));
    let events = events(&run_dir);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["workflowError"]["error"], "aborted by user");
    assert!(!request.exists());
}

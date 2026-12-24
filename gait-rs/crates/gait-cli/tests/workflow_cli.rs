//! `gait workflow run|continue|abort|list` wiring through
//! `gait_workflow::launch` — script workflow runs, drift handling, and log
//! round-trips, driven directly through the CLI command functions.

use std::path::Path;

use gait_cli::cli::workflow::{
    cmd_workflow_abort, cmd_workflow_continue, cmd_workflow_run, cmd_workflow_types,
    workflow_list_json,
};

/// A temp gait_dir with a git repo (main branch, one empty commit) — copied
/// from `crates/gait-workflow/tests/script_basic.rs`.
fn init_git_repo(gait_dir: &Path) {
    std::process::Command::new("git")
        .args(["init", "--initial-branch=main"])
        .current_dir(gait_dir)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "--allow-empty", "-m", "init"])
        .current_dir(gait_dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "t@t.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "t@t.com")
        .output()
        .unwrap();
}

/// The script engine expects a `codebase` directory inside the gait_dir (the
/// script helper from script_basic.rs passes the gait_dir itself as the
/// codebase, so this mirrors that setup). Shell steps execute in the run
/// worktree, not here — this is just part of the expected directory layout.
fn init_codebase(gait_dir: &Path) {
    std::fs::create_dir_all(gait_dir.join("codebase")).unwrap();
}

/// Run ids from `workflow_list_json` (order as listed).
fn run_ids(gait_dir: &Path) -> Vec<String> {
    workflow_list_json(gait_dir)["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap().to_string())
        .collect()
}

/// A corrupt (non-tail) line hard-errors the abort instead of being
/// swallowed, and the corrupt log file is left byte-identical.
#[test]
fn read_errors_are_not_swallowed_by_abort() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    let run_dir = gait_dir.join("workflow-runs").join("mid-corrupt-run");
    std::fs::create_dir_all(&run_dir).unwrap();
    // Line 1 is corrupt garbage; line 2 is a valid-looking event. Because the
    // corrupt line is NOT last, read_events must hard-error (not self-heal).
    std::fs::write(
        run_dir.join("log.jsonl"),
        "{\"version\":1,garbage\n{\"version\":1,\"id\":\"b\",\"seq\":2,\"kind\":null}\n",
    )
    .unwrap();

    let before = std::fs::read(run_dir.join("log.jsonl")).unwrap();
    let err = cmd_workflow_abort(&["mid-corrupt-run".to_string()], gait_dir.clone(), false)
        .expect_err("abort of a corrupt (non-tail) log must be an error, not Ok");
    assert_eq!(
        std::fs::read(run_dir.join("log.jsonl")).unwrap(),
        before,
        "a failed abort must leave the corrupt log byte-identical (no error event appended)"
    );
    let message = format!("{err:#}");
    assert!(
        message.contains("corrupt workflow run log"),
        "abort surfaces the read error instead of swallowing it, got: {message}"
    );
}

fn write_script(gait_dir: &Path, name: &str, marker_file: &Path, marker_text: &str) {
    std::fs::create_dir_all(gait_dir.join("workflows")).unwrap();
    // `script` runs as `sh -c <script>`, so write the marker from there. The
    // step object is embedded with serde_json::to_string so all quoting
    // (marker text, paths with spaces) is correct.
    let step = serde_json::json!({
        "id": "mark",
        "script": format!("printf %s \"$MARKER\" > '{}'", marker_file.display()),
        "env": { "MARKER": marker_text },
    });
    std::fs::write(
        gait_dir.join("workflows").join(format!("{name}.js")),
        format!(
            "await gait.wf.config({{ name: {} }});\nawait gait.wf.shell({});\n",
            serde_json::to_string(name).unwrap(),
            serde_json::to_string(&step).unwrap(),
        ),
    )
    .unwrap();
}

/// `gait workflow types` writes the generated `gait.d.ts` into
/// `<gait_dir>/workflows/` (creating the directory on a fresh gait dir) and
/// the file matches `render_dts()` exactly.
#[test]
fn workflow_types_writes_dts_into_workflows_dir() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    assert!(!gait_dir.join("workflows").exists(), "fresh gait dir");

    cmd_workflow_types(&[], gait_dir.clone(), false).expect("types succeeds");

    let written = std::fs::read_to_string(gait_dir.join("workflows").join("gait.d.ts"))
        .expect("gait.d.ts written");
    assert_eq!(written, gait_workflow::types::render_dts());
}

/// Only script workflows run: `<name>.js` runs and writes its marker; a name
/// that has only a `.yaml` file fails with `LaunchError::NotFound`; a
/// finished script run resumes successfully.
#[tokio::test]
async fn only_script_workflows_run_and_resume() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);

    let marker_x = td.path().join("marker-x");
    write_script(&gait_dir, "x", &marker_x, "from-script");
    std::fs::write(
        gait_dir.join("workflows").join("x.yaml"),
        "name: x\nnodes:\n  - id: a\n    shell: \"echo from-yaml\"\n",
    )
    .unwrap();

    cmd_workflow_run(&["x".to_string()], gait_dir.clone())
        .await
        .expect("run with both files present uses the script engine");

    let from_script = std::fs::read_to_string(&marker_x).unwrap();
    assert_eq!(from_script, "from-script");

    // YAML-only name: no engine runs it — the launch refuses with NotFound.
    std::fs::write(
        gait_dir.join("workflows").join("y.yaml"),
        "name: y\nnodes:\n  - id: a\n    shell: \"echo from-yaml\"\n",
    )
    .unwrap();
    let err = cmd_workflow_run(&["y".to_string()], gait_dir.clone())
        .await
        .expect_err("a YAML-only name is not runnable");
    assert!(
        matches!(
            coded_error::downcast_ref::<gait_workflow::launch::LaunchError>(&err),
            Some(gait_workflow::launch::LaunchError::NotFound { .. })
        ),
        "YAML-only name fails with LaunchError::NotFound, got: {err:#}"
    );

    let ids = run_ids(&gait_dir);
    let x_id = ids
        .iter()
        .find(|id| id.starts_with("x-"))
        .expect("script run id in list")
        .clone();
    cmd_workflow_continue(&[x_id], gait_dir.clone())
        .await
        .expect("continue of the finished script run succeeds");
}

/// Continuing after the script changed on disk is a drift error that names
/// `--force`; `--force` resumes the logged source and succeeds.
#[tokio::test]
async fn continue_of_changed_script_is_drift_without_force() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);

    let marker = td.path().join("marker-drift");
    write_script(&gait_dir, "d", &marker, "v1");
    cmd_workflow_run(&["d".to_string()], gait_dir.clone())
        .await
        .expect("first run completes");
    let run_id = run_ids(&gait_dir)[0].clone();

    write_script(&gait_dir, "d", &marker, "v2-changed");

    let err = cmd_workflow_continue(std::slice::from_ref(&run_id), gait_dir.clone())
        .await
        .expect_err("changed script is drift without --force");
    let text = format!("{err:#}");
    assert!(text.contains("changed"), "drift text: {text}");
    assert!(
        text.contains("--force"),
        "drift text mentions --force: {text}"
    );

    cmd_workflow_continue(&[run_id, "--force".to_string()], gait_dir.clone())
        .await
        .expect("--force resumes the logged source");
}

/// Script runs through the CLI: gate pause (exit 2) + resume, list shows the
/// runs, abort folds a run to failed, and the log records it all.
#[tokio::test]
async fn run_list_continue_abort_log_roundtrip() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);

    std::fs::create_dir_all(gait_dir.join("workflows")).unwrap();
    std::fs::write(
        gait_dir.join("workflows").join("g.js"),
        r#"
        await gait.wf.config({ name: "g" });
        await gait.wf.gate({ id: "g", message: "m" });
    "#,
    )
    .unwrap();

    let code = cmd_workflow_run(&["g".to_string()], gait_dir.clone())
        .await
        .expect("gated run pauses (not a command error)");
    assert_eq!(code, 2u8, "GatePaused exits 2");

    let ids = run_ids(&gait_dir);
    assert_eq!(ids.len(), 1, "list shows the gated run");
    let run_id = ids[0].clone();

    let code = cmd_workflow_continue(std::slice::from_ref(&run_id), gait_dir.clone())
        .await
        .expect("continue resumes through the gate");
    assert_eq!(code, 0u8);

    // A second gated run is aborted and shows as failed.
    cmd_workflow_run(&["g".to_string()], gait_dir.clone())
        .await
        .expect("second gated run");
    let second = run_ids(&gait_dir)
        .into_iter()
        .find(|id| *id != run_id)
        .expect("second run id");
    cmd_workflow_abort(std::slice::from_ref(&second), gait_dir.clone(), false)
        .expect("abort succeeds");

    let runs = workflow_list_json(&gait_dir)["runs"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(runs.len(), 2);
    assert!(
        runs.iter()
            .any(|r| r["run_id"].as_str() == Some(second.as_str())
                && r["status"].as_str() == Some("failed")),
        "aborted run shows failed: {runs:?}"
    );
}

/// `--run-id-file PATH` holds exactly the run's id once the run is created,
/// in both spellings and with the flag before or after the name; a bad path
/// or a missing value fails before any run is created.
#[tokio::test]
async fn run_id_file_gets_the_run_id() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);
    let marker = td.path().join("marker");
    write_script(&gait_dir, "r", &marker, "ok");

    let first = td.path().join("first.id");
    cmd_workflow_run(
        &[
            "--run-id-file".to_string(),
            first.display().to_string(),
            "r".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect("run with --run-id-file");
    let ids = run_ids(&gait_dir);
    assert_eq!(ids.len(), 1);
    assert_eq!(std::fs::read_to_string(&first).unwrap(), ids[0]);

    let second = td.path().join("second.id");
    cmd_workflow_run(
        &[
            format!("--run-id-file={}", second.display()),
            "r".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect("run with --run-id-file=PATH");
    let ids = run_ids(&gait_dir);
    assert_eq!(ids.len(), 2);
    let written = std::fs::read_to_string(&second).unwrap();
    assert!(ids.contains(&written), "{written} not in {ids:?}");

    let bad = td.path().join("no-such-dir").join("x.id");
    cmd_workflow_run(
        &[
            "--run-id-file".to_string(),
            bad.display().to_string(),
            "r".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect_err("unwritable path fails");
    cmd_workflow_run(&["--run-id-file".to_string()], gait_dir.clone())
        .await
        .expect_err("missing value fails");
    cmd_workflow_run(
        &["--run-id-file=".to_string(), "r".to_string()],
        gait_dir.clone(),
    )
    .await
    .expect_err("empty value fails");
    cmd_workflow_run(
        &[
            "--run-id-file".to_string(),
            "--pretty".to_string(),
            "r".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect_err("a flag-looking value fails");
    cmd_workflow_run(
        &[
            "--run-id-file".to_string(),
            td.path().display().to_string(),
            "r".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect_err("a directory fails");
    assert_eq!(run_ids(&gait_dir).len(), 2, "failed calls start no run");

    // A run that never starts leaves no file, and no temp file either.
    let none = td.path().join("none.id");
    cmd_workflow_run(
        &[
            "--run-id-file".to_string(),
            none.display().to_string(),
            "no-such-workflow".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect_err("unknown workflow fails");
    assert!(!none.exists(), "no id file for a run that never started");
    let leftovers: Vec<_> = std::fs::read_dir(td.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // Flags after the name belong to the workflow, not to gait.
    let late = td.path().join("late.id");
    cmd_workflow_run(
        &[
            "r".to_string(),
            "--run-id-file".to_string(),
            late.display().to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect("trailing --run-id-file is a workflow argument");
    assert!(!late.exists());
}

/// A held `--lock-file` ends `run` with 73: no run, no run id file, and the
/// holder's content untouched.
#[tokio::test]
async fn held_lock_file_creates_no_run() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);
    let marker = td.path().join("marker");
    write_script(&gait_dir, "r", &marker, "ok");

    let lock = td.path().join("run.lock");
    std::fs::write(&lock, "4242").unwrap();
    let holder = std::fs::File::open(&lock).unwrap();
    holder.try_lock().unwrap();
    let id_file = td.path().join("run.id");

    let code = cmd_workflow_run(
        &[
            "--run-id-file".to_string(),
            id_file.display().to_string(),
            "--lock-file".to_string(),
            lock.display().to_string(),
            "r".to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect("a held lock is an exit code, not an error");

    assert_eq!(code, 73u8);
    assert!(run_ids(&gait_dir).is_empty());
    assert!(!id_file.exists());
    assert!(!marker.exists());
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "4242");
}

/// A free `--lock-file` is locked and holds this process's id, in both
/// spellings and on either side of `--run-id-file`. The lock outlasts the call:
/// it ends with the process.
#[tokio::test]
async fn free_lock_file_is_locked_and_holds_the_pid() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);
    let marker = td.path().join("marker");
    write_script(&gait_dir, "r", &marker, "ok");

    let first = td.path().join("first.lock");
    std::fs::write(&first, "a longer content left by an earlier run").unwrap();
    let second = td.path().join("second.lock");
    let first_id = td.path().join("first.id");
    let second_id = td.path().join("second.id");
    let calls = [
        vec![
            "--lock-file".to_string(),
            first.display().to_string(),
            "--run-id-file".to_string(),
            first_id.display().to_string(),
            "r".to_string(),
        ],
        vec![
            format!("--run-id-file={}", second_id.display()),
            format!("--lock-file={}", second.display()),
            "r".to_string(),
        ],
    ];
    for argv in calls {
        let code = cmd_workflow_run(&argv, gait_dir.clone())
            .await
            .expect("run with --lock-file");
        assert_eq!(code, 0u8);
    }

    assert_eq!(run_ids(&gait_dir).len(), 2);
    assert!(first_id.exists() && second_id.exists());
    for lock in [&first, &second] {
        assert_eq!(
            std::fs::read_to_string(lock).unwrap(),
            std::process::id().to_string()
        );
        let other = std::fs::File::open(lock).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    }
}

/// A `--lock-file` that cannot be opened, or has no usable value, is an
/// ordinary error and creates no run; after the name the option is the
/// workflow's.
#[tokio::test]
async fn bad_lock_file_is_an_error() {
    let td = tempfile::TempDir::new().unwrap();
    let gait_dir = td.path().to_path_buf();
    init_git_repo(&gait_dir);
    init_codebase(&gait_dir);
    let marker = td.path().join("marker");
    write_script(&gait_dir, "r", &marker, "ok");
    let id_file = td.path().join("run.id");
    let missing_dir = td.path().join("no-such-dir").join("x.lock");

    for bad in [
        vec![format!("--lock-file={}", missing_dir.display())],
        vec![format!("--lock-file={}", td.path().display())],
        vec!["--lock-file=".to_string()],
        vec!["--lock-file".to_string(), "--pretty".to_string()],
    ] {
        let mut argv = vec![format!("--run-id-file={}", id_file.display())];
        argv.extend(bad);
        argv.push("r".to_string());
        cmd_workflow_run(&argv, gait_dir.clone())
            .await
            .expect_err("a bad --lock-file fails");
    }
    cmd_workflow_run(&["--lock-file".to_string()], gait_dir.clone())
        .await
        .expect_err("missing value fails");
    assert!(run_ids(&gait_dir).is_empty());
    assert!(!id_file.exists());

    let late = td.path().join("late.lock");
    cmd_workflow_run(
        &[
            "r".to_string(),
            "--lock-file".to_string(),
            late.display().to_string(),
        ],
        gait_dir.clone(),
    )
    .await
    .expect("trailing --lock-file is a workflow argument");
    assert!(!late.exists());
}

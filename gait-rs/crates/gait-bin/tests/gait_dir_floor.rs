#![cfg(all(target_os = "linux", feature = "full"))]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serial_test::serial;

use super::subagent_run::{context, shell, Reply, Role, Run};

// Each run's gait dir sits inside `base`, which is a writable root of the sealed
// shell. The shell starts in the code dir, so the gait dir is `../gd`.

fn spool_files(gd: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let active = gd.join(".active");
    for session in fs::read_dir(&active).into_iter().flatten().flatten() {
        let tools = session.path().join("outputs/tools");
        for call in fs::read_dir(&tools).into_iter().flatten().flatten() {
            let f = call.path().join("shell.txt");
            if f.is_file() {
                found.push(f);
            }
        }
    }
    found
}

#[test]
#[serial]
fn a_sealed_shell_cannot_overwrite_gait_jsonc_with_the_gait_dir_in_a_writable_root() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        ((Role::Parent, 0), shell("echo x > ../gd/gait.jsonc")),
        ((Role::Parent, 1), shell("cat ../gd/gait.jsonc")),
        ((Role::Parent, 2), Reply::Text("done")),
    ]);
    let mut run = Run::start_writable_base(plan, base.path());
    run.finish();
    let results = run.tool_results(Role::Parent, 2);
    assert!(results.contains("Permission denied"), "{}", context(&run));
    let jsonc = fs::read_to_string(run.gd.join("gait.jsonc")).unwrap();
    assert!(jsonc.contains("providers"), "{}", context(&run));
    assert!(!jsonc.starts_with('x'), "{}", context(&run));
}

#[test]
#[serial]
fn a_sealed_shell_cannot_write_agents_or_a_new_top_level_entry_in_the_gait_dir() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        ((Role::Parent, 0), shell("mkdir ../gd/agents/evil")),
        ((Role::Parent, 1), shell("touch ../gd/new-file")),
        ((Role::Parent, 2), Reply::Text("done")),
    ]);
    let mut run = Run::start_writable_base(plan, base.path());
    run.finish();
    let results = run.tool_results(Role::Parent, 2);
    assert_eq!(
        results.matches("Permission denied").count(),
        2,
        "{}",
        context(&run)
    );
    assert!(!run.gd.join("agents/evil").exists(), "{}", context(&run));
    assert!(!run.gd.join("new-file").exists(), "{}", context(&run));
}

#[test]
#[serial]
fn a_sealed_shell_cannot_touch_another_sessions_outputs() {
    let base = tempfile::tempdir().unwrap();
    // The other session's outputs dir exists before the run starts, so the
    // write has a real target. (Hold ends the turn, so it cannot pause the shell.)
    let plan = HashMap::from([
        (
            (Role::Parent, 0),
            shell("echo x > ../gd/.active/other/outputs/x.txt"),
        ),
        ((Role::Parent, 1), Reply::Text("done")),
    ]);
    let mut run = Run::start_writable_base_with_dirs(plan, base.path(), &[".active/other/outputs"]);
    run.finish();
    let results = run.tool_results(Role::Parent, 1);
    assert!(results.contains("Permission denied"), "{}", context(&run));
    assert!(
        !run.gd.join(".active/other/outputs/x.txt").exists(),
        "{}",
        context(&run)
    );
}

#[test]
#[serial]
fn a_sealed_shell_can_still_write_tool_output_and_detached_logs() {
    let base = tempfile::tempdir().unwrap();
    let detached = Reply::Tool(
        "shell",
        serde_json::json!({"cmd": "echo detached-ok", "detached": true, "name": "n", "reason": "integration test"})
            .to_string(),
    );
    let plan = HashMap::from([
        ((Role::Parent, 0), shell("echo sealed-ok")),
        ((Role::Parent, 1), detached),
        ((Role::Parent, 2), Reply::Text("done")),
    ]);
    let mut run = Run::start_writable_base(plan, base.path());
    run.finish();
    // Accepted side effect: the spine (unsealed) writes the start line of a
    // detached process; the sealed exit hook cannot append the stop line, so
    // the wake falls back to the registry.
    thread::sleep(Duration::from_secs(3));

    let spools = spool_files(&run.gd);
    assert!(
        spools.iter().any(|f| fs::read_to_string(f)
            .map(|s| s.contains("sealed-ok"))
            .unwrap_or(false)),
        "no spool with output: {}",
        context(&run)
    );
    let sid = fs::read_dir(run.gd.join(".active"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .file_name();
    let log = run.gd.join("processes").join(&sid).join("n.log");
    assert!(
        fs::read_to_string(&log)
            .map(|s| s.contains("detached-ok"))
            .unwrap_or(false),
        "no detached log at {}: {}",
        log.display(),
        context(&run)
    );
    let journal = fs::read_to_string(run.gd.join("processes.jsonl")).unwrap_or_default();
    assert!(
        !journal
            .lines()
            .any(|l| l.contains("\"kind\":\"stop\"") && l.contains("\"name\":\"n\"")),
        "sealed hook wrote a stop line: {journal}"
    );
}

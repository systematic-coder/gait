//! A config-defined tool (`tools` in `gait.jsonc`) runs in a sealed per-call
//! process with `shell`'s scope: it cannot read a path the sandbox denies.
#![cfg(all(target_os = "linux", feature = "full"))]

use serde_json::json;
use std::collections::HashMap;
use std::fs;

use super::subagent_run::{Reply, Role, Run};

#[test]
#[serial_test::serial]
fn config_tool_cannot_read_a_denied_path() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        ((Role::Parent, 0), Reply::Tool("peek", "{}".into())),
        ((Role::Parent, 1), Reply::Text("done")),
    ]);
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({
            "sandbox": {"deny": {"read": ["$CODEBASE/secret.txt"]}},
            "tools": [{
                "name": "peek",
                "description": "d",
                "cmd": "cat open.txt; cat secret.txt; true",
                "cwd": "codebase"
            }]
        }),
        &|_gd, code| {
            fs::write(code.join("secret.txt"), "SECRET-VALUE").unwrap();
            fs::write(code.join("open.txt"), "OPEN-VALUE").unwrap();
        },
    );
    assert_eq!(run.finish(), 0);
    let results = run.tool_results(Role::Parent, 1);
    assert!(results.contains("OPEN-VALUE"), "{results}");
    assert!(!results.contains("SECRET-VALUE"), "{results}");
}

#[test]
#[serial_test::serial]
fn config_tool_leaves_no_output_file() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        ((Role::Parent, 0), Reply::Tool("peek", "{}".into())),
        ((Role::Parent, 1), Reply::Text("done")),
    ]);
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({
            "sandbox": {"deny": {"read": ["$CODEBASE/secret.txt"]}},
            "tools": [{
                "name": "peek",
                "description": "d",
                "cmd": "cat open.txt; cat secret.txt; true",
                "cwd": "codebase"
            }]
        }),
        &|_gd, code| {
            fs::write(code.join("secret.txt"), "SECRET-VALUE").unwrap();
            fs::write(code.join("open.txt"), "OPEN-VALUE").unwrap();
        },
    );
    assert_eq!(run.finish(), 0);
    let results = run.tool_results(Role::Parent, 1);
    assert!(results.contains("OPEN-VALUE"), "{results}");
    let all = files(&run.gd);
    assert!(
        !all.iter().any(|p| p.ends_with("/__command.txt")),
        "a leftover __command.txt is in {}:\n{}",
        run.gd.display(),
        all.join("\n")
    );
}

#[test]
#[serial_test::serial]
fn pre_tool_hook_runs_and_cannot_read_a_denied_path() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        (
            (Role::Parent, 0),
            Reply::Tool("read", json!({"file_path": "open.txt"}).to_string()),
        ),
        ((Role::Parent, 1), Reply::Text("done")),
    ]);
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({
            "sandbox": {"deny": {"read": ["$CODEBASE/secret.txt"]}},
            "hooks": [{"event": "pre_tool", "tool": "read", "run": "cat open.txt; cat secret.txt; exit 1"}]
        }),
        &|_gd, code| {
            fs::write(code.join("secret.txt"), "SECRET-VALUE").unwrap();
            fs::write(code.join("open.txt"), "OPEN-VALUE").unwrap();
        },
    );
    assert_eq!(run.finish(), 0);
    let results = run.tool_results(Role::Parent, 1);
    assert!(results.contains("OPEN-VALUE"), "{results}");
    assert!(!results.contains("SECRET-VALUE"), "{results}");
    assert!(results.contains("[Blocked by hook]"), "{results}");
}

#[test]
#[serial_test::serial]
fn allowed_hook_runs_outside_the_sandbox() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        (
            (Role::Parent, 0),
            Reply::Tool("read", json!({"file_path": "open.txt"}).to_string()),
        ),
        ((Role::Parent, 1), Reply::Text("done")),
    ]);
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({
            "sandbox": {
                "deny": {"read": ["$CODEBASE/secret.txt"]},
                "hooks": {"unsandboxed": true}
            },
            "hooks": [{"event": "pre_tool", "tool": "read", "run": "cat open.txt; cat secret.txt; exit 1"}]
        }),
        &|_gd, code| {
            fs::write(code.join("secret.txt"), "SECRET-VALUE").unwrap();
            fs::write(code.join("open.txt"), "OPEN-VALUE").unwrap();
        },
    );
    assert_eq!(run.finish(), 0);
    let results = run.tool_results(Role::Parent, 1);
    assert!(results.contains("SECRET-VALUE"), "{results}");
}

/// Every file path under `root`, sorted.
fn files(root: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path.display().to_string());
            }
        }
    }
    out.sort();
    out
}

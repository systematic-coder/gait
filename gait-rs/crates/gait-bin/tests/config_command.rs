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

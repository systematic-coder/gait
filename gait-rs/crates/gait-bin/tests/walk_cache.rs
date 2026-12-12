//! Regression: two sealed shell calls in one session, with a stable root
//! (readable but not writable, outside the codebase and the gait dir) holding
//! 5,000 files. The first call builds the session's walk cache and prints the
//! `walk_cache: built` note; the second call must serve the walk from the
//! cache — `walk_cache: hit` — and never re-walk the stable root. The check is
//! on the hand's stderr note lines, so it does not depend on the clock.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use super::subagent_run::{context, shell, Reply, Role, Run};

/// A system tree that is readable, not writable and outside the codebase, the
/// gait dir and every temp dir, so `stable_roots` keeps it in the cached part
/// of the walk. (A temp dir can never be stable: temp is a fresh guard.)
fn stable_system_root() -> &'static str {
    [
        "/usr/share/zoneinfo",
        "/usr/share/doc",
        "/usr/include",
        "/usr/lib",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_dir())
    .expect("a system tree to use as the stable root")
}

/// A sandbox section like the lane's: the codebase readable and writable, one
/// stable system root readable, and name denies for secret-* files.
fn lane_like_sandbox() -> serde_json::Value {
    serde_json::json!({
        "readable": ["$CODEBASE", stable_system_root()],
        "writable": ["$CODEBASE"],
        "deny": {"read": ["**/secret-*.txt"], "write": ["**/secret-*.txt"]}
    })
}

/// The hand's walk-cache note lines, in the order they were printed.
fn walk_notes(run: &Run) -> Vec<String> {
    fs::read_to_string(&run.stderr)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("walk_cache:"))
        .map(str::to_string)
        .collect()
}

/// The walk-cache file names in the session dirs under the gait dir.
fn cache_files(gd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for session in fs::read_dir(gd.join(".active"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for f in fs::read_dir(session.path()).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.starts_with("walk-cache-") {
                out.push(name);
            }
        }
    }
    out
}

fn grep(pattern: &str) -> Reply {
    Reply::Tool(
        "grep",
        serde_json::json!({"pattern": pattern, "path": "."}).to_string(),
    )
}

#[test]
#[serial_test::serial]
fn sealed_calls_after_the_first_do_not_rewalk_stable_roots() {
    let plan = HashMap::from([
        ((Role::Parent, 0), shell("echo sealed-call-1")),
        ((Role::Parent, 1), shell("echo sealed-call-2")),
        ((Role::Parent, 2), Reply::Text("done")),
    ]);
    let mut run = Run::start_with_sandbox(plan, lane_like_sandbox());
    run.finish();
    let notes = walk_notes(&run);
    assert_eq!(notes.len(), 2, "{notes:?}; {}", context(&run));
    assert!(
        notes[0].contains("built"),
        "the first call must build the cache: {notes:?}"
    );
    assert!(
        notes[1].contains("hit"),
        "the second call must hit the cache: {notes:?}"
    );
}

#[test]
#[serial_test::serial]
fn a_file_created_by_a_shell_call_is_name_denied_for_the_next_grep() {
    // Call 1 is a read-only grep (it must not cache the codebase). The shell
    // call then creates a denied file and an allowed control file; the next
    // grep must see the new name deny.
    let plan = HashMap::from([
        ((Role::Parent, 0), grep("MARKER-42")),
        (
            (Role::Parent, 1),
            shell("mkdir -p sub && echo MARKER-42 > sub/secret-1.txt && echo MARKER-42 > sub/open-1.txt"),
        ),
        ((Role::Parent, 2), grep("MARKER-42")),
        ((Role::Parent, 3), Reply::Text("done")),
    ]);
    let mut run = Run::start_with_sandbox(plan, lane_like_sandbox());
    run.finish();
    let results = run.tool_results(Role::Parent, 3);
    assert!(
        results.contains("open-1.txt"),
        "the control file must be found: {results}; {}",
        context(&run)
    );
    assert!(
        !results.contains("secret-1.txt"),
        "the grep after the shell call must not read the new denied file: {results}"
    );
}

#[test]
#[serial_test::serial]
fn shell_and_grep_calls_share_one_cache_entry_and_do_not_thrash() {
    // The cached part is the read-side walk of the stable roots. A shell call
    // and a grep call of one session have the same stable roots and the same
    // patterns, so they share one file; no call overwrites it with a different
    // result and every call after the first is a hit.
    let plan = HashMap::from([
        ((Role::Parent, 0), shell("echo a")),
        ((Role::Parent, 1), grep("zzz-none")),
        ((Role::Parent, 2), shell("echo b")),
        ((Role::Parent, 3), grep("zzz-none")),
        ((Role::Parent, 4), Reply::Text("done")),
    ]);
    let mut run = Run::start_with_sandbox(plan, lane_like_sandbox());
    run.finish();
    let files = cache_files(&run.gd);
    assert_eq!(files.len(), 1, "one cache file per key: {files:?}");
    let notes = walk_notes(&run);
    assert_eq!(notes.len(), 4, "{notes:?}; {}", context(&run));
    assert!(notes[0].contains("built"), "{notes:?}");
    assert!(
        notes[1..].iter().all(|n| n.contains("hit")),
        "every later call must hit: {notes:?}"
    );
}

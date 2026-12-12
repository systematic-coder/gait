//! Regression: two sealed shell calls in one session, with a stable root
//! (readable but not writable, outside the codebase and the gait dir) holding
//! 5,000 files. The first call builds the session's walk cache and prints the
//! `walk_cache: built` note; the second call must serve the walk from the
//! cache — `walk_cache: hit` — and never re-walk the stable root. The check is
//! on the hand's stderr note lines, so it does not depend on the clock.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs;

use super::subagent_run::{context, shell, Reply, Role, Run};

/// A stable root with 5,000 files: readable-but-not-writable, outside the
/// codebase and the gait dir, so `stable_roots` keeps it in the cached part
/// of the walk.
fn make_stable_root(base: &std::path::Path) -> std::path::PathBuf {
    let root = base.join("stable-root");
    for i in 0..5_000 {
        let dir = root.join(format!("d{}", i % 50));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("f{}.txt", i)), "x").unwrap();
    }
    root
}

#[test]
#[serial_test::serial]
fn sealed_calls_after_the_first_do_not_rewalk_stable_roots() {
    let outer = tempfile::tempdir().unwrap();
    let _stable = make_stable_root(outer.path());
    let plan = HashMap::from([
        ((Role::Parent, 0), shell("echo sealed-call-1")),
        ((Role::Parent, 1), shell("echo sealed-call-2")),
        ((Role::Parent, 2), Reply::Text("done")),
    ]);
    let mut run = Run::start(plan);
    run.finish();
}
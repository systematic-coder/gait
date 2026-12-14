//! A call that takes the session lock must not run on an async runtime
//! thread: `SessionLock::acquire` retries a busy lock with a blocking sleep.
//! Inside an `async fn`, such a call must sit inside `in_blocking`,
//! `spawn_blocking` or `undo_off_thread`. A source check, because a test of one
//! site cannot notice that another site was reverted.
use std::fs;
use std::path::{Path, PathBuf};

const LOCKING_CALLS: &[&str] = &[
    "reply_for_items(",
    "reply_auto(",
    "unlock_auto(",
    "session::undo(",
    "bulk_act(",
    "SessionLock::acquire(",
];
const OFF_THREAD: &[&str] = &["in_blocking(", "spawn_blocking(", "undo_off_thread("];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "rs") {
            out.push(path);
        }
    }
}

fn is_fn_line(line: &str) -> bool {
    let code = line.trim_start();
    !code.starts_with("//") && (code.starts_with("fn ") || code.contains(" fn "))
}

/// The locking calls in `source` made from an `async fn` outside any
/// off-thread wrapper: (1-based line, text).
fn violations(source: &str) -> Vec<(usize, String)> {
    // Test modules run on test runtimes and hold locks on purpose.
    let production = source.split("#[cfg(test)]").next().unwrap_or("");
    let lines: Vec<&str> = production.lines().collect();
    let mut found = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        if !LOCKING_CALLS.iter().any(|c| code.contains(c)) || is_fn_line(line) {
            continue;
        }
        let Some(fn_at) = (0..i).rev().find(|&j| is_fn_line(lines[j])) else { continue };
        let wrapped = lines[fn_at..=i]
            .iter()
            .any(|l| OFF_THREAD.iter().any(|w| l.contains(w)));
        if lines[fn_at].contains("async fn") && !wrapped {
            found.push((i + 1, line.trim().to_string()));
        }
    }
    found
}

#[test]
fn no_locking_call_runs_inside_an_async_fn_outside_the_blocking_pool() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/gait-acp/src",
        "crates/gait-workflow/src",
        "crates/gait-bin/src",
        "crates/gait-repl/src",
    ] {
        rust_files(&root.join(dir), &mut files);
    }
    assert!(files.len() > 50, "the scan must find the sources");
    let mut report = String::new();
    for file in files {
        for (line, text) in violations(&fs::read_to_string(&file).unwrap()) {
            report.push_str(&format!("{}:{line}: {text}\n", file.display()));
        }
    }
    assert!(report.is_empty(), "a locking call on a runtime thread:\n{report}");
}

#[test]
fn the_check_flags_a_bare_call_and_accepts_a_wrapped_one() {
    let bare = "async fn f() {\n    gait_ops::session::undo(p);\n}\n";
    assert_eq!(violations(bare).len(), 1);
    let wrapped =
        "async fn f() {\n    tokio::task::spawn_blocking(move || gait_ops::session::undo(p)).await;\n}\n";
    assert!(violations(wrapped).is_empty());
    let sync = "fn f() {\n    gait_ops::session::undo(p);\n}\n";
    assert!(violations(sync).is_empty());
}

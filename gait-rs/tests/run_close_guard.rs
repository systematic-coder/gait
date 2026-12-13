//! A structural guard: the run-closing event constructors — `run_complete`,
//! `run_cancelled`, `run_failed` — are called only from `close_run` (the ONE
//! owner of the run-closing block, in `run_machine.rs`). Allowed exceptions:
//! their definitions in the events module, and callers inside `#[cfg(test)]`
//! code. A failure names the offending file and line.

use std::fs;
use std::path::{Path, PathBuf};

/// The directories that hold this workspace's Rust sources.
fn source_roots() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    vec![root.join("src"), root.join("crates")]
}

fn is_rs(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("rs")
}

/// True when the file is itself a test module — named `tests.rs` or
/// `*_tests.rs` (e.g. `permissions_invariant_tests.rs`) and included through a
/// `#[cfg(test)] mod …;` in its parent.
fn is_test_module(path: &Path) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s == "tests" || s.ends_with("_tests"))
        .unwrap_or(false)
}

/// True when `line_no` sits inside a `#[cfg(test)]` region of `text` — a
/// `#[cfg(test)]` attribute appears above it and brace depth has not yet
/// returned to the level the file had at the attribute. Depth is tracked over
/// the whole file, so the region ends exactly where its braces balance.
fn inside_cfg_test(text: &str, line_no: usize) -> bool {
    let mut depth = 0usize;
    let mut region_depth: Option<usize> = None;
    for (idx, line) in text.lines().enumerate() {
        let current = idx + 1;
        let trimmed = line.trim();
        if trimmed.starts_with("#[cfg(test)]") {
            region_depth = Some(depth);
        }
        depth = depth.saturating_add(line.chars().filter(|c| *c == '{').count());
        depth = depth.saturating_sub(line.chars().filter(|c| *c == '}').count());
        if line.contains('}') && region_depth.is_some_and(|start| depth <= start) {
            region_depth = None;
        }
        if current >= line_no {
            break;
        }
    }
    region_depth.is_some()
}

fn violations() -> Vec<String> {
    let mut bad = Vec::new();
    for root in source_roots() {
        let mut stack = vec![root];
        let mut files = Vec::new();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if is_rs(&path) {
                    files.push(path);
                }
            }
        }
        for file in files {
            let test_module = is_test_module(&file);
            let Ok(source) = fs::read_to_string(&file) else {
                continue;
            };
            for (idx, line) in source.lines().enumerate() {
                let line_no = idx + 1;
                if !line.contains("run_complete(")
                    && !line.contains("run_cancelled(")
                    && !line.contains("run_failed(")
                {
                    continue;
                }
                // The definitions in the events module.
                if file.ends_with("crates/gait-state/src/proto/events.rs") {
                    continue;
                }
                // The one owner of the run-closing block.
                if file.ends_with("src/turn/run_machine.rs") {
                    continue;
                }
                // Test callers are allowed.
                if test_module || inside_cfg_test(&source, line_no) {
                    continue;
                }
                bad.push(format!(
                    "{}:{}: run-closing event constructor outside `close_run`: {}",
                    file.display(),
                    line_no,
                    line.trim()
                ));
            }
        }
    }
    bad.sort();
    bad
}

#[test]
fn run_closing_event_constructors_are_only_called_from_close_run() {
    let bad = violations();
    assert!(
        bad.is_empty(),
        "run-closing event constructors must only be called from `close_run` \
         (the events module's own definitions and `#[cfg(test)]` callers are allowed):\n{}",
        bad.join("\n")
    );
}
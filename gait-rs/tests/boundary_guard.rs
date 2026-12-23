//! Bulletproof boundary: sealed mechanism is named only inside gait-core (src/).
use std::fs;
use std::path::{Path, PathBuf};

fn scan(dir: &Path, needles: &[&str], out: &mut String) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd {
        let p = e.unwrap().path();
        if p.is_dir() {
            scan(&p, needles, out);
            continue;
        }
        if p.extension().is_none_or(|x| x != "rs") {
            continue;
        }
        for (i, line) in fs::read_to_string(&p).unwrap().lines().enumerate() {
            let code = line.split("//").next().unwrap_or("");
            for n in needles {
                if code.contains(n) {
                    out.push_str(&format!("{}:{}: {}\n", p.display(), i + 1, line.trim()));
                }
            }
        }
    }
}

#[test]
fn sealed_mechanism_is_not_named_by_consumers() {
    // CWD for a workspace-root integration test is the gait-core crate root (gait-rs/).
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let needles = [
        "turn::spine",
        "turn::brain",
        "turn::hand",
        "relay_brain_turn",
        "SignalSlot",
        "StopSlot",
        "ProfileInputs",
        "__brain",
    ];
    let mut leaks = String::new();
    for c in [
        "crates/gait-cli/src",
        "crates/gait-repl/src",
        "crates/gait-workflow/src",
    ] {
        scan(&root.join(c), &needles, &mut leaks);
    }
    assert!(
        leaks.trim().is_empty(),
        "sealed mechanism leaked into a consumer crate:\n{leaks}"
    );
}

#[test]
fn one_off_frontends_cannot_bypass_typed_credential_resolution() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    for path in [
        "crates/gait-cli/src/cli/exec.rs",
        "crates/gait-repl/src/repl/driver.rs",
    ] {
        let source = fs::read_to_string(root.join(path)).unwrap();
        assert!(
            !source.contains("resolve_api_key("),
            "{path} must leave credential resolution to the shared spine"
        );
    }

    let embed = fs::read_to_string(root.join("src/embed.rs")).unwrap();
    assert!(
        !embed.contains("pub api_key: String"),
        "BrainLaunch must not expose a raw API-key channel"
    );
    let relay = fs::read_to_string(root.join("src/turn/spine/relay.rs")).unwrap();
    assert!(
        !relay.contains("_api_key: &str"),
        "relay must resolve typed credentials from the effective profile"
    );
}

/// A second checkout on a shared target directory reuses a compiled test binary,
/// so a path fixed at compile time points into the first checkout. The manifest
/// directory is read when the code runs.
#[test]
fn the_manifest_directory_is_never_fixed_at_compile_time() {
    fn hits(dir: &Path, needles: &[String], out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "target") {
                    hits(&path, needles, out);
                }
            } else if path.extension().is_some_and(|x| x == "rs") {
                let text = fs::read_to_string(&path).unwrap();
                let packed: String = text.split_whitespace().collect();
                if needles.iter().any(|n| packed.contains(n)) {
                    out.push(path);
                }
            }
        }
    }
    // Built here so that this file does not match itself.
    let needles = ['(', '[', '{'].map(|open| format!("env!{open}\"CARGO_MANIFEST_DIR\""));
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let mut found = Vec::new();
    hits(&root, &needles, &mut found);
    assert!(
        found.is_empty(),
        "read CARGO_MANIFEST_DIR with std::env::var: {found:?}"
    );
}

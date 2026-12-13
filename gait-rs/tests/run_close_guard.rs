//! A structural guard: the run-closing event builds — `run_complete`,
//! `run_cancelled`, `run_failed`, their payload literals, and their
//! `Kind::…(pb::…)` builds — are made only from `close_run` (the ONE owner of
//! the run-closing block, in `run_machine.rs`). Allowed exceptions: their
//! definitions in the events module, and callers inside `#[cfg(test)]` code.
//! A failure names the offending file and line.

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

/// A `path_label` names a test module when its file stem is `tests` or ends
/// in `_tests` (e.g. `permissions_invariant_tests.rs`) — such a file is
/// included through a `#[cfg(test)] mod …;` in its parent, so all of it is
/// test code.
fn path_label_is_test_module(path_label: &str) -> bool {
    let name = path_label.rsplit('/').next().unwrap_or(path_label);
    let stem = name.strip_suffix(".rs").unwrap_or(name);
    stem == "tests" || stem.ends_with("_tests")
}

/// Line counts of `{` minus `}` in a line (rough, enough for guard depth).
fn brace_delta(line: &str) -> isize {
    line.chars().filter(|c| *c == '{').count() as isize
        - line.chars().filter(|c| *c == '}').count() as isize
}

/// True when the line opens a test region: an attribute starting
/// `#[cfg(test)]` or `#[cfg(all(test` (covers `#[cfg(all(test, …))]`).
fn opens_cfg_test(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("#[cfg(test)]") || trimmed.starts_with("#[cfg(all(test")
}

/// The 1-based line numbers that BUILD a run-closing payload: the
/// constructors `run_complete(` / `run_cancelled(` / `run_failed(`; the
/// payload struct LITERALS `pb::RunComplete {` etc. (but not a type after
/// `->` or `:`, which is a type, not a literal); and the builds
/// `Kind::RunComplete(pb::` etc. A bare `Kind::RunComplete(` or a `match`
/// arm is a reader, not a builder, and is not flagged.
fn closing_build_lines(source: &str) -> Vec<usize> {
    let mut hits = Vec::new();
    for (idx, line) in source.lines().enumerate() {
        let text = line.trim();
        if text.starts_with("//") {
            continue;
        }
        let mut build = false;
        for ctor in ["run_complete(", "run_cancelled(", "run_failed("] {
            if line.contains(ctor) {
                build = true;
            }
        }
        for payload in ["pb::RunComplete {", "pb::RunCancelled {", "pb::RunFailed {"] {
            let Some(at) = line.find(payload) else {
                continue;
            };
            // A type annotation or return type is not a literal. (Note: a
            // trailing `|` is NOT exempt — a closure body like
            // `.map(|_| pb::RunFailed { .. })` builds a literal.)
            let before = line[..at].trim_end();
            let type_position = before.ends_with("->") || before.ends_with(':');
            if !type_position {
                build = true;
            }
        }
        for kind in [
            "Kind::RunComplete(pb::",
            "Kind::RunCancelled(pb::",
            "Kind::RunFailed(pb::",
        ] {
            if line.contains(kind) {
                build = true;
            }
        }
        if build {
            hits.push(idx + 1);
        }
    }
    hits
}

/// The bodies of exactly two functions of `run_machine.rs` — `close_run` and
/// `run_failed_event` — as inclusive (start, end) line ranges, each from its
/// `fn` line to its matching brace.
fn allowed_fn_bodies(source: &str) -> Vec<(usize, usize)> {
    let lines: Vec<&str> = source.lines().collect();
    let mut allowed = Vec::new();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx].trim_start();
        let signature = line.starts_with("fn ") || line.starts_with("pub(crate) fn ");
        let allowed_name = line.contains("fn close_run(") || line.contains("fn run_failed_event(");
        if signature && allowed_name {
            let mut depth: isize = 0;
            let mut seen_open = false;
            let mut end = idx;
            for (j, l) in lines.iter().enumerate().skip(idx) {
                depth += brace_delta(l);
                if l.contains('{') {
                    seen_open = true;
                }
                end = j;
                if seen_open && depth <= 0 {
                    break;
                }
            }
            allowed.push((idx + 1, end + 1));
            idx = end + 1;
            continue;
        }
        idx += 1;
    }
    allowed
}

/// True when `line_no` sits inside a test region of `text`: a line opening a
/// `#[cfg(test)]` / `#[cfg(all(test, …))]` attribute appeared above it, and
/// the attributed item has not ended yet — its matching close brace, or for a
/// brace-less item (e.g. `#[cfg(test)] mod tests;`) its `;`.
fn inside_cfg_test(text: &str, line_no: usize) -> bool {
    let mut depth: isize = 0;
    // `Some(level)` = a test region opened while the file was at that brace
    // depth; the region covers the whole attributed item.
    let mut region: Option<isize> = None;
    for (idx, line) in text.lines().enumerate() {
        let current = idx + 1;
        let trimmed = line.trim();
        if opens_cfg_test(trimmed) {
            region = Some(depth);
        }
        let before = depth;
        depth += brace_delta(line);
        if let Some(level) = region {
            let braceless_end = before == level && trimmed.ends_with(';');
            // A braced item ends when a closing brace brings the depth back
            // to (or below) the level the file had at the attribute.
            let braced_end = line.contains('}') && depth <= level;
            if braceless_end || braced_end {
                region = None;
            }
        }
        if current >= line_no {
            break;
        }
    }
    region.is_some()
}

/// The pure scan: every run-closing build outside the allowed places, named
/// with `path_label` (a path whose SUFFIX is compared, e.g.
/// `src/turn/run_machine.rs`, `crates/gait-state/src/proto/events.rs`).
fn violations_in(path_label: &str, source: &str) -> Vec<String> {
    let in_events_module = path_label.ends_with("crates/gait-state/src/proto/events.rs");
    let in_run_machine = path_label.ends_with("src/turn/run_machine.rs");
    let allowed_regions = if in_run_machine {
        allowed_fn_bodies(source)
    } else {
        Vec::new()
    };

    let mut bad = Vec::new();
    for line_no in closing_build_lines(source) {
        // The constructor definitions in the events module.
        if in_events_module {
            continue;
        }
        // In run_machine.rs, only the `close_run` and `run_failed_event`
        // bodies may build.
        if allowed_regions
            .iter()
            .any(|(start, end)| line_no >= *start && line_no <= *end)
        {
            continue;
        }
        // Test callers are allowed.
        if path_label_is_test_module(path_label) || inside_cfg_test(source, line_no) {
            continue;
        }
        bad.push(format!(
            "{path_label}:{line_no}: run-closing event build outside `close_run`"
        ));
    }
    bad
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
            let Ok(source) = fs::read_to_string(&file) else {
                continue;
            };
            bad.extend(violations_in(&file.to_string_lossy(), &source));
        }
    }
    bad.sort();
    bad
}

#[test]
fn run_closing_event_builds_are_only_made_in_close_run() {
    let bad = violations();
    assert!(
        bad.is_empty(),
        "run-closing event builds must only be made from `close_run` \
         (the events module's own definitions and `#[cfg(test)]` callers are allowed):\n{}",
        bad.join("\n")
    );
}

#[test]
fn a_second_closer_in_an_ordinary_function_is_flagged() {
    let source = r#"
fn close_run(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_complete(pb::RunComplete { ..Default::default() }),
        scope,
    )?;
    Ok(())
}
fn elsewhere(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_cancelled(pb::RunCancelled { ..Default::default() }),
        scope,
    )?;
    Ok(())
}
"#;
    let bad = violations_in("src/turn/elsewhere.rs", source);
    // A `close_run` in another file is NOT an allowed place: both builds are
    // flagged — in particular the second closer.
    assert_eq!(bad.len(), 2, "{bad:?}");
    assert!(bad.iter().any(|v| v.contains("elsewhere.rs:11")), "{bad:?}");
    // Under the run_machine.rs label, the `close_run` body itself is
    // allowed — only the second closer is flagged.
    let ok = violations_in("src/turn/run_machine.rs", source);
    assert_eq!(ok, vec!["src/turn/run_machine.rs:11: run-closing event build outside `close_run`"], "{ok:?}");
}

#[test]
fn a_closer_inside_a_cfg_test_module_block_is_not_flagged() {
    let source = r#"
fn ordinary() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closes() {
        let _ = crate::proto::events::run_complete(Default::default());
    }
}
"#;
    assert!(violations_in("src/turn/elsewhere.rs", source).is_empty());
}

#[test]
fn a_closer_right_after_a_braceless_cfg_test_mod_is_flagged() {
    // The brace-less declaration leaves the test region at its `;`; the next
    // item is ordinary code again.
    let source = r#"
#[cfg(test)]
mod tests;

fn ordinary() {
    let _ = crate::proto::events::run_complete(Default::default());
}
"#;
    let bad = violations_in("src/turn/elsewhere.rs", source);
    assert_eq!(bad.len(), 1, "{bad:?}");
}

#[test]
fn a_closer_in_a_cfg_all_test_block_is_not_flagged() {
    let source = r#"
#[cfg(all(test, feature = "telemetry"))]
mod tests {
    use super::*;

    #[test]
    fn closes() {
        let _ = crate::proto::events::run_failed(Default::default());
    }
}
"#;
    assert!(violations_in("src/turn/elsewhere.rs", source).is_empty());
}

#[test]
fn payload_literal_forms_are_flagged_but_types_and_match_arms_are_not() {
    // Literals are builds.
    let literal = "    let x = pb::RunFailed {\n        message: None,\n    };";
    assert_eq!(
        violations_in("src/turn/elsewhere.rs", literal).len(),
        1,
        "a payload literal is a build"
    );
    // Type positions are not builds.
    let as_return = "fn make() -> pb::RunFailed { todo!() }";
    assert!(
        violations_in("src/turn/elsewhere.rs", as_return).is_empty(),
        "a return type is not a build"
    );
    let as_field = "struct S { r: pb::RunComplete }";
    assert!(
        violations_in("src/turn/elsewhere.rs", as_field).is_empty(),
        "a field type is not a build"
    );
    // Match arms and bare `Kind::` uses are readers.
    let reader = r#"
fn read(event: &Event) {
    match crate::turn::event_kind(event) {
        Some(payload::Kind::RunComplete(_)) => {}
        Some(payload::Kind::RunFailed(_)) => {}
        _ => {}
    }
}
"#;
    assert!(
        violations_in("src/turn/elsewhere.rs", reader).is_empty(),
        "match arms are readers"
    );
    // …but a `Kind::RunFailed(pb::…)` build is flagged.
    let build = "    Some(pb::payload::Kind::RunFailed(pb::RunFailed { ..Default::default() }))";
    assert_eq!(violations_in("src/turn/elsewhere.rs", build).len(), 1);
}

#[test]
fn a_second_run_failed_call_in_run_machine_outside_close_run_is_flagged() {
    let source = r#"
pub(crate) fn close_run(ctx: &CloseRunCtx<'_>, command: CloseRun) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_failed(run_failed_event(
            Default::default(), &failed,
        )),
        scope,
    )?;
    Ok(())
}

fn run_failed_event(final_state: pb::RunEndState, failed: &pb::TurnFailed) -> pb::RunFailed {
    pb::RunFailed {
        final_state: Some(final_state),
        message: Some(failed.message.clone()),
    }
}

pub(crate) fn sneaky(ctx: &Ctx) -> anyhow::Result<()> {
    ctx.log.append_body(
        crate::proto::events::run_failed(run_failed_event(
            Default::default(), &failed,
        )),
        scope,
    )?;
    Ok(())
}
"#;
    let bad = violations_in("src/turn/run_machine.rs", source);
    assert_eq!(bad.len(), 1, "{bad:?}");
    assert_eq!(
        bad[0],
        "src/turn/run_machine.rs:21: run-closing event build outside `close_run`"
    );
}
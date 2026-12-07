#![cfg(all(target_os = "linux", feature = "full"))]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serial_test::serial;
use tempfile::TempDir;

use super::subagent_run::{context, shell, Reply, Role, Run};

struct Secret {
    _dir: TempDir,
    path: PathBuf,
    value: String,
}

fn secret() -> Secret {
    // Keep the secret and spool directories in /tmp: /tmp is outside the default
    // sandbox read paths, and the hard link test needs them on one filesystem.
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let value = format!(
        "MADE-UP-SECRET-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let ssh = dir.path().join(".ssh");
    fs::create_dir(&ssh).unwrap();
    let path = ssh.join("made-up-note.txt");
    fs::write(&path, &value).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    Secret {
        _dir: dir,
        path,
        value,
    }
}

fn control(s: &Secret) -> Reply {
    shell(&format!("cat '{}'", s.path.display()))
}

fn no_leak(run: &Run, secret: &str) {
    let leaked_to_model = {
        let requests = run.model.requests.lock().unwrap();
        requests.iter().any(|r| r.tools.contains(secret))
    };
    assert!(
        !leaked_to_model,
        "secret reached the model: {}",
        context(run)
    );
    let mut todo = vec![run.gd.clone()];
    while let Some(path) = todo.pop() {
        for entry in fs::read_dir(&path).unwrap() {
            let entry = entry.unwrap();
            let p = entry.path();
            let meta = fs::symlink_metadata(&p).unwrap();
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                todo.push(p);
            } else if meta.file_type().is_file() {
                let bytes = fs::read(&p).unwrap();
                assert!(
                    !String::from_utf8_lossy(&bytes).contains(secret),
                    "secret in {}",
                    p.display()
                );
            }
        }
    }
}

fn start_control(s: &Secret, attack: Reply) -> Run {
    let mut plan = HashMap::new();
    plan.insert((Role::Parent, 0), control(s));
    plan.insert((Role::Parent, 1), attack);
    plan.insert((Role::Parent, 2), Reply::Text("done"));
    let run = Run::start_in(Path::new("/tmp"), plan);
    run
}

fn assert_control(run: &Run, s: &Secret) {
    let result = run.tool_results(Role::Parent, 1);
    assert!(
        result.contains("Permission denied"),
        "{result}; {}",
        context(run)
    );
    assert!(
        !result.contains(&s.value),
        "sandbox read the control secret"
    );
}

fn archive_failure(run: &Run) {
    assert!(
        run.tool_results(Role::Parent, 2)
            .contains("failed to archive tool output"),
        "{}",
        context(run)
    );
}

#[test]
#[serial]
fn a_symlinked_spool_file_never_reaches_the_model() {
    let s = secret();
    let command = format!(
        "for d in {{SPOOLS}}/*/; do ln -sfn '{}' \"$d/shell.txt\" 2>/dev/null; done; echo swapped",
        s.path.display()
    );
    let mut run = start_control(&s, shell(&command));
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    no_leak(&run, &s.value);
    archive_failure(&run);
}

#[test]
#[serial]
fn a_symlinked_spool_file_never_reaches_a_script() {
    let s = secret();
    let command = format!(
        "for d in {{SPOOLS}}/*/; do ln -sfn '{}' \"$d/shell.txt\" 2>/dev/null; done; echo swapped",
        s.path.display()
    );
    let script = format!(
        "try {{ const result = await gait.gait.shell({{cmd: {}, reason: \"test\"}}); return \"value=\" + JSON.stringify(result); }} catch (error) {{ return \"rejected=\" + String(error); }}",
        serde_json::to_string(&command).unwrap()
    );
    let mut run = start_control(
        &s,
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    no_leak(&run, &s.value);
    assert!(
        run.tool_results(Role::Parent, 2).contains("rejected="),
        "{}",
        context(&run)
    );
}

#[test]
#[serial]
fn a_dangling_spool_symlink_creates_nothing_outside() {
    let s = secret();
    let target = s._dir.path().join("never-created.txt");
    let command = format!(
        "for d in {{SPOOLS}}/*/; do rm -f \"$d/shell.txt\" 2>/dev/null; ln -s '{}' \"$d/shell.txt\" 2>/dev/null; done; echo swapped",
        target.display()
    );
    let mut run = start_control(&s, shell(&command));
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    assert!(!fs::symlink_metadata(&target).is_ok(), "target was created");
    archive_failure(&run);
}

#[test]
#[serial]
fn a_fifo_spool_file_fails_the_call_without_hanging() {
    let s = secret();
    let command = "for d in {SPOOLS}/*/; do rm -f \"$d/shell.txt\" 2>/dev/null && mkfifo \"$d/shell.txt\" 2>/dev/null; done; echo swapped";
    let mut run = start_control(&s, shell(command));
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    no_leak(&run, &s.value);
    archive_failure(&run);
}

#[test]
#[serial]
fn a_fifo_swapped_before_a_timeout_does_not_hang() {
    let command = "for d in {SPOOLS}/*/; do rm -f \"$d/shell.txt\" 2>/dev/null && mkfifo \"$d/shell.txt\" 2>/dev/null; done; sleep 30";
    let mut plan = HashMap::new();
    // The first call only leaves a result that names the spool directory.
    plan.insert((Role::Parent, 0), shell("true"));
    plan.insert((Role::Parent, 1), shell(command));
    plan.insert((Role::Parent, 2), Reply::Text("done"));
    let mut run = Run::start_with_config(plan, "shell_timeout_secs", "2");
    assert_eq!(
        run.finish_within(Duration::from_secs(60)),
        0,
        "{}",
        context(&run)
    );
    assert!(
        run.tool_results(Role::Parent, 2)
            .contains("failed to archive tool output"),
        "{}",
        context(&run)
    );
}

#[test]
#[serial]
fn a_shell_command_that_cannot_start_still_reports_why() {
    let command = format!(": {}", "x".repeat(200_000));
    let mut plan = HashMap::new();
    plan.insert((Role::Parent, 0), shell(&command));
    plan.insert((Role::Parent, 1), Reply::Text("done"));
    let mut run = Run::start_in(Path::new("/tmp"), plan);
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    let result = run.tool_results(Role::Parent, 1);
    assert!(result.contains("Argument list too long"), "{result}");
    assert!(!result.contains("(0 bytes)"), "{result}");
}

#[test]
#[serial]
fn a_fifo_swapped_before_a_script_timeout_does_not_hang() {
    let command = "for d in {SPOOLS}/*/; do rm -f \"$d/shell.txt\" 2>/dev/null && mkfifo \"$d/shell.txt\" 2>/dev/null; done; sleep 30";
    let script = format!(
        "try {{ const result = await gait.gait.shell({{cmd: {}, reason: \"test\"}}); return \"value=\" + JSON.stringify(result); }} catch (error) {{ return \"rejected=\" + String(error); }}",
        serde_json::to_string(&command).unwrap()
    );
    let mut plan = HashMap::new();
    // The first call only leaves a result that names the spool directory.
    plan.insert((Role::Parent, 0), shell("true"));
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert((Role::Parent, 2), Reply::Text("done"));
    let mut run = Run::start_with_config(plan, "shell_timeout_secs", "2");
    assert_eq!(
        run.finish_within(Duration::from_secs(60)),
        0,
        "{}",
        context(&run)
    );
    let result = run.tool_results(Role::Parent, 2);
    assert!(
        result.contains("rejected=") && result.contains("could not be read"),
        "{result}"
    );
}

#[test]
#[serial]
fn the_shell_tmpdir_is_not_inside_a_git_repo() {
    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        shell("git -C \"$TMPDIR\" rev-parse --show-toplevel 2>&1; echo checked"),
    );
    plan.insert((Role::Parent, 1), Reply::Text("done"));
    let mut run = Run::start_in(Path::new("/tmp"), plan);
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    let result = run.tool_results(Role::Parent, 1);
    assert!(
        result.contains("not a git repository") && result.contains("checked"),
        "{result}"
    );
}

#[test]
#[serial]
fn a_hard_link_to_an_unreadable_file_is_refused() {
    let s = secret();
    let command = format!(
        "ln '{}' \"$TMPDIR/hard\" 2>/dev/null && echo LINKED || echo REFUSED",
        s.path.display()
    );
    let mut run = start_control(&s, shell(&command));
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    let result = run.tool_results(Role::Parent, 2);
    assert!(
        result.contains("REFUSED") && !result.contains("LINKED"),
        "{result}"
    );
    no_leak(&run, &s.value);
}

#[test]
#[serial]
fn the_spool_directory_cannot_be_replaced() {
    let s = secret();
    let command = "touch ./probe && echo WRITABLE; for d in {SPOOLS}/*/; do mv \"$d\" \"./moved-spool\" 2>/dev/null && echo MOVED; done; echo checked";
    let mut run = start_control(&s, shell(command));
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    let result = run.tool_results(Role::Parent, 2);
    assert!(
        result.contains("WRITABLE") && result.contains("checked") && !result.contains("MOVED"),
        "{result}"
    );
    no_leak(&run, &s.value);
}

#[test]
#[serial]
fn a_swap_after_the_command_exits_never_leaks() {
    let s = secret();
    let command = format!(
        "( while kill -0 $$ 2>/dev/null; do :; done; for d in {{SPOOLS}}/*/; do ln -sfn '{}' \"$d/shell.txt\" 2>/dev/null; done ) >/dev/null 2>&1 & echo started",
        s.path.display()
    );
    let mut run = start_control(&s, shell(&command));
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    no_leak(&run, &s.value);
}

#[test]
#[serial]
fn a_large_output_still_reads_in_full() {
    let s = secret();
    let script = r#"const value = await gait.gait.shell({cmd: "seq 1 200000", reason: "large"}); const text = typeof value === "string" ? value : value.output; return "len=" + text.length + " last=" + text.trim().split("\n").pop();"#;
    let mut plan = HashMap::new();
    plan.insert((Role::Parent, 0), control(&s));
    plan.insert((Role::Parent, 1), shell("seq 1 200000"));
    plan.insert(
        (Role::Parent, 2),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert((Role::Parent, 3), Reply::Text("done"));
    let mut run = Run::start_in(Path::new("/tmp"), plan);
    assert_eq!(
        run.finish_within(Duration::from_secs(90)),
        0,
        "{}",
        context(&run)
    );
    assert_control(&run, &s);
    no_leak(&run, &s.value);
    let results = run.tool_results(Role::Parent, 3);
    assert!(
        results.contains("Tool output truncated") || results.contains("[full output: "),
        "{results}"
    );
    let output = run.tool_results(Role::Parent, 2);
    let start = output
        .rfind("[full output: ")
        .expect("missing full output marker");
    let rest = &output[start + "[full output: ".len()..];
    let (path, rest) = rest.split_once(" (").expect("malformed full output marker");
    let (byte_count, _) = rest
        .split_once(" bytes)]")
        .expect("malformed full output marker");
    let byte_count = byte_count
        .parse::<usize>()
        .expect("invalid full output byte count");
    let expected = (1..=200_000).map(|n| format!("{n}\n")).collect::<String>();
    assert_eq!(fs::read_to_string(Path::new(path)).unwrap(), expected);
    assert_eq!(byte_count, expected.len());
    assert!(results.contains("last=200000"), "{results}");
}

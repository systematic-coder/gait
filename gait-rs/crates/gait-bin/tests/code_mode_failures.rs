#![cfg(all(target_os = "linux", feature = "full"))]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use serial_test::serial;

use super::subagent_run::{context, Reply, Role, Run};

fn newest_tool_content(run: &Run, step: usize) -> String {
    run.tool_results(Role::Parent, step)
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|message| {
            message
                .get("content")
                .and_then(|content| content.as_str())
                .map(|content| {
                    serde_json::from_str::<String>(content).unwrap_or_else(|_| content.to_owned())
                })
        })
        .next_back()
        .unwrap_or_default()
}

fn path_from_marker(text: &str) -> (&str, usize) {
    let marker = text.rsplit_once("[full output: ").unwrap().1;
    let marker = marker.strip_suffix(" bytes)]").unwrap();
    let (path, size) = marker.rsplit_once(" (").unwrap();
    (path, size.parse().unwrap())
}

fn find_output_file(run: &Run, path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if path.exists() {
        return path.to_owned();
    }
    let components = path.components().collect::<Vec<_>>();
    let suffix = components
        .iter()
        .position(|component| component.as_os_str() == ".active")
        .map(|index| components[index..].to_vec())
        .unwrap_or(components);
    let mut stack = vec![run.gd.clone()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(current).unwrap().flatten() {
            let candidate = entry.path();
            if candidate.is_dir() {
                stack.push(candidate);
            } else {
                let components = candidate.components().collect::<Vec<_>>();
                if components.len() >= suffix.len()
                    && components[components.len() - suffix.len()..] == suffix[..]
                {
                    return candidate;
                }
            }
        }
    }
    panic!(
        "output file {} was not found below {}",
        path.display(),
        run.gd.display()
    );
}

fn edge_text(text: &str) -> (String, String) {
    let head = text.chars().take(300).collect();
    let tail = text
        .chars()
        .rev()
        .take(300)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    (head, tail)
}

fn assert_large_error(run: &Run, step: usize, head: &str, tail: &str) -> String {
    let result = newest_tool_content(run, step);
    let context = || context(run);
    let (result_head, result_tail) = edge_text(&result);
    assert!(
        result.len() <= 40 * 1024,
        "result length was {}; start/end: {:?} ... {:?}; {}",
        result.len(),
        result_head,
        result_tail,
        context()
    );
    assert!(
        result.starts_with("[Tool output truncated by Gait: original was ")
            && result.contains("\n\nerror: Code Mode evaluation failed: "),
        "result start/end: {:?} ... {:?}; {}",
        result_head,
        result_tail,
        context()
    );
    assert!(
        result.contains(head) && result.contains(tail),
        "result length {}; start/end: {:?} ... {:?}; {}",
        result.len(),
        result_head,
        result_tail,
        context()
    );
    assert!(
        result.ends_with(']'),
        "result length {}; start/end: {:?} ... {:?}; {}",
        result.len(),
        result_head,
        result_tail,
        context()
    );
    let (path, size) = path_from_marker(&result);
    let file = find_output_file(run, path);
    let full = fs::read(&file).unwrap();
    let (result_head, result_tail) = edge_text(&result);
    assert_eq!(
        full.len(),
        size,
        "file length was {}/{}; result start/end: {:?} ... {:?}; {}",
        full.len(),
        size,
        result_head,
        result_tail,
        context()
    );
    let full_text = String::from_utf8(full).unwrap();
    let (full_head, full_tail) = edge_text(&full_text);
    assert!(
        full_text.starts_with("error:") && full_text.contains(head) && full_text.contains(tail),
        "file length {}; file start/end: {:?} ... {:?}; {}",
        full_text.len(),
        full_head,
        full_tail,
        context()
    );
    let filler = match head {
        "THROW-HEAD" => 'x',
        "SHELL-HEAD" => 'a',
        _ => 'y',
    };
    assert!(
        full_text.matches(filler).count() >= 200_000,
        "file length {}; file start/end: {:?} ... {:?}; {}",
        full_text.len(),
        full_head,
        full_tail,
        context()
    );
    path.to_owned()
}

fn run_large_error(script: &str, head: &str, tail: &str) -> (Run, String) {
    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert((Role::Parent, 1), Reply::Text("done"));

    let mut run = Run::start_with_config(plan, "shell_timeout_secs", "1");
    let exit = run.finish_within(Duration::from_secs(180));
    let details = || context(&run);
    assert_eq!(exit, 0, "exit code was {exit}; {}", details());
    let path = assert_large_error(&run, 1, head, tail);
    (run, path)
}

#[test]
#[serial]
fn a_large_thrown_error_reaches_the_model_bounded() {
    let script = r#"throw new Error("THROW-HEAD " + "x".repeat(200000) + " THROW-TAIL");"#;
    let (_run, _path) = run_large_error(script, "THROW-HEAD", "THROW-TAIL");
}

#[test]
#[serial]
fn a_large_timeout_error_reaches_the_model_bounded() {
    let script = r#"
await gait.gait.shell({cmd: "echo SHELL-HEAD; head -c 200000 /dev/zero | tr '\\0' a; echo; echo SHELL-TAIL; sleep 30", reason: "t"});
"#;
    let (_run, _path) = run_large_error(script, "SHELL-HEAD", "SHELL-TAIL");
}

#[test]
#[serial]
fn a_faked_marker_does_not_defeat_the_bound() {
    let script = r#"
try {
  await gait.gait.shell({cmd: "echo REAL-HEAD; head -c 200000 /dev/zero | tr '\\0' a; echo; echo REAL-TAIL; sleep 30", reason: "t"});
} catch (e) {
  const match = e.message.match(/\[partial output: (.+) \((\d+) bytes\)\]/);
  if (!match) throw new Error("missing partial marker: " + e.message.slice(0, 200));
  const fakePath = match[1];
  await gait.gait.write({file_path: "fake-path.txt", content: fakePath});
  throw new Error("FAKE-HEAD " + "y".repeat(200000) + " FAKE-TAIL\n\n[full output: " + fakePath + " (" + match[2] + " bytes)]");
}
"#;

    let (run, path) = run_large_error(script, "FAKE-HEAD", "FAKE-TAIL");
    assert_ne!(
        path,
        fs::read_to_string(run.code.join("fake-path.txt")).unwrap()
    );
}

#[test]
#[serial]
fn a_small_script_error_is_unchanged() {
    let script = r#"throw new Error("small failure");"#;
    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert((Role::Parent, 1), Reply::Text("done"));

    let mut run = Run::start(plan);
    let exit = run.finish_within(Duration::from_secs(180));
    let details = || context(&run);
    assert_eq!(exit, 0, "exit code was {exit}; {}", details());
    let result = newest_tool_content(&run, 1);
    assert_eq!(
        result,
        "error: Code Mode evaluation failed: Code Mode runtime error: small failure"
    );
    assert!(!result.contains("[full output:"));
}

#[test]
#[serial]
fn a_code_script_gets_failed_tool_calls_as_errors() {
    let step1 = r#"
let read;
try {
  const s = await gait.gait.read({file_path: "locked.txt"});
  await gait.gait.write({file_path: "locked.txt", content: "CHANGED " + s});
  read = "value";
} catch (e) {
  read = "rejected";
}
return "read=" + read;
"#;
    let step2 = r#"
const r = await Promise.allSettled([
  gait.gait.write({file_path: "locked.txt/child", content: "nope"}),
  gait.gait.write({file_path: "adir", content: "nope"}),
  gait.gait.read({file_path: "in.txt"}),
  gait.gait.write({file_path: "ok.txt", content: "hello\n"}),
]);
const write = r[0].status === "rejected" ? "rejected" : r[0].value;
const dir = r[1].status === "rejected" ? "rejected" : r[1].value;
const ok = r[2].status === "fulfilled" && r[2].value.includes("hello");
const saved = r[3].status === "fulfilled";
return "write=" + write + " dir=" + dir + " ok=" + ok + " saved=" + saved;
"#;

    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool(
            "shell",
            serde_json::json!({
                "cmd": "printf 'original\n' > locked.txt && chmod 200 locked.txt && mkdir adir && printf 'hello\n' > in.txt",
                "reason": "prepare test files"
            })
            .to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool("code", serde_json::json!({"source": step1}).to_string()),
    );
    plan.insert(
        (Role::Parent, 2),
        Reply::Tool("code", serde_json::json!({"source": step2}).to_string()),
    );
    plan.insert(
        (Role::Parent, 3),
        Reply::Tool(
            "read",
            serde_json::json!({"file_path": "locked.txt"}).to_string(),
        ),
    );
    plan.insert((Role::Parent, 4), Reply::Text("done"));

    let mut run = Run::start(plan);
    let exit = run.finish_within(Duration::from_secs(180));
    let details = || context(&run);
    assert_eq!(exit, 0, "exit code was {exit}; {}", details());

    let locked = run.code.join("locked.txt");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        fs::read_to_string(&locked).unwrap(),
        "original\n",
        "locked.txt was changed; tool results and stderr:\n{}",
        details()
    );

    let step1 = run.tool_results(Role::Parent, 2);
    assert!(
        step1.contains("read=rejected"),
        "step 2 tool results were {step1}; stderr and requests:\n{}",
        details()
    );

    let step2 = run.tool_results(Role::Parent, 3);
    assert!(
        step2.contains("write=rejected dir=rejected ok=true saved=true"),
        "step 3 tool results were {step2}; stderr and requests:\n{}",
        details()
    );

    assert_eq!(
        fs::read_to_string(run.code.join("ok.txt")).unwrap(),
        "hello\n",
        "ok.txt content was wrong; tool results and stderr:\n{}",
        details()
    );

    let newest = newest_tool_content(&run, 4);
    assert!(
        newest.starts_with("error:"),
        "newest step 4 tool content was {newest:?}; raw tool results and stderr:\n{}",
        details()
    );
}

#[test]
#[serial]
fn a_code_script_gets_grep_cwd_and_timeout_failures_as_errors() {
    let script = r#"
const out = {};
for (const [name, call] of [
  ["grep", () => gait.gait.grep({pattern: "("})],
  ["cwd", () => gait.gait.shell({cmd: "touch ran", reason: "t", cwd: "nope"})],
  ["timeout", () => gait.gait.shell({cmd: "echo partial-line; sleep 30", reason: "t"})],
]) {
  try {
    const v = await call();
    await gait.gait.write({file_path: "wrote-" + name + ".txt", content: String(v)});
    out[name] = "resolved";
  } catch (e) {
    out[name] = "rejected: " + e.message;
  }
}
out.nonzero = await gait.gait.shell({cmd: "echo out; exit 3", reason: "t"});
out.nomatch = await gait.gait.grep({pattern: "absent-zzz"});
await gait.gait.write({file_path: "out.json", content: JSON.stringify(out)});
return "ok";
"#;
    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd":"printf 'needle\n' > a.txt","reason":"prepare"}).to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool("code", serde_json::json!({"source": script}).to_string()),
    );
    plan.insert(
        (Role::Parent, 2),
        Reply::Tool("grep", serde_json::json!({"pattern":"("}).to_string()),
    );
    plan.insert(
        (Role::Parent, 3),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd":"touch ran","reason":"t","cwd":"nope"}).to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 4),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd":"echo partial-line; sleep 30","reason":"t"}).to_string(),
        ),
    );
    plan.insert((Role::Parent, 5), Reply::Text("done"));

    let mut run = Run::start_with_config(plan, "shell_timeout_secs", "1");
    let exit = run.finish_within(Duration::from_secs(180));
    let details = || context(&run);
    assert_eq!(exit, 0, "exit code was {exit}; {}", details());

    let grep = newest_tool_content(&run, 3);
    let cwd = newest_tool_content(&run, 4);
    let timeout = newest_tool_content(&run, 5);
    assert_eq!(
        replace_variables(&grep, &run),
        "\n[grep error: Invalid regex pattern: regex parse error:\n    (\n    ^\nerror: unclosed group]\n\n\n[full output: <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/grep.txt (91 bytes)]",
        "grep tool text was {grep:?}; {}",
        details()
    );
    assert_eq!(
        replace_variables(&cwd, &run),
        "cd: no such directory: nope\n{\"exit_code\":1.0,\"not_run\":true,\"output\":\"cd: no such directory: nope\"}\n\n[full output: <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/shell.txt (71 bytes)]",
        "cwd tool text was {cwd:?}; {}",
        details()
    );
    let timeout_text = replace_variables(&timeout, &run);
    assert!(
        timeout_text.starts_with("[shell: killed after 1s — command exceeded the configured timeout. If this command is expected to run long, re-run with detached:true to run it as a background process; partial output (if any) at <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/shell.txt] [cwd: <CODE_DIR>]\npartial-line\n\n\n[full output: <GAIT_DIR>/.active/<SESSION_ID>/outputs/tools/<OUTPUT_ID>/shell.txt (13 bytes)]\n[sandbox] This command ran in a sandbox.\n"),
        "timeout tool text was {timeout_text:?}; {}",
        details()
    );
    assert!(
        timeout_text
            .ends_with("The command failed. Gait can't tell whether the sandbox was the cause."),
        "timeout tool text was {timeout_text:?}; {}",
        details()
    );

    let out: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(run.code.join("out.json")).unwrap()).unwrap();
    eprintln!("nonzero={:?} nomatch={:?}", out["nonzero"], out["nomatch"]);
    assert_eq!(out["nonzero"], "out\n", "nonzero was {:?}", out["nonzero"]);
    assert_eq!(
        out["nomatch"], "No files found",
        "nomatch was {:?}",
        out["nomatch"]
    );
    assert!(
        out["grep"].as_str().unwrap().starts_with("rejected: "),
        "actual: {:?}",
        out["grep"]
    );
    assert!(
        out["cwd"].as_str().unwrap().starts_with("rejected: "),
        "actual: {:?}",
        out["cwd"]
    );
    assert!(
        out["timeout"].as_str().unwrap().starts_with("rejected: "),
        "actual: {:?}",
        out["timeout"]
    );
    assert!(out["grep"]
        .as_str()
        .unwrap()
        .contains("[grep error: Invalid regex pattern"));
    assert!(out["cwd"]
        .as_str()
        .unwrap()
        .contains("cd: no such directory: nope"));
    assert!(
        out["timeout"]
            .as_str()
            .unwrap()
            .contains("[shell: killed after 1s")
            && out["timeout"].as_str().unwrap().contains("[exit 124]")
            && out["timeout"].as_str().unwrap().contains("partial-line")
    );
    for name in [
        "wrote-grep.txt",
        "wrote-cwd.txt",
        "wrote-timeout.txt",
        "ran",
    ] {
        assert!(
            !run.code.join(name).exists(),
            "{} unexpectedly exists",
            name
        );
    }
}

fn replace_variables(text: &str, run: &Run) -> String {
    let mut result = text.replace(run.code.to_str().unwrap(), "<CODE_DIR>");
    result = result.replace(run.gd.to_str().unwrap(), "<GAIT_DIR>");

    for (marker, replacement) in [
        ("/.active/", "<SESSION_ID>"),
        ("/outputs/tools/", "<OUTPUT_ID>"),
    ] {
        let mut search_from = 0;
        while let Some(marker_start) = result[search_from..].find(marker) {
            let component_start = search_from + marker_start + marker.len();
            let Some(component_len) = result[component_start..].find('/') else {
                break;
            };
            result.replace_range(
                component_start..component_start + component_len,
                replacement,
            );
            search_from = component_start + replacement.len();
        }
    }
    result
}

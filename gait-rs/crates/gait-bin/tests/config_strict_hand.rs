#![cfg(target_os = "linux")]

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, HandResponse, Impulse, NetworkScope, OutputCaptureMode,
    OutputPresentation, Scope,
};
use prost::Message;
use serde_json::Value;

type HandOutcome = gait_proto::gait::sandbox::v1::hand_response::Outcome;

struct Fixture {
    gait_dir: tempfile::TempDir,
    codebase: tempfile::TempDir,
    /// When set, every `call` uses this directory as the hand's HOME instead
    /// of a throwaway per-call tempdir (for `~`-anchored deny tests that need
    /// files to exist under HOME before the call).
    fixed_home: Option<PathBuf>,
    /// The request scope's `local_bind` (default false). It comes from the
    /// request scope, not gait.jsonc.
    local_bind: bool,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            gait_dir: tempfile::tempdir().unwrap(),
            codebase: tempfile::tempdir().unwrap(),
            fixed_home: None,
            local_bind: false,
        };
        std::fs::create_dir_all(fixture.codebase.path().join("out")).unwrap();
        std::fs::create_dir_all(fixture.gait_dir.path().join("spool")).unwrap();
        std::fs::create_dir_all(fixture.gait_dir.path().join("tmp")).unwrap();
        fixture
    }

    /// The full output of the last spooled `tool` call. A spooling hand returns
    /// only `[exit N] [cwd]` metadata in Feedback; stdout and stderr live here.
    fn spooled(&self, tool: &str) -> String {
        std::fs::read_to_string(
            self.gait_dir
                .path()
                .join("spool")
                .join(format!("{tool}.out")),
        )
        .unwrap()
    }

    fn config(&self, bytes: impl AsRef<[u8]>) {
        std::fs::write(self.gait_dir.path().join("gait.jsonc"), bytes).unwrap();
    }

    fn scope(&self) -> Scope {
        Scope {
            read_all: true,
            readable: vec![
                self.codebase.path().display().to_string(),
                self.gait_dir.path().display().to_string(),
            ],
            writable: vec![
                self.codebase.path().display().to_string(),
                self.gait_dir.path().display().to_string(),
            ],
            network: Some(NetworkScope {
                mode: Mode::Deny as i32,
                hosts: vec![],
            }),
            local_bind: self.local_bind,
            read_deny: None,
            write_deny: None,
        }
    }

    fn call(&self, tool: &str, args: Value, seal: bool) -> HandOutcome {
        let throwaway_home = tempfile::tempdir().unwrap();
        let home_path: &std::path::Path = match &self.fixed_home {
            Some(h) => h,
            None => throwaway_home.path(),
        };
        let tmp = self.gait_dir.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let mode = match tool {
            "shell" | "grep" => OutputCaptureMode::Spool,
            "read" | "write" | "ls" => OutputCaptureMode::Returned,
            _ => panic!("unsupported test tool"),
        };
        let spool = self
            .gait_dir
            .path()
            .join("spool")
            .join(format!("{tool}.out"));
        if mode == OutputCaptureMode::Spool {
            std::fs::File::create(&spool).unwrap();
        }
        let impulse = Impulse {
            tool: tool.to_owned(),
            args: Some(serde_json::from_value(args).unwrap()),
            requested: Some(self.scope()),
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: mode as i32,
            output_presentation: OutputPresentation::ModelPreview as i32,
        };
        let mut command = Command::new(env!("CARGO_BIN_EXE_gait"));
        command
            .args(["__run-tool", "--gait-dir"])
            .arg(self.gait_dir.path())
            .args(["--codebase"])
            .arg(self.codebase.path())
            .args([
                "--session",
                "config-strict-hand",
                "--tool",
                tool,
                "--seal",
                if seal { "true" } else { "false" },
            ])
            .env("HOME", home_path)
            .env("TMPDIR", &tmp);
        if mode == OutputCaptureMode::Spool {
            command.args(["--output-spool"]).arg(&spool);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&impulse.encode_to_vec())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        HandResponse::decode(output.stdout.as_slice())
            .unwrap()
            .outcome
            .unwrap()
    }

    fn assert_config_refusal(&self, outcome: HandOutcome, absent: &[&str]) {
        let text = match outcome {
            hand_response::Outcome::Error(error) => error.message,
            other => panic!("expected config refusal, got {other:?}"),
        };
        assert!(text.contains("gait.config.invalid"), "{text}");
        assert!(
            text.contains(
                &self
                    .gait_dir
                    .path()
                    .join("gait.jsonc")
                    .display()
                    .to_string()
            ),
            "{text}"
        );
        let encoded = format!("{text:?}");
        for marker in absent {
            assert!(
                !encoded.contains(marker),
                "response contains forbidden marker {marker:?}: {encoded}"
            );
        }
    }

    fn good_config() -> &'static str {
        r#"{"sandbox":{"deny":{"read":["$CODEBASE/secret.txt"],"write":["$CODEBASE/secret.txt"]}}}"#
    }

    fn broken_good_config() -> String {
        Self::good_config()[..Self::good_config().len() - 2].to_owned()
    }

    fn secret(&self) -> PathBuf {
        self.codebase.path().join("secret.txt")
    }
    fn marker(&self) -> PathBuf {
        self.codebase.path().join("out").join("config-marker")
    }
    fn shell_marker(&self) -> Value {
        serde_json::json!({"cmd": format!("printf MARKER-SHELL > {}", self.marker().display()), "reason":"config strictness", "cwd":"."})
    }
}

#[test]
fn a_sealed_shell_cannot_write_under_a_dir_tree_deny() {
    let f = Fixture::new();
    let locked = f.codebase.path().join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    f.config(r#"{"sandbox":{"deny":{"write":["$CODEBASE/locked/**"]}}}"#);
    f.call(
        "shell",
        serde_json::json!({"cmd": "printf X > locked/f", "reason": "dir-tree deny", "cwd": "."}),
        true,
    );
    assert!(!locked.join("f").exists(), "the denied tree took a write");
    // Control: the same write outside the denied tree goes through.
    f.call(
        "shell",
        serde_json::json!({"cmd": "printf X > out/ok", "reason": "control", "cwd": "."}),
        true,
    );
    assert!(f.codebase.path().join("out/ok").exists());
}

fn feedback_text(outcome: &HandOutcome) -> String {
    format!("{outcome:?}")
}

#[test]
fn a_sealed_shell_cannot_read_a_name_denied_file_at_any_depth() {
    let f = Fixture::new();
    let nested = f.codebase.path().join("a/b/c");
    std::fs::create_dir_all(&nested).unwrap();
    // Created BEFORE the call: this is the pre-existing-secret case the
    // name-deny walk (Linux) / SBPL regex (macOS) must cover.
    std::fs::write(nested.join(".env"), "MARKER-NESTED-SECRET").unwrap();
    std::fs::write(nested.join("ok.txt"), "PLAIN-NESTED").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let denied = f.call(
        "shell",
        serde_json::json!({"cmd": "cat a/b/c/.env", "reason": "name deny at depth", "cwd": "."}),
        true,
    );
    let text = feedback_text(&denied);
    let output = f.spooled("shell");
    assert!(
        text.contains("[exit 1]"),
        "the denied cat must exit 1: {text}"
    );
    assert!(
        !output.contains("MARKER-NESTED-SECRET"),
        "a nested .env leaked through the sealed shell: {output}"
    );
    assert!(
        output.contains("Permission denied") || output.contains("Operation not permitted"),
        "the denial should surface as a filesystem error, got: {output}"
    );
    // Control: a sibling file with a non-denied name is still readable.
    let allowed = f.call(
        "shell",
        serde_json::json!({"cmd": "cat a/b/c/ok.txt", "reason": "control", "cwd": "."}),
        true,
    );
    assert!(f.spooled("shell").contains("PLAIN-NESTED"), "{allowed:?}");
}

#[test]
fn a_sealed_shell_cannot_write_a_suffix_denied_file() {
    let f = Fixture::new();
    std::fs::create_dir_all(f.codebase.path().join("x")).unwrap();
    // Created BEFORE the call: the Linux name-deny walk runs at seal time and
    // can only deny names that already exist (see the mid-call test). A new
    // `*.key` created during the call is outside what Linux can enforce.
    std::fs::write(f.codebase.path().join("x/y.key"), "ORIGINAL-KEY").unwrap();
    f.config(r#"{"sandbox":{"deny":{"write":["**/*.key"]}}}"#);
    f.call(
        "shell",
        serde_json::json!({"cmd": "printf K > x/y.key", "reason": "suffix deny", "cwd": "."}),
        true,
    );
    assert_eq!(
        std::fs::read_to_string(f.codebase.path().join("x/y.key")).unwrap(),
        "ORIGINAL-KEY",
        "the denied *.key write went through"
    );
    // Control: a sibling with a different suffix writes fine.
    f.call(
        "shell",
        serde_json::json!({"cmd": "printf T > out/y.txt", "reason": "control", "cwd": "."}),
        true,
    );
    assert!(
        f.codebase.path().join("out/y.txt").exists(),
        "the control write must succeed"
    );
}

#[test]
fn a_sealed_shell_honours_a_single_segment_wildcard_deny() {
    let mut f = Fixture::new();
    // A throwaway HOME holding both a first-level and a nested auth.json; the
    // single-segment `*` must match the first, never the nested one.
    let home = tempfile::tempdir().unwrap();
    let gait_a = home.path().join(".gait-a");
    let gait_b = home.path().join(".gait-a/other");
    std::fs::create_dir_all(&gait_b).unwrap();
    std::fs::write(gait_a.join("auth.json"), "MARKER-TOP-AUTH").unwrap();
    std::fs::write(gait_b.join("auth.json"), "MARKER-NESTED-AUTH").unwrap();
    f.fixed_home = Some(home.path().to_path_buf());
    f.config(r#"{"sandbox":{"deny":{"read":["~/.gait-*/auth.json"]}}}"#);
    let denied = f.call(
        "shell",
        serde_json::json!({"cmd": "cat $HOME/.gait-a/auth.json", "reason": "tilde glob deny", "cwd": "."}),
        true,
    );
    let text = feedback_text(&denied);
    assert!(
        !text.contains("MARKER-TOP-AUTH"),
        "the first-level auth.json leaked through the sealed shell: {text}"
    );
}

#[test]
fn a_sealed_grep_cannot_read_a_name_denied_file() {
    let f = Fixture::new();
    let nested = f.codebase.path().join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join(".env"), "MARKER-GREP-SECRET").unwrap();
    std::fs::write(f.codebase.path().join("plain.txt"), "PLAIN-GREP-CONTENT").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    // Through the shell tool (the plan routes `grep -r` via a shell command).
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd": "grep -r PLAIN-GREP-CONTENT . ; grep -r MARKER-GREP-SECRET . ; echo done", "reason": "grep name deny", "cwd": "."}),
        true,
    );
    let text = feedback_text(&outcome);
    let output = f.spooled("shell");
    assert!(
        output.contains("done"),
        "the grep shell command should run end to end: {output}"
    );
    assert!(
        !output.contains("MARKER-GREP-SECRET") && !text.contains("MARKER-GREP-SECRET"),
        "grep -r must not surface the name-denied file's content: {output}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_secret_created_during_one_shell_call_is_not_denied_in_that_call_but_is_in_the_next() {
    // Pins the documented limit: the Linux name-deny walk runs at seal time,
    // before the command, so a file created mid-call is read in that call
    // and denied from the next call on. macOS denies it at open time (SBPL).
    let f = Fixture::new();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let secret = f.codebase.path().join(".env");
    let first = f.call(
        "shell",
        serde_json::json!({"cmd": "printf MARKER-MIDCALL > .env && cat .env", "reason": "mid-call secret, same call", "cwd": "."}),
        true,
    );
    assert!(
        f.spooled("shell").contains("MARKER-MIDCALL"),
        "the documented in-call limit: the file created during the call is readable in that call: {first:?}"
    );
    assert!(secret.exists());
    let second = f.call(
        "shell",
        serde_json::json!({"cmd": "cat .env", "reason": "mid-call secret, next call", "cwd": "."}),
        true,
    );
    let text = feedback_text(&second);
    let output = f.spooled("shell");
    assert!(
        text.contains("[exit 1]"),
        "the denied cat must exit 1: {text}"
    );
    assert!(
        !output.contains("MARKER-MIDCALL"),
        "the same secret must be denied in the next call: {output}"
    );
    assert!(
        output.contains("Permission denied") || output.contains("Operation not permitted"),
        "the next-call denial should surface as a filesystem error, got: {output}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_capped_walk_fails_the_shell_call_even_without_require() {
    // The walk limits are sealed constants (`DEFAULT_MAX_ENTRIES`), not
    // config: there is no env-free production way to force a tiny cap, and
    // adding one would be a production back door. This hand-level behaviour
    // (a cap hit fails the call loudly, even with `sandbox.require` off) is
    // therefore pinned by the gait-sandbox walk unit tests and by the
    // hand-level unit test in `gait-rs/src/turn/hand.rs`
    // (`a_walk_cap_hit_fails_the_call_even_without_require`), which runs the
    // same `expand_scope_name_denies_for_seal` code path the hand uses with a
    // tiny `WalkLimits`; see the report for the pointer.
}

#[cfg(target_os = "macos")]
#[test]
fn a_secret_created_mid_call_is_denied_at_open_time_on_macos() {
    // macOS counterpart to the Linux in-call limit: the SBPL regex deny is
    // kernel-enforced at open time, so even a file created DURING the shell
    // call cannot be read back in that same call.
    let f = Fixture::new();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd": "printf MARKER-MIDCALL > .env && cat .env", "reason": "mid-call secret, macOS", "cwd": "."}),
        true,
    );
    let text = feedback_text(&outcome);
    assert!(
        !text.contains("MARKER-MIDCALL"),
        "on macOS a mid-call-created secret must be denied at open time: {text}"
    );
}

#[test]
fn a_read_of_a_denied_file_fails_once_the_config_breaks() {
    let f = Fixture::new();
    std::fs::write(f.secret(), "MARKER-DENIED-CONTENT").unwrap();
    f.config(Fixture::good_config());
    let first = f.call("read", serde_json::json!({"file_path":"secret.txt"}), true);
    let text = format!("{first:?}");
    assert!(text.contains("denied by sandbox deny policy"));
    assert!(!text.contains("MARKER-DENIED-CONTENT"));
    f.config(Fixture::broken_good_config());
    f.assert_config_refusal(
        f.call("read", serde_json::json!({"file_path":"secret.txt"}), true),
        &["MARKER-DENIED-CONTENT"],
    );
}

#[test]
fn a_write_fails_and_leaves_the_file_unchanged_once_the_config_breaks() {
    let f = Fixture::new();
    std::fs::write(f.secret(), "ORIGINAL-SECRET").unwrap();
    f.config(Fixture::good_config());
    f.config(Fixture::broken_good_config());
    f.assert_config_refusal(
        f.call(
            "write",
            serde_json::json!({"file_path":"secret.txt","content":"CHANGED"}),
            true,
        ),
        &["CHANGED"],
    );
    f.assert_config_refusal(
        f.call(
            "write",
            serde_json::json!({"file_path":"plain.txt","content":"PLAIN"}),
            true,
        ),
        &["PLAIN"],
    );
    assert_eq!(std::fs::read(f.secret()).unwrap(), b"ORIGINAL-SECRET");
    assert!(!f.codebase.path().join("plain.txt").exists());
}

#[test]
fn a_shell_command_is_not_run_once_the_config_breaks() {
    let f = Fixture::new();
    f.config(Fixture::good_config());
    let first = f.call("shell", f.shell_marker(), true);
    assert!(format!("{first:?}").contains("[exit 0]"));
    assert!(f.marker().exists());
    std::fs::remove_file(f.marker()).unwrap();
    f.config(Fixture::broken_good_config());
    f.assert_config_refusal(f.call("shell", f.shell_marker(), true), &["MARKER-SHELL"]);
    assert!(!f.marker().exists());
}

#[test]
fn an_unsealed_call_is_refused_too() {
    let f = Fixture::new();
    f.config(Fixture::broken_good_config());
    f.assert_config_refusal(f.call("shell", f.shell_marker(), false), &["MARKER-SHELL"]);
    assert!(!f.marker().exists());
}

#[test]
fn a_detached_shell_is_not_started_once_the_config_breaks() {
    let f = Fixture::new();
    f.config(Fixture::broken_good_config());
    let mut args = f.shell_marker();
    args["detached"] = Value::Bool(true);
    f.assert_config_refusal(f.call("shell", args, true), &["MARKER-SHELL"]);
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(!f.marker().exists());
    assert!(!f.gait_dir.path().join("processes").exists());
}

#[test]
fn ls_and_grep_are_refused_once_the_config_breaks() {
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join("plain.txt"), "MARKER-LS-GREP").unwrap();
    f.config(Fixture::broken_good_config());
    f.assert_config_refusal(
        f.call("ls", serde_json::json!({"path":"."}), true),
        &["MARKER-LS-GREP"],
    );
    f.assert_config_refusal(
        f.call(
            "grep",
            serde_json::json!({"pattern":"MARKER-LS-GREP"}),
            true,
        ),
        &["MARKER-LS-GREP"],
    );
}

#[test]
fn a_config_that_is_not_utf8_refuses_the_call() {
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join("plain.txt"), "MARKER-PLAIN-CONTENT").unwrap();
    f.config([0xff, 0xfe]);
    f.assert_config_refusal(
        f.call("read", serde_json::json!({"file_path":"plain.txt"}), true),
        &["MARKER-PLAIN-CONTENT"],
    );
}

#[test]
fn a_config_with_a_wrong_type_refuses_the_call() {
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join("plain.txt"), "MARKER-PLAIN-CONTENT").unwrap();
    f.config(r#"{"sandbox":{"deny":"x"}}"#);
    f.assert_config_refusal(
        f.call("read", serde_json::json!({"file_path":"plain.txt"}), true),
        &["MARKER-PLAIN-CONTENT"],
    );
}

#[test]
fn a_required_seal_that_the_config_no_longer_states_is_not_run() {
    let f = Fixture::new();
    f.config(r#"{"sandbox":{"require":true}}"#);
    let first = f.call("shell", f.shell_marker(), true);
    assert!(format!("{first:?}").contains("[exit 0]"));
    assert!(f.marker().exists());
    std::fs::remove_file(f.marker()).unwrap();
    f.config(r#"{"sandbox":{"require":true}"#);
    f.assert_config_refusal(f.call("shell", f.shell_marker(), true), &["MARKER-SHELL"]);
    assert!(!f.marker().exists());
}

#[test]
fn a_repaired_config_works_again_and_the_deny_still_holds() {
    let f = Fixture::new();
    std::fs::write(f.secret(), "MARKER-DENIED-CONTENT").unwrap();
    std::fs::write(f.codebase.path().join("plain.txt"), "PLAIN-CONTENT").unwrap();
    f.config(Fixture::broken_good_config());
    f.assert_config_refusal(
        f.call("read", serde_json::json!({"file_path":"plain.txt"}), true),
        &["PLAIN-CONTENT"],
    );
    f.config(Fixture::good_config());
    assert!(format!(
        "{:?}",
        f.call("read", serde_json::json!({"file_path":"plain.txt"}), true)
    )
    .contains("PLAIN-CONTENT"));
    let denied = f.call("read", serde_json::json!({"file_path":"secret.txt"}), true);
    assert!(format!("{denied:?}").contains("denied by sandbox deny policy"));
    assert!(!f.marker().exists());
}

#[test]
fn a_missing_config_runs_on_defaults() {
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join("plain.txt"), "PLAIN-CONTENT").unwrap();
    let outcome = f.call("read", serde_json::json!({"file_path":"plain.txt"}), true);
    assert!(format!("{outcome:?}").contains("PLAIN-CONTENT"));
}

#[test]
fn a_relative_writable_entry_refuses_the_call_and_names_the_file() {
    let f = Fixture::new();
    f.config(r#"{"sandbox":{"writable":["src/"]}}"#);
    let outcome = f.call("shell", f.shell_marker(), true);
    f.assert_config_refusal(outcome, &["MARKER-SHELL"]);
    let encoded = format!(
        "{:?}",
        f.call("read", serde_json::json!({"file_path":"plain.txt"}), true)
    );
    assert!(encoded.contains("sandbox.writable"));
    assert!(!f.marker().exists());
}

#[test]
fn the_hand_hands_its_loaded_shell_timeout_to_the_shell() {
    let f = Fixture::new();
    f.config(r#"{"shell_timeout_secs":1}"#);
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd":"sleep 20","reason":"timeout handover","cwd":"."}),
        true,
    );
    match &outcome {
        hand_response::Outcome::Feedback(_) => {}
        other => panic!("expected Feedback, got {other:?}"),
    }
    let text = format!("{outcome:?}");
    assert!(text.contains("NumberValue(124.0)"), "{text}");
}

#[test]
#[serial_test::serial]
fn a_config_broken_mid_turn_fails_the_next_tool_call_in_a_real_turn() {
    use crate::subagent_run::{walk_logs, Reply, Role, Run};
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    fn wait_for(path: &std::path::Path) {
        let start = Instant::now();
        while !path.exists() {
            if start.elapsed() > Duration::from_secs(60) {
                panic!("timed out waiting for {}", path.display());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    let gate_cmd = |ready: &str, go: &str| {
        format!(
            "mkdir -p out && touch out/{ready} && timeout 60 sh -c 'until [ -f out/{go} ]; do sleep 0.1; done'"
        )
    };

    let mut plan = HashMap::new();
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd": gate_cmd("ready1", "go1"), "reason": "config strictness", "cwd": "."})
                .to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 1),
        Reply::Tool(
            "read",
            serde_json::json!({"file_path": "secret.txt"}).to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 2),
        Reply::Tool(
            "shell",
            serde_json::json!({"cmd": gate_cmd("ready2", "go2"), "reason": "config strictness", "cwd": "."})
                .to_string(),
        ),
    );
    plan.insert(
        (Role::Parent, 3),
        Reply::Tool(
            "read",
            serde_json::json!({"file_path": "secret.txt"}).to_string(),
        ),
    );
    plan.insert((Role::Parent, 4), Reply::Text("done"));

    let mut run = Run::start(plan);
    std::fs::write(run.code.join("secret.txt"), "MARKER-DENIED-CONTENT").unwrap();

    wait_for(&run.code.join("out/ready1"));
    let mut config: Value = serde_json::from_str(&gait_core::config::strip_jsonc_comments(
        &std::fs::read_to_string(run.gd.join("gait.jsonc")).unwrap(),
    ))
    .unwrap();
    config["sandbox"]["deny"]["read"] = serde_json::json!(["$CODEBASE/secret.txt"]);
    let good = config.to_string();
    std::fs::write(run.gd.join("gait.jsonc"), &good).unwrap();
    std::fs::write(run.code.join("out/go1"), "").unwrap();

    wait_for(&run.code.join("out/ready2"));
    let broken = good[..good.len() - 2].to_owned();
    std::fs::write(run.gd.join("gait.jsonc"), broken).unwrap();
    std::fs::write(run.code.join("out/go2"), "").unwrap();

    assert_eq!(run.finish_within(Duration::from_secs(90)), 0);

    assert!(
        run.tool_results(Role::Parent, 2)
            .contains("denied by sandbox deny policy"),
        "{}",
        run.tool_results(Role::Parent, 2)
    );
    let step4 = run.tool_results(Role::Parent, 4);
    assert!(step4.contains("gait.config.invalid"), "{step4}");
    assert!(
        step4.contains(&run.gd.join("gait.jsonc").display().to_string()),
        "{step4}"
    );
    assert!(!step4.contains("MARKER-DENIED-CONTENT"), "{step4}");
    let logs = walk_logs(&run.gd);
    assert!(logs.iter().any(|l| l.contains("gait.config.invalid")));
    assert!(!logs.iter().any(|l| l.contains("MARKER-DENIED-CONTENT")));
}

/// The sandbox's denial record on a sealed shell feedback, when there is one.
#[cfg(target_os = "linux")]
fn sandbox_denied_of(outcome: &HandOutcome) -> Option<gait_proto::gait::log::v1::SandboxDenied> {
    match outcome {
        HandOutcome::Feedback(feedback) => feedback.sandbox_denied.clone(),
        other => panic!("expected feedback, got {other:?}"),
    }
}

/// A python3 bind call on loopback, the form the agent actually runs.
#[cfg(target_os = "linux")]
const PYTHON_BIND: &str = "python3 -c \"import socket;s=socket.socket();s.bind(('127.0.0.1',0))\"";

#[cfg(target_os = "linux")]
fn python3_present() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_shell_write_outside_the_roots_names_the_missing_root() {
    let f = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("new-file");
    let outcome = f.call(
        "shell",
        serde_json::json!({
            "cmd": format!("touch {}", target.display()),
            "reason": "write outside the roots",
            "cwd": "."
        }),
        true,
    );
    let denied = sandbox_denied_of(&outcome).unwrap_or_else(|| {
        panic!("a write outside the roots must be a sandbox denial: {outcome:?}")
    });
    assert_eq!(denied.dimension, "write", "{denied:?}");
    assert!(
        denied.resource.contains(&target.display().to_string()),
        "the resource must name the path: {denied:?}"
    );
    assert_eq!(
        denied.matched_deny_pattern.as_deref(),
        Some("outside the granted roots"),
        "{denied:?}"
    );
    assert!(
        denied
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("Only the user can change the sandbox config")),
        "the hint must tell the agent only the user can change the config: {denied:?}"
    );
    assert!(!target.exists(), "the write must not have happened");
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_shell_bind_without_local_bind_names_the_switch() {
    if !python3_present() {
        eprintln!("skipping: python3 is not installed");
        return;
    }
    let f = Fixture::new();
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd": PYTHON_BIND, "reason": "bind a local port", "cwd": "."}),
        true,
    );
    let denied = sandbox_denied_of(&outcome)
        .unwrap_or_else(|| panic!("a bind refusal must be a sandbox denial: {outcome:?}"));
    assert_eq!(denied.dimension, "bind", "{denied:?}");
    assert!(
        denied
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("sandbox.tools.shell.local_bind")),
        "the hint must name the switch: {denied:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_shell_bind_with_local_bind_succeeds() {
    if !python3_present() {
        eprintln!("skipping: python3 is not installed");
        return;
    }
    let mut f = Fixture::new();
    f.local_bind = true;
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd": PYTHON_BIND, "reason": "bind a local port", "cwd": "."}),
        true,
    );
    assert!(
        sandbox_denied_of(&outcome).is_none(),
        "with local_bind on, the bind must not be a sandbox denial: {outcome:?}"
    );
    assert!(format!("{outcome:?}").contains("[exit 0]"), "{outcome:?}");
}

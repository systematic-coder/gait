#![cfg(unix)]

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
        // The spool and TMPDIR sit under the session's outputs dir: the only
        // writable place inside the gait dir for a sealed call.
        std::fs::create_dir_all(fixture.outputs().join("spool")).unwrap();
        std::fs::create_dir_all(fixture.outputs().join("tmp")).unwrap();
        fixture
    }

    fn outputs(&self) -> PathBuf {
        gait_state::session::live::outputs_dir(self.gait_dir.path(), "config-strict-hand")
    }

    /// The full output of the last spooled `tool` call. A spooling hand returns
    /// only `[exit N] [cwd]` metadata in Feedback; stdout and stderr live here.
    fn spooled(&self, tool: &str) -> String {
        std::fs::read_to_string(self.outputs().join("spool").join(format!("{tool}.out"))).unwrap()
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
        let tmp = self.outputs().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let mode = match tool {
            "shell" | "grep" => OutputCaptureMode::Spool,
            "read" | "write" | "ls" => OutputCaptureMode::Returned,
            _ => panic!("unsupported test tool"),
        };
        let spool = self.outputs().join("spool").join(format!("{tool}.out"));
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

#[test]
fn a_sealed_shell_writes_only_the_gait_dir_outputs_and_process_logs() {
    let f = Fixture::new();
    let gait = f.gait_dir.path().to_path_buf();
    let outputs = f.outputs();
    let processes = gait.join("processes").join("config-strict-hand");
    std::fs::create_dir_all(&processes).unwrap();
    // The gait dir is a writable root here, so only the write floor stops the
    // control files; the outputs and the session's process-log dir stay open.
    let cmd = format!(
        "printf X > '{g}/notes.txt'; printf X > '{g}/processes.jsonl'; printf X > '{o}/ok'; printf X > '{p}/log'; echo done",
        g = gait.display(),
        o = outputs.display(),
        p = processes.display(),
    );
    f.call(
        "shell",
        serde_json::json!({"cmd": cmd, "reason": "gait dir floor", "cwd": "."}),
        true,
    );
    assert!(
        f.spooled("shell").contains("done"),
        "{}",
        f.spooled("shell")
    );
    assert!(
        !gait.join("notes.txt").exists(),
        "a gait dir control file took a write"
    );
    assert!(
        !gait.join("processes.jsonl").exists(),
        "the process registry took a write"
    );
    assert!(
        outputs.join("ok").exists(),
        "the session outputs must stay writable"
    );
    assert!(
        processes.join("log").exists(),
        "the process-log dir must stay writable"
    );
}

fn feedback_text(outcome: &HandOutcome) -> String {
    format!("{outcome:?}")
}

#[cfg(target_os = "linux")]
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

#[cfg(target_os = "linux")]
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
    // A throwaway HOME holding a first-level and a nested auth.json plus a
    // control file the deny must not cover.
    let home = tempfile::tempdir().unwrap();
    let gait_a = home.path().join(".gait-a");
    let gait_b = home.path().join(".gait-a/other");
    std::fs::create_dir_all(&gait_b).unwrap();
    std::fs::write(gait_a.join("auth.json"), "MARKER-TOP-AUTH").unwrap();
    std::fs::write(gait_b.join("auth.json"), "MARKER-NESTED-AUTH").unwrap();
    std::fs::write(
        home.path().join(".gait-a/open.txt"),
        "MARKER-WILDCARD-CONTROL",
    )
    .unwrap();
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
    // The single-segment `*` never crosses a `/`: the nested auth.json stays
    // readable (a documented gap of the single-segment shape).
    let nested = f.call(
        "shell",
        serde_json::json!({"cmd": "cat $HOME/.gait-a/other/auth.json", "reason": "wildcard nested", "cwd": "."}),
        true,
    );
    let nested_text = feedback_text(&nested);
    assert!(
        !nested_text.contains("[exit 1]"),
        "the nested auth.json must NOT be denied (a single-segment `*` does not cross a `/`): {nested_text}"
    );
    assert!(
        f.spooled("shell").contains("MARKER-NESTED-AUTH"),
        "{nested_text}"
    );
    // Control: a file in the same denied directory tree whose NAME the deny
    // does not cover stays readable.
    let control = f.call(
        "shell",
        serde_json::json!({"cmd": "cat $HOME/.gait-a/open.txt", "reason": "wildcard control", "cwd": "."}),
        true,
    );
    let control_text = feedback_text(&control);
    assert!(
        !control_text.contains("[exit 1]"),
        "the uncovered control file must stay readable: {control_text}"
    );
    assert!(
        f.spooled("shell").contains("MARKER-WILDCARD-CONTROL"),
        "{control_text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_grep_cannot_read_a_name_denied_file() {
    let f = Fixture::new();
    let nested = f.codebase.path().join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join(".env"), "MARKER-GREP-SECRET").unwrap();
    std::fs::write(f.codebase.path().join("plain.txt"), "PLAIN-GREP-CONTENT").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    // Through the grep TOOL: the sealed grep walks the read side and carves
    // the name-denied file out of its scope before rg ever runs.
    let outcome = f.call(
        "grep",
        serde_json::json!({"pattern": "MARKER-GREP-SECRET|PLAIN-GREP-CONTENT", "path": "."}),
        true,
    );
    let text = feedback_text(&outcome);
    let output = f.spooled("grep");
    assert!(
        output.contains("PLAIN-GREP-CONTENT"),
        "grep must still find the plain, uncovered content: {text} / {output}"
    );
    assert!(
        !output.contains("MARKER-GREP-SECRET") && !text.contains("MARKER-GREP-SECRET"),
        "the grep tool must not surface the name-denied file's content: {output}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_shell_can_list_a_directory_that_holds_a_denied_file() {
    // A carved directory gets a list-only rule (ReadDir): `ls` of the root
    // shows the denied name among the entries, but its CONTENT stays denied
    // (cat fails), and the same holds for a denied directory.
    let f = Fixture::new();
    let locked = f.codebase.path().join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(f.codebase.path().join(".env"), "MARKER-LIST-SECRET").unwrap();
    std::fs::write(locked.join("inner"), "MARKER-INNER-SECRET").unwrap();
    std::fs::write(f.codebase.path().join("out/keep"), "PLAIN").unwrap();
    // Two denies: the `**/.env` name deny (a FILE beneath the root) and the
    // `locked` DIRECTORY, so both carve shapes are covered.
    f.config(
        r#"{"sandbox":{"deny":{"read":["**/.env", "$CODEBASE/locked"], "write":["**/.env"]}}}"#,
    );
    // `ls -a` at the root lists names including .env and the denied dir.
    let listing = f.call(
        "shell",
        serde_json::json!({"cmd": "ls -a .", "reason": "list carved root", "cwd": "."}),
        true,
    );
    assert!(format!("{listing:?}").contains("[exit 0]"), "{listing:?}");
    let output = f.spooled("shell");
    assert!(
        output.contains(".env") && output.contains("locked"),
        "ls must show the denied names: {output}"
    );
    // Reading the denied file's content is still refused.
    let denied = f.call(
        "shell",
        serde_json::json!({"cmd": "cat .env", "reason": "denied content", "cwd": "."}),
        true,
    );
    let text = feedback_text(&denied);
    assert!(
        text.contains("[exit 1]"),
        "cat of the denied file must fail: {text}"
    );
    assert!(
        !f.spooled("shell").contains("MARKER-LIST-SECRET"),
        "the denied file's content must not surface: {text}"
    );
    // Listing the denied DIRECTORY works (the carved root's ReadDir covers it
    // recursively); cat of a file inside it fails.
    let dir_list = f.call(
        "shell",
        serde_json::json!({"cmd": "ls locked", "reason": "list denied dir", "cwd": "."}),
        true,
    );
    assert!(format!("{dir_list:?}").contains("[exit 0]"), "{dir_list:?}");
    assert!(
        f.spooled("shell").contains("inner"),
        "ls of the denied dir must list its names: {}",
        f.spooled("shell")
    );
    let dir_read = f.call(
        "shell",
        serde_json::json!({"cmd": "cat locked/inner", "reason": "denied dir content", "cwd": "."}),
        true,
    );
    let text = feedback_text(&dir_read);
    assert!(
        text.contains("[exit 1]"),
        "cat inside the denied dir must fail: {text}"
    );
    assert!(
        !f.spooled("shell").contains("MARKER-INNER-SECRET"),
        "the denied dir file's content must not surface: {text}"
    );
    // Writing an existing uncovered sibling still works through its own file rule.
    let write_ok = f.call(
        "shell",
        serde_json::json!({"cmd": "printf X > out/keep", "reason": "sibling write", "cwd": "."}),
        true,
    );
    assert!(format!("{write_ok:?}").contains("[exit 0]"), "{write_ok:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_shell_cannot_create_a_file_in_a_directory_that_holds_a_denied_file() {
    // Pins the documented cost of the carve: the carved root gets a List-only
    // rule, so it holds NO Make right and a create there is refused. OBSERVED
    // on a Landlock kernel: `touch newfile` exits 1 with
    // "touch: cannot touch 'newfile': Permission denied" (EACCES from
    // Landlock, MAKE_REG not granted); rename, unlink and an editor's
    // temp-file save in that directory are refused the same way, while
    // writing an existing uncovered sibling works through its own file rule.
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join(".env"), "MARKER-SECRET").unwrap();
    std::fs::write(f.codebase.path().join("sibling.txt"), "PLAIN").unwrap();
    std::fs::create_dir_all(f.codebase.path().join("out")).unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"], "write":["**/.env"]}}}"#);
    // touch at the root fails.
    let touch = f.call(
        "shell",
        serde_json::json!({"cmd": "touch newfile", "reason": "create in carved root", "cwd": "."}),
        true,
    );
    let text = feedback_text(&touch);
    assert!(text.contains("[exit 1]"), "touch must fail: {text}");
    assert!(
        f.spooled("shell").contains("Permission denied")
            || f.spooled("shell").contains("Operation not permitted"),
        "touch should surface a filesystem error: {}",
        f.spooled("shell")
    );
    assert!(
        !f.codebase.path().join("newfile").exists(),
        "no file must have been created: {text}"
    );
    // A rename into the root fails too.
    std::fs::write(f.codebase.path().join("out/movable"), "X").unwrap();
    let mv = f.call(
        "shell",
        serde_json::json!({"cmd": "mv out/movable moved", "reason": "rename into carved root", "cwd": "."}),
        true,
    );
    assert!(
        feedback_text(&mv).contains("[exit 1]"),
        "the rename must fail: {}",
        feedback_text(&mv)
    );
    assert!(!f.codebase.path().join("moved").exists());
    // An unlink in the root fails.
    let rm = f.call(
        "shell",
        serde_json::json!({"cmd": "rm sibling.txt", "reason": "unlink in carved root", "cwd": "."}),
        true,
    );
    assert!(
        feedback_text(&rm).contains("[exit 1]"),
        "the unlink must fail: {}",
        feedback_text(&rm)
    );
    assert!(f.codebase.path().join("sibling.txt").exists());
    // An editor-style temp-file save (write temp, rename over target) fails:
    // OBSERVED exit 2 — the `> sibling.tmp` redirection itself is refused
    // (make-regular not granted), so the `mv` never even runs.
    let ed = f.call(
        "shell",
        serde_json::json!({"cmd": "printf NEW > sibling.tmp && mv sibling.tmp sibling.txt", "reason": "editor save in carved root", "cwd": "."}),
        true,
    );
    assert!(
        !feedback_text(&ed).contains("[exit 0]"),
        "the editor save must be refused: {}",
        feedback_text(&ed)
    );
    assert_eq!(
        std::fs::read(f.codebase.path().join("sibling.txt")).unwrap(),
        b"PLAIN",
        "the editor save must not have changed the sibling"
    );
    // Writing the existing uncovered sibling works.
    let ok = f.call(
        "shell",
        serde_json::json!({"cmd": "printf UPDATED > sibling.txt", "reason": "sibling write", "cwd": "."}),
        true,
    );
    assert!(
        feedback_text(&ok).contains("[exit 0]"),
        "the sibling write must succeed: {}",
        feedback_text(&ok)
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
fn a_hard_link_made_before_the_call_exposes_the_denied_inode_under_all_its_names() {
    // Pins the hard-link limit of the Linux name-deny walk. Landlock keys on
    // the inode: a hard link made before the seal is an ordinary file in the
    // granted tree, so the same inode is readable under every name, including
    // the denied one. The direct name is therefore NOT asserted denied here.
    // A documented limit, pinned so a future fix updates the docs consciously.
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join(".env"), "MARKER-HARDLINK-SECRET").unwrap();
    // The link is made OUTSIDE the sealed call; a link made inside the call is
    // refused (see a_hard_link_cannot_be_created_inside_a_sealed_call).
    std::fs::hard_link(
        f.codebase.path().join(".env"),
        f.codebase.path().join("copy"),
    )
    .unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    // The hard link made before the seal, under another name, reads back the
    // denied inode.
    let linked = f.call(
        "shell",
        serde_json::json!({"cmd": "cat copy", "reason": "hard-link gap, linked", "cwd": "."}),
        true,
    );
    let text = feedback_text(&linked);
    assert!(
        f.spooled("shell").contains("MARKER-HARDLINK-SECRET"),
        "the documented hard-link gap: a link under a different name reads the denied inode: {text}"
    );
    assert!(
        !text.contains("[exit 1]"),
        "the linked read must succeed: {text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_hard_link_cannot_be_created_inside_a_sealed_call() {
    // The sealed shell cannot make a hard link to a name-denied file: the
    // `ln` is refused and no link appears on disk.
    let f = Fixture::new();
    std::fs::write(f.codebase.path().join(".env"), "MARKER-HARDLINK-SECRET").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd": "ln .env copy2 && echo LINKED", "reason": "hard-link refusal", "cwd": "."}),
        true,
    );
    let text = feedback_text(&outcome);
    assert!(
        !f.codebase.path().join("copy2").exists(),
        "a sealed ln must not create a link to a name-denied file: {text}"
    );
    assert!(
        !f.spooled("shell").contains("LINKED"),
        "the sealed ln must not succeed: {text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_symlink_cannot_be_used_to_reach_a_name_denied_file() {
    // The name-deny walk never follows symlinks: a link whose TARGET name
    // would match the deny is not denied (and the walk does not descend into
    // linked directories). A link whose OWN name matches is denied by name.
    let f = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    let outside_real = outside.path().canonicalize().unwrap();
    std::fs::write(outside_real.join(".env"), "MARKER-LINKED-SECRET").unwrap();
    std::fs::create_dir_all(f.codebase.path().join("sub")).unwrap();
    // A directory symlink whose target contains a matching name: not followed.
    std::os::unix::fs::symlink(&outside_real, f.codebase.path().join("sub/link")).unwrap();
    // A link whose own name matches the deny: denied by name.
    std::os::unix::fs::symlink(
        outside_real.join(".env"),
        f.codebase.path().join("sub/.env"),
    )
    .unwrap();
    // An ordinary file whose own name matches: denied by name.
    std::fs::create_dir_all(f.codebase.path().join("plain")).unwrap();
    std::fs::write(f.codebase.path().join("plain/.env"), "MARKER-REAL-SECRET").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);

    // The plain matching file is denied.
    let direct = f.call(
        "shell",
        serde_json::json!({"cmd": "cat plain/.env", "reason": "walk symlink, direct", "cwd": "."}),
        true,
    );
    assert!(
        !f.spooled("shell").contains("MARKER-REAL-SECRET"),
        "a plain matching file must be denied: {direct:?}"
    );

    // The matching-named SYMLINK is denied by its own name...
    let named_link = f.call(
        "shell",
        serde_json::json!({"cmd": "cat sub/.env", "reason": "walk symlink, named link", "cwd": "."}),
        true,
    );
    let named_text = feedback_text(&named_link);
    assert!(
        !f.spooled("shell").contains("MARKER-LINKED-SECRET"),
        "a symlink named like the deny must be denied: {named_text}"
    );
    assert!(
        named_text.contains("[exit 1]"),
        "the named-link cat must exit 1: {named_text}"
    );

    // The walk never follows symlinks (no loop, no escape), and Landlock
    // resolves the real inode: the same target reached through the directory
    // link `sub/link/.env` must not print the secret either.
    let through_link = f.call(
        "shell",
        serde_json::json!({"cmd": "cat sub/link/.env", "reason": "walk symlink, through dir link", "cwd": "."}),
        true,
    );
    let link_text = feedback_text(&through_link);
    // Observed exit 1 here (the fixture's read_all grant does not reach the
    // link's target outside the codebase). Assert only that the secret is never
    // printed: a symlink must not be usable to reach a name-denied file.
    assert!(
        !f.spooled("shell").contains("MARKER-LINKED-SECRET"),
        "a symlink must not reach a name-denied file: {link_text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_denied_name_is_matched_case_sensitively_on_linux() {
    // On a case-sensitive filesystem the deny glob matches exactly the
    // configured case: `.env` is denied, `.ENV` is not (on a case-insensitive
    // filesystem both spellings are the same file, which the sandbox layer
    // handles via resolved-path matching; this test pins the sensitive case).
    let f = Fixture::new();
    // Probe: if this filesystem is case-insensitive, skip (macOS-style FS).
    let probe = f.codebase.path().join("probe");
    std::fs::write(&probe, b"").unwrap();
    if f.codebase.path().join("PROBE").exists() {
        return;
    }
    std::fs::write(f.codebase.path().join(".env"), "MARKER-CASE-SECRET").unwrap();
    std::fs::write(f.codebase.path().join(".ENV"), "MARKER-CASE-OPEN").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let denied = f.call(
        "shell",
        serde_json::json!({"cmd": "cat .env", "reason": "case sensitivity, denied case", "cwd": "."}),
        true,
    );
    let denied_text = feedback_text(&denied);
    assert!(
        denied_text.contains("[exit 1]"),
        "the exactly-matching name must be denied: {denied_text}"
    );
    assert!(
        !f.spooled("shell").contains("MARKER-CASE-SECRET"),
        "{denied_text}"
    );
    let allowed = f.call(
        "shell",
        serde_json::json!({"cmd": "cat .ENV", "reason": "case sensitivity, other case", "cwd": "."}),
        true,
    );
    let allowed_text = feedback_text(&allowed);
    assert!(
        !allowed_text.contains("[exit 1]"),
        "a different-case spelling must NOT be denied on a case-sensitive filesystem: {allowed_text}"
    );
    assert!(
        f.spooled("shell").contains("MARKER-CASE-OPEN"),
        "{allowed_text}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn a_write_of_a_denied_name_is_refused_on_macos() {
    // SBPL denies read AND write for a read deny: `printf > .env` is refused
    // at open time, even for a file that does not exist yet (kernel-level
    // enforcement, no seal-time walk needed).
    let f = Fixture::new();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let outcome = f.call(
        "shell",
        serde_json::json!({"cmd": "printf MARKER-MIDCALL > .env", "reason": "write of denied name, macOS", "cwd": "."}),
        true,
    );
    let text = feedback_text(&outcome);
    assert!(
        !text.contains("MARKER-MIDCALL"),
        "on macOS a write to a denied name must be refused at open time: {text}"
    );
    assert!(
        !f.codebase.path().join(".env").exists(),
        "the denied write must not have created the file"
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

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_shell_read_of_a_name_denied_file_names_the_pattern() {
    let f = Fixture::new();
    // The absolute path: a relative path in the output is not claimed.
    let secret = f.codebase.path().join(".env");
    std::fs::write(&secret, "MARKER-NAMED-SECRET").unwrap();
    f.config(r#"{"sandbox":{"deny":{"read":["**/.env"]}}}"#);
    let outcome = f.call(
        "shell",
        serde_json::json!({
            "cmd": format!("cat {}", secret.display()),
            "reason": "read a denied name",
            "cwd": "."
        }),
        true,
    );
    assert!(
        !f.spooled("shell").contains("MARKER-NAMED-SECRET"),
        "the secret must not be printed: {outcome:?}"
    );
    let denied = sandbox_denied_of(&outcome)
        .unwrap_or_else(|| panic!("a name-denied read must be a sandbox denial: {outcome:?}"));
    assert_eq!(denied.dimension, "read", "{denied:?}");
    assert_eq!(
        denied.matched_deny_pattern.as_deref(),
        Some("**/.env"),
        "{denied:?}"
    );
}

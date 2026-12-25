//! End-to-end test: a `Scope::Once` allow approves only the call it was asked
//! about. After one approval, a later identical call must pause again instead
//! of sailing through the gate on the strength of the once grant.
//!
//! Convention: spawned subprocesses like `subagent_run.rs` in this same
//! tests/ dir, but without its `Run` helper (it forces `--auto-approve`).
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use std::collections::HashMap;

use identity_keyfile::testkit::TempIdentityDir;

use super::subagent_run::{providers_config, FakeModel, Reply, Role};

fn base_cmd(exe: &str, identity: &TempIdentityDir, home: &Path, gd: &Path) -> Command {
    let mut c = Command::new(exe);
    c.env("HOME", home)
        .env("GAIT_IDENTITY_DIR", identity.path())
        .env_remove("GAIT_DIR")
        .env_remove("GAIT_HOME")
        .env_remove("GAIT_BRAIN_EXE")
        .args(["--gait-dir", gd.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

/// A full run on a scratch gait-dir/code pair. Nothing is auto-approved: the
/// permission pause happens against the real gate.
struct Fixture {
    _tmp: tempfile::TempDir,
    gd: std::path::PathBuf,
    code: std::path::PathBuf,
    home: std::path::PathBuf,
    identity: TempIdentityDir,
    model: FakeModel,
    stderr: std::path::PathBuf,
}

impl Fixture {
    fn new(plan: HashMap<(Role, usize), Reply>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let code = tmp.path().join("code");
        let gd = tmp.path().join("gd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&code).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&code)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init"
            ])
            .current_dir(&code)
            .status()
            .unwrap()
            .success());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let identity = TempIdentityDir::new(now, 3_600);
        let exe = env!("CARGO_BIN_EXE_gait");
        let mut init = base_cmd(exe, &identity, &home, &gd);
        init.stderr(Stdio::null());
        assert!(init.arg("init").status().unwrap().success());
        fs::write(
            gd.join("gait.jsonc"),
            providers_config(model_port_of(&plan, 0).unwrap_or(0)),
        )
        .ok();
        // A placeholder config is written before the model exists; rewrite it
        // once the fake model is listening.
        let model = FakeModel::start(plan);
        fs::write(gd.join("gait.jsonc"), providers_config(model.port)).unwrap();
        let mut add = base_cmd(exe, &identity, &home, &gd);
        add.stderr(Stdio::null());
        assert!(add
            .args([
                "inference",
                "add",
                "--id",
                "fake",
                "--model",
                "ollama/fake",
                "--compaction-threshold-tokens",
                "100000"
            ])
            .status()
            .unwrap()
            .success());
        let stderr = tmp.path().join("stderr");
        Self {
            _tmp: tmp,
            gd,
            code,
            home,
            identity,
            model,
            stderr,
        }
    }

    /// Start the session run (no `--auto-approve`): a permission pause stops
    /// the process with the request recorded.
    fn run(&self, prompt: &str) -> Child {
        let exe = env!("CARGO_BIN_EXE_gait");
        let mut c = base_cmd(exe, &self.identity, &self.home, &self.gd);
        c.args(["--inference", "fake", prompt])
            .current_dir(&self.code)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(fs::File::create(&self.stderr).unwrap()))
            .spawn()
            .unwrap()
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }
}

use std::process::Child;

fn model_port_of(_plan: &HashMap<(Role, usize), Reply>, _step: usize) -> Option<u16> {
    None // the real port is filled in by Fixture::new after FakeModel::start
}

/// Awaiting permission for the named command. Returns the session id.
fn awaiting_permission(fx: &Fixture, cmd: &str) -> String {
    let gd = &fx.gd;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let out = Command::new(env!("CARGO_BIN_EXE_gait"))
            .args(["--gait-dir", gd.to_str().unwrap(), "ps"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        if text.contains("awaiting-permission") {
            // `ps` renders JSON rows: {"items":[{"sessionId":..,"state":..}]}
            let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
            let id = value["items"]
                .as_array()
                .and_then(|rows| {
                    rows.iter()
                        .find(|r| r["state"] == "awaiting-permission")
                        .map(|r| r["sessionId"].as_str().unwrap().to_string())
                })
                .unwrap_or_else(|| panic!("permissions row not found in ps output:\n{text}"));
            return id;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no permission pause for {cmd}; ps:\n{text}\nrun stderr:\n{}",
            fx.stderr_text()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn allow_once_lets_through_only_the_call_asked_about() {
    // Model script: rm a → (pause, allow once) → rm b → (pause, allow once)
    // → rm b again → the second rm b must pause AGAIN.
    // A resumed session replays the whole transcript, including the original
    // prompt text, so the FakeModel keeps classifying its requests as
    // Role::Parent; steps 1..5 cover the resumed calls under any replay
    // offset. Every resumed step is the SAME `rm b` call — the second round's
    // `rm b` is identical to the one the first round's once approval covered,
    // and it must pause again.
    let mut plan: HashMap<(Role, usize), Reply> = HashMap::new();
    // The initial run carries PARENT-PROMPT (Role::Parent). A resumed session
    // replays the whole transcript, INCLUDING the original prompt text — so the
    // FakeModel still sees the PARENT-PROMPT marker and keeps classifying the
    // resumed requests as Role::Parent. Step number = tool-message count in the
    // request: the first resumed model call (after `rm a` ran) sees 1 tool
    // result → step 1, the second (after `rm b` ran too) sees 2 → step 2, and
    // the follow-up lands on step 3. (The exact count can shift by one with how
    // the resumed run replays the approved call, so the script covers steps
    // 0..4 on both roles.) Every resumed step is the SAME `rm b` call, which is
    // the point: the second round's `rm b` is identical to the one the first
    // round's once approval covered, and it must pause again.
    plan.insert(
        (Role::Parent, 0),
        Reply::Tool(
            "shell",
            r#"{"cmd":"rm a","reason":"cleanup a"}"#.to_string(),
        ),
    );
    for step in 0..=4usize {
        plan.insert(
            (Role::Parent, step + 1),
            Reply::Tool(
                "shell",
                r#"{"cmd":"rm b","reason":"cleanup b"}"#.to_string(),
            ),
        );
        plan.insert(
            (Role::Child, step),
            Reply::Tool(
                "shell",
                r#"{"cmd":"rm b","reason":"cleanup b"}"#.to_string(),
            ),
        );
    }

    let fx = Fixture::new(plan);
    fs::write(fx.code.join("a"), "x").unwrap();
    fs::write(fx.code.join("b"), "x").unwrap();

    // 1. First shell call: rm a → pause.
    let mut child = fx.run("PARENT-PROMPT");
    // The run pauses (and exits) when the gate holds `rm a`; do not kill it
    // before it gets there.
    let id = awaiting_permission(&fx, "rm a");
    let _ = child.wait();
    assert!(fx.code.join("a").exists(), "a still exists before approval");

    // 2. Allow once, then resume with NO new prompt.
    let out = Command::new(env!("CARGO_BIN_EXE_gait"))
        .args([
            "--gait-dir",
            fx.gd.to_str().unwrap(),
            "allow",
            "--id",
            &id,
            "--pattern",
            "shell:rm *",
            "--scope",
            "once",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "allow failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The resume runs `rm a` directly from the reply, then the model's next
    // call (`rm b`) pauses again.
    let mut child = base_cmd(env!("CARGO_BIN_EXE_gait"), &fx.identity, &fx.home, &fx.gd)
        .args(["-s", &id, "--inference", "fake"])
        .current_dir(&fx.code)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&fx.stderr).unwrap()))
        .spawn()
        .unwrap();
    let id2 = awaiting_permission(&fx, "rm b");
    let _ = child.wait();
    assert!(
        !fx.code.join("a").exists(),
        "a was removed by the approved call"
    );

    assert!(fx.code.join("b").exists(), "b still exists before approval");

    // 4. Allow once again and resume. `rm b` runs, the model calls `rm b`
    //    once more — identical — and THAT must pause again too.
    let out = Command::new(env!("CARGO_BIN_EXE_gait"))
        .args([
            "--gait-dir",
            fx.gd.to_str().unwrap(),
            "allow",
            "--id",
            &id2,
            "--pattern",
            "shell:rm *",
            "--scope",
            "once",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "allow failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut child = base_cmd(env!("CARGO_BIN_EXE_gait"), &fx.identity, &fx.home, &fx.gd)
        .args(["-s", &id2, "--inference", "fake"])
        .current_dir(&fx.code)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&fx.stderr).unwrap()))
        .spawn()
        .unwrap();
    // The identical follow-up call is awaiting permission a second time.
    let id3 = awaiting_permission(&fx, "rm b");
    let _ = child.wait();
    assert!(
        !fx.code.join("b").exists(),
        "b was removed by the approved call"
    );
    let _ = child.wait();
    let _ = id3;
}

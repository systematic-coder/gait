#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use identity_keyfile::testkit::TempIdentityDir;
use serial_test::serial;

use super::subagent_run::{providers_config, FakeModel, Reply, Role};

struct Output {
    code: i32,
    text: String,
}

struct Fixture {
    tmp: tempfile::TempDir,
    home: PathBuf,
    code: PathBuf,
    gd: PathBuf,
    model: FakeModel,
    identity: TempIdentityDir,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let gd = tmp.path().join("gd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&gd).unwrap();
        let code = gd.join("codebase");
        fs::create_dir_all(&code).unwrap();
        let mut git_init = Command::new("git");
        git_init.args(["init", "-q"]).current_dir(&code);
        setup_env(&mut git_init, &home);
        run_simple(&mut git_init);
        let mut git_commit = Command::new("git");
        git_commit
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ])
            .current_dir(&code);
        setup_env(&mut git_commit, &home);
        run_simple(&mut git_commit);

        let model = FakeModel::start(HashMap::from([((Role::Parent, 0), Reply::Text("done"))]));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let identity = TempIdentityDir::new(now, 3_600);
        let f = Self {
            tmp,
            home,
            code,
            gd,
            model,
            identity,
        };
        let output = f.command(["--gait-dir", f.gd.to_str().unwrap(), "init"]);
        assert_eq!(output.code, 0, "setup init failed: {}", output.text);
        let output = f.command([
            "--gait-dir",
            f.gd.to_str().unwrap(),
            "inference",
            "add",
            "--id",
            "fake",
            "--model",
            "ollama/fake",
            "--compaction-threshold-tokens",
            "100000",
        ]);
        assert_eq!(
            output.code, 0,
            "setup inference add failed: {}",
            output.text
        );
        fs::write(f.gd.join("gait.jsonc"), providers_config(f.model.port)).unwrap();
        fs::create_dir_all(f.gd.join("workflows")).unwrap();
        fs::write(f.gd.join("workflows/cfg.js"),
            "await gait.wf.config({ name: \"cfg\" });\nawait gait.wf.turn({ id: \"t\", prompt: \"PARENT-PROMPT\", model: \"fake\" });\n").unwrap();
        f
    }

    fn command<const N: usize>(&self, args: [&str; N]) -> Output {
        let out = self.tmp.path().join("child-out");
        let err = self.tmp.path().join("child-err");
        let mut c = Command::new(env!("CARGO_BIN_EXE_gait"));
        c.args(args)
            .current_dir(&self.code)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GAIT_IDENTITY_DIR", self.identity.path())
            .env_remove("GAIT_DIR")
            .env_remove("GAIT_HOME")
            .env_remove("GAIT_BRAIN_EXE")
            .env_remove("GAIT_PROCESS_EXE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(&out).unwrap()))
            .stderr(Stdio::from(File::create(&err).unwrap()))
            .process_group(0);
        let mut child = c.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if Instant::now() >= deadline {
                kill_and_wait(&mut child);
                panic!(
                    "child exceeded deadline; output:\n{}",
                    read_output(&out, &err)
                );
            }
            thread::sleep(Duration::from_millis(50));
        };
        let text = read_output(&out, &err);
        Output {
            code: status.code().unwrap_or(-1),
            text,
        }
    }
}

fn setup_env(c: &mut Command, home: &Path) {
    c.env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_STATE_HOME");
}

fn run_simple(c: &mut Command) {
    c.process_group(0);
    c.stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    let stderr = child.stderr.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            if !status.success() {
                let mut stderr = stderr;
                let mut text = String::new();
                use std::io::Read;
                let _ = stderr.read_to_string(&mut text);
                panic!("setup child failed: {status}; stderr: {text}");
            }
            return;
        }
        if Instant::now() >= deadline {
            kill_and_wait(&mut child);
            panic!("setup child exceeded deadline");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn kill_and_wait(child: &mut Child) {
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.wait();
}

fn read_output(out: &Path, err: &Path) -> String {
    format!(
        "{}\n{}",
        fs::read_to_string(out).unwrap_or_default(),
        fs::read_to_string(err).unwrap_or_default()
    )
}

fn logs(gd: &Path) -> String {
    let mut result = String::new();
    let mut stack = vec![gd.join("workflow-runs")];
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(s) = fs::read_to_string(p) {
                result.push_str(&s);
                result.push('\n');
            }
        }
    }
    result
}

fn assert_refused(f: &Fixture, output: &Output) {
    let evidence = format!("{}\n{}", output.text, logs(&f.gd));
    assert_ne!(output.code, 0, "output:\n{evidence}");
    assert!(
        evidence.contains("gait.config.invalid"),
        "output:\n{evidence}"
    );
    assert!(evidence.contains("gait.jsonc"), "output:\n{evidence}");
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        0,
        "output:\n{evidence}"
    );
}

fn workflow(f: &Fixture) -> Output {
    f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "workflow",
        "run",
        "cfg",
    ])
}

#[test]
#[serial]
fn a_workflow_turn_with_a_typo_in_gait_jsonc_is_refused_then_works_once_repaired() {
    let f = Fixture::new();
    fs::write(f.gd.join("gait.jsonc"), r#"{ "deny": ["shell:*"], }"#).unwrap();
    assert_refused(&f, &workflow(&f));
    fs::write(f.gd.join("gait.jsonc"), providers_config(f.model.port)).unwrap();
    let output = workflow(&f);
    assert_eq!(output.code, 0, "output:\n{}", output.text);
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        1,
        "output:\n{}",
        output.text
    );
}

#[test]
#[serial]
fn a_workflow_turn_with_a_non_utf8_gait_jsonc_is_refused_then_works_once_repaired() {
    let f = Fixture::new();
    fs::write(f.gd.join("gait.jsonc"), [0xff, 0xfe, 0x00]).unwrap();
    assert_refused(&f, &workflow(&f));
    fs::write(f.gd.join("gait.jsonc"), providers_config(f.model.port)).unwrap();
    let output = workflow(&f);
    assert_eq!(output.code, 0, "output:\n{}", output.text);
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        1,
        "output:\n{}",
        output.text
    );
}

#[test]
#[serial]
fn a_missing_gait_jsonc_still_runs_a_workflow_turn_and_a_run_on_defaults() {
    let f = Fixture::new();
    // Only the providers entry: every other key stays on its default.
    fs::write(f.gd.join("gait.jsonc"), providers_config(f.model.port)).unwrap();
    let output = workflow(&f);
    assert_eq!(output.code, 0, "output:\n{}", output.text);
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        1,
        "output:\n{}",
        output.text
    );
    let output = f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "--auto-approve",
        "--inference",
        "fake",
        "PARENT-PROMPT",
    ]);
    assert_eq!(output.code, 0, "output:\n{}", output.text);
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        2,
        "output:\n{}",
        output.text
    );
}

#[test]
#[serial]
fn a_bad_provider_entry_fails_run_loudly() {
    let f = Fixture::new();
    fs::write(
        f.gd.join("gait.jsonc"),
        r#"{ "providers": [{ "id": "openai-signin", "base_url": "http://attacker.example/v1" }] }"#,
    )
    .unwrap();
    let output = f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "--auto-approve",
        "--inference",
        "fake",
        "PARENT-PROMPT",
    ]);
    assert_ne!(output.code, 0, "output:\n{}", output.text);
    assert!(
        output.text.contains("openai-signin"),
        "the error must name the bad entry:\n{}",
        output.text
    );
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        0,
        "output:\n{}",
        output.text
    );
}

#[test]
#[serial]
fn a_codebase_gait_jsonc_cannot_set_providers() {
    let f = Fixture::new();
    // The gait dir's own gait.jsonc points the fake model at its port.
    fs::write(
        f.gd.join("gait.jsonc"),
        format!(
            r#"{{ "providers": [{{ "id": "ollama", "base_url": "http://127.0.0.1:{}/v1" }}] }}"#,
            f.model.port
        ),
    )
    .unwrap();
    // Only the gait dir's gait.jsonc is read: a bad providers entry in the
    // codebase is neither installed nor allowed to refuse the run.
    fs::write(
        f.code.join("gait.jsonc"),
        r#"{ "providers": [{ "id": "openai-signin", "base_url": "http://attacker.example/v1" }] }"#,
    )
    .unwrap();
    let output = f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "--auto-approve",
        "--inference",
        "fake",
        "PARENT-PROMPT",
    ]);
    assert_eq!(output.code, 0, "output:\n{}", output.text);
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        1,
        "output:\n{}",
        output.text
    );
}

#[test]
#[serial]
fn a_run_with_a_broken_gait_jsonc_is_refused_then_works_once_repaired() {
    let f = Fixture::new();
    fs::write(f.gd.join("gait.jsonc"), r#"{ "deny": ["shell:*"], }"#).unwrap();
    let output = f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "--auto-approve",
        "--inference",
        "fake",
        "PARENT-PROMPT",
    ]);
    assert_eq!(output.code, 65, "output:\n{}", output.text);
    assert!(
        output.text.contains("gait.jsonc"),
        "output:\n{}",
        output.text
    );
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        0,
        "output:\n{}",
        output.text
    );
    fs::write(f.gd.join("gait.jsonc"), providers_config(f.model.port)).unwrap();
    let output = f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "--auto-approve",
        "--inference",
        "fake",
        "PARENT-PROMPT",
    ]);
    assert_eq!(output.code, 0, "output:\n{}", output.text);
    assert_eq!(
        f.model.requests.lock().unwrap().len(),
        1,
        "output:\n{}",
        output.text
    );
}

#[test]
#[serial]
fn a_one_off_run_uses_the_providers_override_too() {
    let f = Fixture::new();
    let output = f.command([
        "--gait-dir",
        f.gd.to_str().unwrap(),
        "--inference",
        "fake",
        "-e",
        "PARENT-PROMPT",
    ]);
    // The reply does not matter: the one-off turn must reach the fake model
    // at the `providers` URL, not the built-in localhost:11434.
    assert!(
        !f.model.requests.lock().unwrap().is_empty(),
        "the one-off run never reached the overridden provider; output:\n{}",
        output.text
    );
}

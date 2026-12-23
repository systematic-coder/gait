//! `gait __run-tool --detached-log <path>`: the sealed hand answers on stdout
//! and then becomes the command, with both its streams on the log.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, HandResponse, Impulse, NetworkScope, OutputCaptureMode,
    OutputPresentation, Scope,
};
use prost::Message;

/// What a refused detached hand exits with, so a refusal never reads as a
/// command that succeeded.
const REFUSED: i32 = 126;

struct Fixture {
    gait_dir: tempfile::TempDir,
    codebase: tempfile::TempDir,
    home: tempfile::TempDir,
}

struct Ran {
    pid: u32,
    response: hand_response::Outcome,
    status: ExitStatus,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            gait_dir: tempfile::tempdir().unwrap(),
            codebase: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        };
        // The supervisor makes the process directory before it starts the hand.
        std::fs::create_dir_all(fixture.process_dir()).unwrap();
        fixture
    }

    fn process_dir(&self) -> PathBuf {
        self.gait_dir.path().join("supervise/sdetached/request")
    }

    fn log(&self) -> PathBuf {
        self.process_dir().join("output.log")
    }

    fn read_log(&self) -> String {
        std::fs::read_to_string(self.log()).unwrap()
    }

    /// Start the hand and hand it its Impulse; stdin is closed on return.
    fn start(&self, args: serde_json::Value, envs: &[(&str, &str)]) -> Child {
        let codebase = self.codebase.path().to_string_lossy().into_owned();
        let impulse = Impulse {
            tool: "shell".into(),
            args: Some(serde_json::from_value(args).unwrap()),
            requested: Some(Scope {
                read_all: true,
                readable: vec![codebase.clone()],
                writable: vec![codebase],
                network: Some(NetworkScope {
                    mode: Mode::Deny as i32,
                    hosts: vec![],
                }),
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: OutputCaptureMode::Spool as i32,
            output_presentation: OutputPresentation::Unspecified as i32,
        };
        let mut command = Command::new(env!("CARGO_BIN_EXE_gait"));
        command
            .args(["__run-tool", "--session", "sdetached", "--tool", "shell"])
            .arg("--gait-dir")
            .arg(self.gait_dir.path())
            .arg("--codebase")
            .arg(self.codebase.path())
            .arg("--detached-log")
            .arg(self.log())
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin")
            .envs(envs.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&impulse.encode_to_vec())
            .unwrap();
        child
    }

    fn run(&self, args: serde_json::Value, envs: &[(&str, &str)]) -> Ran {
        let child = self.start(args, envs);
        let pid = child.id();
        let out = child.wait_with_output().unwrap();
        let response = HandResponse::decode(out.stdout.as_slice())
            .ok()
            .and_then(|r| r.outcome)
            .unwrap_or_else(|| panic!("no HandResponse: {}", String::from_utf8_lossy(&out.stderr)));
        Ran {
            pid,
            response,
            status: out.status,
        }
    }
}

fn assert_started(response: &hand_response::Outcome) {
    match response {
        hand_response::Outcome::Feedback(feedback) => {
            assert!(
                !feedback.events.is_empty(),
                "the response carries the seal status"
            );
        }
        other => panic!("expected the hand to start the command, got {other:?}"),
    }
}

fn refusal(ran: &Ran) -> &str {
    assert_eq!(ran.status.code(), Some(REFUSED));
    match &ran.response {
        hand_response::Outcome::Error(error) => &error.message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn detached_hand_execs_the_command_and_logs_both_streams() {
    let f = Fixture::new();
    std::fs::create_dir(f.codebase.path().join("sub")).unwrap();
    let go = f.codebase.path().join("go");
    let mut child = f.start(
        serde_json::json!({
            "cmd": "echo to-stdout; echo to-stderr >&2; pwd; \
                    while [ ! -e ../go ]; do sleep 0.05; done; echo after; exit 7",
            "cwd": "sub",
            "detached": true,
        }),
        &[],
    );
    // The reply ends while the command is still waiting: the command holds no
    // end of the reply pipe.
    let mut reply = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut reply)
        .unwrap();
    assert_started(
        &HandResponse::decode(reply.as_slice())
            .unwrap()
            .outcome
            .unwrap(),
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the command still runs"
    );
    std::fs::write(&go, "").unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(7));

    let sub = f.codebase.path().join("sub").canonicalize().unwrap();
    assert_eq!(
        f.read_log(),
        format!("to-stdout\nto-stderr\n{}\nafter\n", sub.display())
    );
}

#[test]
fn its_pid_is_the_commands_pid() {
    let f = Fixture::new();
    let ran = f.run(serde_json::json!({ "cmd": "echo $$" }), &[]);
    assert_started(&ran.response);
    assert_eq!(f.read_log(), format!("{}\n", ran.pid));
}

#[test]
fn the_command_gets_telemetry_settings_as_configured() {
    let envs = [
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1"),
        ("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf"),
        ("OTEL_RESOURCE_ATTRIBUTES", "service.name=x"),
        ("OTEL_EXPORTER_OTLP_HEADERS", "key=secret"),
        ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "key=secret"),
    ];
    for on in [true, false] {
        let f = Fixture::new();
        std::fs::write(
            f.gait_dir.path().join("gait.jsonc"),
            format!(r#"{{"command_telemetry": {on}}}"#),
        )
        .unwrap();
        let ran = f.run(serde_json::json!({ "cmd": "env" }), &envs);
        assert_started(&ran.response);
        let log = f.read_log();
        for (key, value) in &envs[..3] {
            assert_eq!(
                log.contains(&format!("{key}={value}\n")),
                on,
                "{on} {key}: {log}"
            );
        }
        assert!(!log.contains("_HEADERS"), "{on}: {log}");
        assert!(log.contains("TERM=dumb\n"), "{log}");
        assert!(log.contains("NO_COLOR=1\n"), "{log}");
    }
}

#[test]
fn an_existing_log_or_a_link_is_refused() {
    let run_marker = |f: &Fixture| {
        let ran = f.run(serde_json::json!({ "cmd": "echo ran > marker" }), &[]);
        assert!(refusal(&ran).contains("log"), "{}", refusal(&ran));
        assert!(
            !f.codebase.path().join("marker").exists(),
            "a refused hand runs nothing"
        );
    };
    let untouched = |path: &Path| assert_eq!(std::fs::read_to_string(path).unwrap(), "old");

    let existing = Fixture::new();
    std::fs::write(existing.log(), "old").unwrap();
    run_marker(&existing);
    untouched(&existing.log());

    let linked = Fixture::new();
    let target = linked.codebase.path().join("target");
    std::fs::write(&target, "old").unwrap();
    std::os::unix::fs::symlink(&target, linked.log()).unwrap();
    run_marker(&linked);
    untouched(&target);

    let dangling = Fixture::new();
    let target = dangling.codebase.path().join("absent");
    std::os::unix::fs::symlink(&target, dangling.log()).unwrap();
    run_marker(&dangling);
    assert!(!target.exists());
}

#[test]
fn a_working_directory_that_is_not_there_starts_nothing() {
    let f = Fixture::new();
    let ran = f.run(
        serde_json::json!({ "cmd": "echo ran", "cwd": "nowhere" }),
        &[],
    );
    assert!(refusal(&ran).contains("no such directory"));
    assert!(!f.log().exists());
}

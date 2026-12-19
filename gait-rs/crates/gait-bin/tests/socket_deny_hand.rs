//! Integration test: the hand's connect deny (`sandbox.deny.connect`) and the
//! `sockets` whitelist grant that lifts it for one call. The hand is run
//! directly via `gait __run-tool` with `--unix-connect` true/false, standing
//! in for the spine's grant reading. The "docker" CLI is a python3 one-liner
//! that connects to a temp unix socket path — the real-world shape this grant
//! exists for.
//!
//! Needs Landlock ABI 9 (pathname-socket connect rules, kernel 6.11+) and
//! python3; skipped otherwise.

#![cfg(unix)]

use std::io::Write;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, HandResponse, Impulse, NetworkScope, OutputCaptureMode,
    OutputPresentation, Scope,
};
use prost::Message;

type HandOutcome = gait_proto::gait::sandbox::v1::hand_response::Outcome;

/// The kernel's Landlock ABI version, mirroring the sandbox crate's ABI probe
/// (`landlock_create_ruleset(NULL, 0, VERSION)`).
fn landlock_abi() -> i32 {
    // SAFETY: a pure query; null attr and zero size with the VERSION flag.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            1u32,
        )
    };
    if rc < 0 {
        0
    } else {
        rc as i32
    }
}

fn python3_present() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Skip (print + return from the caller) when the kernel cannot enforce
/// pathname-socket connect rules or python3 is missing.
macro_rules! skip_unless_supported {
    () => {
        if !python3_present() {
            eprintln!("skipping: python3 is not installed");
            return;
        }
        let abi = landlock_abi();
        if abi < 9 {
            eprintln!(
                "skipping: Landlock ABI {abi} < 9 (connect deny needs kernel 6.11+)"
            );
            return;
        }
    };
}

struct Fixture {
    gait_dir: tempfile::TempDir,
    codebase: tempfile::TempDir,
    /// The directory holding the sockets (and other bystander files).
    sockets_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            gait_dir: tempfile::tempdir().unwrap(),
            codebase: tempfile::tempdir().unwrap(),
            sockets_dir: tempfile::tempdir().unwrap().keep(),
        };
        std::fs::create_dir_all(fixture.outputs().join("spool")).unwrap();
        std::fs::create_dir_all(fixture.outputs().join("tmp")).unwrap();
        // The hand's process log lives here; Landlock grants rules only to
        // paths that exist when the seal is applied, so create it up front.
        std::fs::create_dir_all(
            fixture
                .gait_dir
                .path()
                .join("processes")
                .join("socket-deny-hand"),
        )
        .unwrap();
        fixture
    }

    fn outputs(&self) -> PathBuf {
        gait_state::session::live::outputs_dir(self.gait_dir.path(), "socket-deny-hand")
    }

    fn config(&self, bytes: impl AsRef<[u8]>) {
        std::fs::write(self.gait_dir.path().join("gait.jsonc"), bytes).unwrap();
    }

    fn socket(&self, name: &str) -> PathBuf {
        let path = self.sockets_dir.join(name);
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        // Keep the listener alive for the whole test by leaking it; the socket
        // must accept connects while the sealed hand runs.
        std::mem::forget(listener);
        path
    }

    /// A "docker" CLI: python3 one-liner that connects to `sock` and prints
    /// DOCKER-OK on success, exiting 1 with a socket error otherwise.
    fn docker_cmd(&self, sock: &Path) -> String {
        format!(
            "python3 -c \"import socket,sys;s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM);s.settimeout(5);s.connect('{sock}');print('DOCKER-OK')\"",
            sock = sock.display()
        )
    }

    /// Run one shell tool call in a hand, with `--seal` and `--unix-connect`
    /// as given. Returns the spooled command output plus the outcome.
    fn call(&self, cmd: &str, seal: bool, unix_connect: bool) -> (String, HandOutcome) {
        let tmp = self.outputs().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let spool = self.outputs().join("spool").join("shell.out");
        std::fs::File::create(&spool).unwrap();
        let impulse = Impulse {
            tool: "shell".into(),
            args: Some(
                serde_json::from_value(serde_json::json!({
                    "cmd": cmd, "reason": "socket reach", "cwd": "."
                }))
                .unwrap(),
            ),
            requested: Some(self.scope()),
            prefetch: None,
            shell_whitelist_patterns: vec![],
            output_capture_mode: OutputCaptureMode::Spool as i32,
            output_presentation: OutputPresentation::ModelPreview as i32,
        };
        let throwaway_home = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
            .args(["__run-tool", "--gait-dir"])
            .arg(self.gait_dir.path())
            .args(["--codebase"])
            .arg(self.codebase.path())
            .args([
                "--session",
                "socket-deny-hand",
                "--tool",
                "shell",
                "--seal",
                if seal { "true" } else { "false" },
                "--unix-connect",
                if unix_connect { "true" } else { "false" },
            ])
            .env("HOME", throwaway_home.path())
            .env("TMPDIR", &tmp)
            .args(["--output-spool"])
            .arg(&spool)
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
        let outcome = HandResponse::decode(output.stdout.as_slice())
            .unwrap()
            .outcome
            .unwrap();
        let stderr_text = String::from_utf8_lossy(&output.stderr).to_string();
        if !stderr_text.is_empty() {
            eprintln!("[hand stderr] {stderr_text}");
        }
        (std::fs::read_to_string(&spool).unwrap(), outcome)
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
            local_bind: false,
            read_deny: None,
            write_deny: None,
        }
    }
}

fn denied_of(outcome: &HandOutcome) -> Option<gait_proto::gait::log::v1::SandboxDenied> {
    match outcome {
        HandOutcome::Feedback(feedback) => feedback.sandbox_denied.clone(),
        other => panic!("expected feedback, got {other:?}"),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_sealed_hand_cannot_reach_a_denied_socket() {
    skip_unless_supported!();
    let f = Fixture::new();
    let sock = f.socket("agent.sock");
    f.config(&format!(
        r#"{{"sandbox":{{"deny":{{"connect":["{}"]}}}}}}"#,
        sock.display()
    ));
    let (spooled, outcome) = f.call(&f.docker_cmd(&sock), true, false);
    assert!(
        !spooled.contains("DOCKER-OK"),
        "the sealed hand must not reach the denied socket: {spooled}"
    );
    let denied = denied_of(&outcome)
        .unwrap_or_else(|| panic!("a denied connect must be a sandbox denial: {outcome:?}"));
    assert_eq!(denied.dimension, "connect", "{denied:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_hand_started_with_unix_connect_reaches_it() {
    skip_unless_supported!();
    let f = Fixture::new();
    let sock = f.socket("agent.sock");
    f.config(&format!(
        r#"{{"sandbox":{{"deny":{{"connect":["{}"]}}}}}}"#,
        sock.display()
    ));
    // The spine passes --unix-connect true when the whitelist matched
    // `sockets`; the hand drops its connect deny for this call only.
    let (spooled, outcome) = f.call(&f.docker_cmd(&sock), true, true);
    assert!(
        spooled.contains("DOCKER-OK"),
        "the sockets grant must reach the denied socket: {spooled} / {outcome:?}"
    );
    assert!(
        denied_of(&outcome).is_none(),
        "a granted connect must not be a sandbox denial: {outcome:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_hand_without_seal_reaches_it() {
    skip_unless_supported!();
    let f = Fixture::new();
    let sock = f.socket("agent.sock");
    f.config(&format!(
        r#"{{"sandbox":{{"deny":{{"connect":["{}"]}}}}}}"#,
        sock.display()
    ));
    // Stands in for the cargo-slot `unsandbox` path: seal=false means no
    // kernel seal, so the connect deny is not enforced at all.
    let (spooled, outcome) = f.call(&f.docker_cmd(&sock), false, false);
    assert!(
        spooled.contains("DOCKER-OK"),
        "an unsealed hand must reach the socket: {spooled} / {outcome:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn another_socket_in_another_directory_stays_reachable() {
    skip_unless_supported!();
    let f = Fixture::new();
    let sock = f.socket("agent.sock");
    let other_dir = tempfile::tempdir().unwrap();
    let other = other_dir.path().join("elsewhere.sock");
    let _ = std::fs::remove_file(&other);
    let listener = UnixListener::bind(&other).unwrap();
    std::mem::forget(listener);
    f.config(&format!(
        r#"{{"sandbox":{{"deny":{{"connect":["{}"]}}}}}}"#,
        sock.display()
    ));
    let (spooled, outcome) = f.call(&f.docker_cmd(&other), true, false);
    assert!(
        spooled.contains("DOCKER-OK"),
        "a socket outside every deny must stay connectable: {spooled} / {outcome:?}"
    );
    assert!(
        denied_of(&outcome).is_none(),
        "an allowed connect must not be a sandbox denial: {outcome:?}"
    );
    // And the denied one is still denied in the same hand session.
    let (spooled, outcome) = f.call(&f.docker_cmd(&sock), true, false);
    assert!(
        !spooled.contains("DOCKER-OK"),
        "the denied socket must stay denied: {spooled}"
    );
    assert!(denied_of(&outcome).is_some(), "{outcome:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_socket_beside_the_denied_one_stays_connectable() {
    skip_unless_supported!();
    let f = Fixture::new();
    let denied = f.socket("agent.sock");
    let sibling = f.socket("agent2.sock");
    f.config(&format!(
        r#"{{"sandbox":{{"deny":{{"connect":["{}"]}}}}}}"#,
        denied.display()
    ));
    let (spooled, outcome) = f.call(&f.docker_cmd(&sibling), true, false);
    assert!(
        spooled.contains("DOCKER-OK"),
        "the sibling socket in the same directory must stay connectable \
         (file rules must work on this kernel): {spooled} / {outcome:?}"
    );
    assert!(
        denied_of(&outcome).is_none(),
        "the sibling connect must not be a sandbox denial: {outcome:?}"
    );
}
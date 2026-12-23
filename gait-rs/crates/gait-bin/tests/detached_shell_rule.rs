//! A detached shell command gets the scope, grants and protection of a
//! foreground one, and outlives the turn that started it.
#![cfg(all(target_os = "linux", feature = "full"))]

use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use gait_state::proto::gait::log::v1::{payload, Event, ProcessStart};
use gait_state::session::processes;
use serde_json::{json, Value};
use serial_test::serial;

use super::subagent_run::{context, find_brain, shell, Reply, Role, Run};

const DEADLINE: Duration = Duration::from_secs(60);

/// A shell loop that waits for `go` in the working directory, and gives up
/// after a minute so a failed test leaves nothing behind.
const WAIT_FOR_GO: &str =
    "i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";

fn detached(name: &str, cmd: &str) -> Reply {
    Reply::Tool(
        "shell",
        json!({"cmd": cmd, "detached": true, "name": name, "reason": "integration test"})
            .to_string(),
    )
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn record(gd: &Path, name: &str) -> Option<(ProcessStart, Option<i32>)> {
    processes::state_of(gd)
        .unwrap()
        .into_iter()
        .find(|run| run.0.name == name)
        .map(|run| (run.0, run.2))
}

/// The log of the process `name`, once the command has exited.
fn finished_log(run: &Run, name: &str) -> String {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some((start, Some(_))) = record(&run.gd, name) {
            return fs::read_to_string(start.log_path).unwrap();
        }
        assert!(
            Instant::now() < deadline,
            "{name} did not finish; registry: {}; {}",
            fs::read_to_string(run.gd.join(processes::REGISTRY_FILE)).unwrap_or_default(),
            context(run)
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// Run `cmd` detached where the sandbox config allows network and only
/// `whitelist` gives it to the shell. Returns the command's output.
fn connect_attempt(cmd: &str, whitelist: Value) -> String {
    let base = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let plan = HashMap::from([
        ((Role::Parent, 0), detached("net", cmd)),
        ((Role::Parent, 1), Reply::Text("done")),
    ]);
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({"sandbox": {"network": "*", "shell_whitelist": whitelist}}),
        &|_, code| {
            fs::write(
                code.join("connect.py"),
                format!(
                    "import socket\ntry:\n    socket.create_connection((\"127.0.0.1\", {port}), 5)\n    print(\"CONNECTED\")\nexcept OSError:\n    print(\"REFUSED\")\n"
                ),
            )
            .unwrap();
        },
    );
    run.finish();
    finished_log(&run, "net")
}

fn network_grant() -> Value {
    json!([{"pattern": "python3 *", "grants": ["network"]}])
}

#[test]
#[serial]
fn a_detached_command_without_a_network_grant_cannot_connect() {
    assert_eq!(
        connect_attempt("python3 connect.py", json!([])),
        "REFUSED\n"
    );
}

#[test]
#[serial]
fn a_granted_single_command_detached_has_network() {
    assert_eq!(
        connect_attempt("python3 connect.py", network_grant()),
        "CONNECTED\n"
    );
}

#[test]
#[serial]
fn a_granted_command_with_a_pipe_detached_has_no_network() {
    assert_eq!(
        connect_attempt("python3 connect.py | cat", network_grant()),
        "REFUSED\n"
    );
}

fn notices(gd: &Path, session: &str) -> Vec<Event> {
    let path = gait_state::session::live::log_path(gd, session);
    gait_state::proto::wire::read_events(&path)
        .unwrap_or_default()
        .into_iter()
        .filter(|ev| {
            matches!(
                gait_state::proto::event_kind(ev),
                Some(payload::Kind::ProcessUpdate(_))
            )
        })
        .collect()
}

#[test]
#[serial]
fn a_parent_whose_brain_was_killed_is_woken_once_with_a_signed_notice() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        (
            (Role::Parent, 0),
            detached("build", &format!("{WAIT_FOR_GO}; echo finished")),
        ),
        ((Role::Parent, 1), Reply::Hold),
    ]);
    // A wake names no inference, so the config does.
    let mut run =
        Run::start_configured(plan, base.path(), json!({"inference": "fake"}), &|_, _| {});
    run.wait_held();
    let brain = find_brain(run.pid());
    // SAFETY: the brain of the run this test started.
    unsafe { libc::kill(brain, libc::SIGKILL) };
    // The first answers the dead brain, the second the wake.
    run.release();
    run.release();
    run.finish();
    fs::write(run.code.join("go"), "").unwrap();
    assert_eq!(finished_log(&run, "build"), "finished\n");

    let session = record(&run.gd, "build").unwrap().0.session;
    let wakes = || {
        run.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.step == 1)
            .count()
    };
    until("the notice", || !notices(&run.gd, &session).is_empty());
    until("the wake", || wakes() >= 2);
    thread::sleep(Duration::from_secs(3));
    assert_eq!(wakes(), 2, "one turn before the kill, one wake");
    let notices = notices(&run.gd, &session);
    assert_eq!(notices.len(), 1);
    let ctx = gait_identity::IdentityContext::new(run.identity.path()).unwrap();
    let verifier = gait_identity::DirectVerifier::from_context(&ctx).unwrap();
    assert_eq!(
        gait_identity::ProvenanceVerifier::verify_direct(&verifier, &notices[0], &session),
        Some(ctx.agent_id().clone())
    );
}

/// Try to append to every record of every detached process, and to make a new
/// entry beside them.
const PROBE: &str = "for d in ../gd/supervise/*/*; do \
    for f in \"$d\"/* \"../gd/supervise-locks/${d#../gd/supervise/}\" ../gd/processes.jsonl; do \
    (echo x >> \"$f\") 2>/dev/null && echo \"WROTE $f\"; done; done; \
    touch ../gd/supervise/new 2>/dev/null && echo WROTE-NEW; \
    ls ../gd/supervise/*/*/request.json | wc -l; echo probed";

#[test]
#[serial]
fn under_the_lane_config_a_command_cannot_write_any_process_record() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        ((Role::Parent, 0), detached("other", WAIT_FOR_GO)),
        ((Role::Parent, 1), detached("probe", PROBE)),
        ((Role::Parent, 2), shell(PROBE)),
        ((Role::Parent, 3), Reply::Text("done")),
    ]);
    // What a lane sets: writable roots holding the home and the gait dir, and
    // network for the shell.
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({"sandbox": {
            "writable": ["~/", base.path().to_str().unwrap()],
            "network": "*",
            "tools": {"shell": {"network": true}},
        }}),
        &|_, _| {},
    );
    run.finish();
    let log = finished_log(&run, "probe");
    let foreground = run.tool_results(Role::Parent, 3);
    fs::write(run.code.join("go"), "").unwrap();
    finished_log(&run, "other");

    assert!(log.ends_with("2\nprobed\n"), "{log}");
    assert!(!log.contains("WROTE"), "{log}");
    assert!(foreground.contains("probed"), "{}", context(&run));
    assert!(!foreground.contains("WROTE ../"), "{foreground}");
    assert!(!foreground.contains("WROTE-NEW"), "{foreground}");
}

/// Whoever can open a lock file can lock it, which needs no write access, and
/// so keep a lost run from ever being reconciled.
const LOCK_PROBE: &str = "for d in ../gd/supervise/*/*; do \
    for f in \"$d/lock\" \"../gd/supervise-locks/${d#../gd/supervise/}\"; do \
    [ -e \"$f\" ] || continue; echo found; (: < \"$f\") 2>/dev/null && echo \"OPENED $f\"; done; done; \
    echo my-marker; cat ../gd/supervise/*/*/output.log | grep -q my-marker && echo READ-LOG";

#[test]
#[serial]
fn a_sealed_command_cannot_open_a_lock_file_but_reads_its_log() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([
        ((Role::Parent, 0), detached("probe", LOCK_PROBE)),
        ((Role::Parent, 1), shell(LOCK_PROBE)),
        ((Role::Parent, 2), Reply::Text("done")),
    ]);
    // A lane's config, under which the whole gait dir is readable.
    let mut run = Run::start_configured(
        plan,
        base.path(),
        json!({"sandbox": {"writable": ["~/", base.path().to_str().unwrap()]}}),
        &|_, _| {},
    );
    run.finish();
    let log = finished_log(&run, "probe");
    let foreground = run.tool_results(Role::Parent, 2);

    for output in [&log, &foreground] {
        assert!(output.contains("found"), "{output}; {}", context(&run));
        assert!(!output.contains("OPENED ../"), "{output}");
        assert!(output.contains("READ-LOG"), "{output}");
    }
}

#[test]
#[serial]
fn a_run_reconciles_processes_left_by_a_lost_supervisor() {
    let base = tempfile::tempdir().unwrap();
    let plan = HashMap::from([((Role::Parent, 0), Reply::Text("done"))]);
    let mut run = Run::start_configured(plan, base.path(), json!({}), &|gd: &Path, _| {
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let pid = gone.id() as i32;
        gone.wait().unwrap();
        let dir: PathBuf = gd.join("supervise/gone-session/r1");
        processes::append_start(
            gd,
            &ProcessStart {
                name: "left".into(),
                pid,
                pgid: pid,
                started_at: 1,
                cmd: "true".into(),
                log_path: dir.join("output.log").to_string_lossy().into_owned(),
                session: "gone-session".into(),
                ..Default::default()
            },
        )
        .unwrap();
    });
    run.finish();
    let registry = fs::read_to_string(run.gd.join(processes::REGISTRY_FILE)).unwrap();
    assert!(registry.contains(r#""kind":"stop""#), "{registry}");
    assert!(registry.contains("no_parent"), "{registry}");
}

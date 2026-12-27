//! `gait __supervise`: one detached command from its request record to a
//! recorded exit, a notice to the parent session and a wake.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::net::TcpListener;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gait_core::launch::SuperviseLaunch;
use gait_proto::gait::sandbox::v1::{
    hand_response, network_scope::Mode, HandResponse, Impulse, NetworkScope, OutputCaptureMode,
    OutputPresentation, Scope,
};
use gait_state::proto::gait::log::v1::{payload, Event};
use gait_state::session::process_machine::ProcessLifecycleState as State;
use gait_state::session::processes;
use gait_state::session::supervise_dir::{
    supervise_dir, try_lock, SuperviseRequest, IMPULSE_FILE, LOCKS_DIR, LOG_FILE, REQUEST_FILE,
    RESPONSE_FILE,
};
use identity_keyfile::testkit::TempIdentityDir;
use prost::Message as _;

use crate::subagent_run::{providers_config, FakeModel, Reply, Role};

const PARENT: &str = "sparent";
const DEADLINE: Duration = Duration::from_secs(90);

/// A shell loop that waits for `go` in the working directory, and gives up
/// after a minute so a failed test leaves nothing behind.
const WAIT_FOR_GO: &str =
    "i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the group has a member.
    unsafe { libc::killpg(pgid, 0) == 0 }
}

fn kill_group(pgid: i32) {
    // SAFETY: a signal to a group this test started.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
}

struct Gait {
    tmp: tempfile::TempDir,
    gait_dir: PathBuf,
    code: PathBuf,
    identity: Option<TempIdentityDir>,
}

struct Request<'a> {
    name: &'a str,
    id: &'a str,
    cmd: &'a str,
    seal: bool,
    tmpdir: Option<PathBuf>,
    deny_paths: String,
}

impl<'a> Request<'a> {
    fn new(name: &'a str, id: &'a str, cmd: &'a str) -> Self {
        Self {
            name,
            id,
            cmd,
            seal: false,
            tmpdir: None,
            deny_paths: String::new(),
        }
    }
}

impl Gait {
    /// A gait dir whose path has a space and a colon, with no parent session.
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let gait_dir = tmp.path().join("g d:x");
        let code = tmp.path().join("code");
        for dir in [&gait_dir, &code, &tmp.path().join("home")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        Self {
            tmp,
            gait_dir,
            code,
            identity: None,
        }
    }

    /// The parent session as a bare directory: enough to be told, not to run.
    fn with_bare_parent() -> Self {
        let gait = Self::new();
        std::fs::create_dir_all(gait.parent_dir()).unwrap();
        gait
    }

    /// A signed gait whose parent session has run one turn against a fake model.
    fn with_parent() -> (Self, FakeModel) {
        let plan = HashMap::from([
            ((Role::Parent, 0), Reply::Text("ready")),
            ((Role::Parent, 1), Reply::Text("noted")),
        ]);
        Self::with_parent_planned(plan, |_| {})
    }

    /// [`Gait::with_parent`] with the model's replies; `before` runs before the
    /// parent's turn.
    fn with_parent_planned(
        plan: HashMap<(Role, usize), Reply>,
        before: impl FnOnce(&FakeModel),
    ) -> (Self, FakeModel) {
        let mut gait = Self::new();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        gait.identity = Some(TempIdentityDir::new(now, 3_600));
        assert!(Command::new("git")
            .args(["init", "-q"])
            .current_dir(&gait.code)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["commit", "--allow-empty", "-qm", "init"])
            .current_dir(&gait.code)
            .status()
            .unwrap()
            .success());
        let model = FakeModel::start(plan);
        before(&model);
        gait.ok(&["init"]);
        // A wake names no inference, so the config does.
        let mut config: serde_json::Value =
            serde_json::from_str(&providers_config(model.port)).unwrap();
        config["inference"] = "fake".into();
        std::fs::write(gait.gait_dir.join("gait.jsonc"), config.to_string()).unwrap();
        gait.ok(&[
            "inference",
            "add",
            "--id",
            "fake",
            "--model",
            "ollama/fake",
            "--compaction-threshold-tokens",
            "100000",
        ]);
        gait.ok(&["-s", PARENT, "PARENT-PROMPT"]);
        assert_eq!(model.requests.lock().unwrap().len(), 1);
        assert!(gait.parent_dir().is_dir());
        (gait, model)
    }

    fn command(&self) -> Command {
        self.command_of(Path::new(env!("CARGO_BIN_EXE_gait")))
    }

    fn command_of(&self, exe: &Path) -> Command {
        let mut command = Command::new(exe);
        command
            .env_clear()
            .env("HOME", self.tmp.path().join("home"))
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&self.code)
            .stdin(Stdio::null());
        if let Some(identity) = &self.identity {
            command.env("GAIT_IDENTITY_DIR", identity.path());
        }
        command
    }

    fn ok(&self, args: &[&str]) {
        let out = self
            .command()
            .arg("--gait-dir")
            .arg(&self.gait_dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `gait <args>` on this gait dir, returned once any wake it left has exited.
    fn cli(&self, args: &[&str]) -> Ran {
        let mut command = self.command();
        command.arg("--gait-dir").arg(&self.gait_dir).args(args);
        ran(command)
    }

    /// Every record of every process, to see that a read changed none.
    fn records(&self) -> (String, Vec<(PathBuf, Vec<u8>)>) {
        let mut files = Vec::new();
        let mut dirs = vec![self.gait_dir.join("supervise")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    files.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
        }
        files.sort();
        (self.registry(), files)
    }

    fn stops(&self) -> usize {
        self.registry().matches(r#""kind":"stop""#).count()
    }

    fn parent_dir(&self) -> PathBuf {
        gait_state::session::live::worktree_dir(&self.gait_dir, PARENT)
    }

    fn run_dir(&self, id: &str) -> PathBuf {
        supervise_dir(&self.gait_dir, PARENT, id)
    }

    fn log(&self, id: &str) -> String {
        std::fs::read_to_string(self.run_dir(id).join(LOG_FILE)).unwrap_or_default()
    }

    /// The records the spine writes before it starts a supervisor.
    fn write(&self, request: &Request) {
        let dir = self.run_dir(request.id);
        std::fs::create_dir_all(&dir).unwrap();
        let tmpdir = request.tmpdir.clone().unwrap_or_else(|| {
            let dir = self.tmp.path().join("session-tmp");
            std::fs::create_dir_all(&dir).unwrap();
            dir
        });
        let mut writable = vec![self.code.to_string_lossy().into_owned()];
        writable.push(tmpdir.to_string_lossy().into_owned());
        let impulse = Impulse {
            tool: "shell".into(),
            args: Some(
                serde_json::from_value(serde_json::json!({ "cmd": request.cmd, "detached": true }))
                    .unwrap(),
            ),
            requested: Some(Scope {
                read_all: true,
                readable: writable.clone(),
                writable,
                network: Some(NetworkScope {
                    mode: Mode::Deny as i32,
                    hosts: vec![],
                }),
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            prefetch: None,
            output_capture_mode: OutputCaptureMode::Spool as i32,
            output_presentation: OutputPresentation::Unspecified as i32,
        };
        std::fs::write(dir.join(IMPULSE_FILE), impulse.encode_to_vec()).unwrap();
        let record = SuperviseRequest {
            name: request.name.into(),
            cwd: self.code.clone(),
            cmd: request.cmd.into(),
            seal: request.seal,
            unix_connect: false,
            traceparent: None,
            tracestate: None,
            baggage: None,
            tmpdir,
            deny_paths: request.deny_paths.clone(),
        };
        std::fs::write(dir.join(REQUEST_FILE), serde_json::to_vec(&record).unwrap()).unwrap();
    }

    /// Start a supervisor and read its whole reply, which ends while the
    /// command may still be running.
    fn supervise(&self, request: &Request) -> Supervisor {
        self.write(request);
        self.launch(request.id)
    }

    fn launch(&self, id: &str) -> Supervisor {
        self.launch_from(self.command(), id)
    }

    /// [`Gait::launch`] with the program and surroundings `command` has.
    fn launch_from(&self, mut command: Command, id: &str) -> Supervisor {
        let argv = SuperviseLaunch {
            gait_dir: self.gait_dir.clone(),
            codebase: self.code.clone(),
            session: PARENT.into(),
            id: id.into(),
            allow_intree: false,
        }
        .to_process_argv();
        let mut child = command
            .args(argv)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut supervisor = Supervisor {
            child,
            reply: serde_json::Value::Null,
        };
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        supervisor.reply =
            serde_json::from_str(&line).unwrap_or_else(|e| panic!("reply {line:?}: {e}"));
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "", "the reply is one line");
        supervisor
    }

    fn registry(&self) -> String {
        std::fs::read_to_string(self.gait_dir.join(processes::REGISTRY_FILE)).unwrap_or_default()
    }

    fn run_of(&self, name: &str) -> (i32, State, Option<i32>) {
        let (record, state, exit) = processes::state_of(&self.gait_dir)
            .unwrap()
            .into_iter()
            .rev()
            .find(|run| run.0.name == name)
            .unwrap_or_else(|| panic!("no run {name}: {}", self.registry()));
        (record.pgid, state, exit)
    }

    fn notices(&self) -> Vec<Event> {
        let path = gait_state::session::live::log_path(&self.gait_dir, PARENT);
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

    fn response(&self, id: &str) -> hand_response::Outcome {
        let bytes = std::fs::read(self.run_dir(id).join(RESPONSE_FILE)).unwrap();
        HandResponse::decode(bytes.as_slice())
            .unwrap()
            .outcome
            .unwrap()
    }
}

/// A supervisor in its own process group, which the wake it spawns stays in.
/// Dropping it kills whatever is left.
struct Supervisor {
    child: Child,
    reply: serde_json::Value,
}

impl Supervisor {
    fn pid(&self) -> i32 {
        self.reply["pid"]
            .as_i64()
            .unwrap_or_else(|| panic!("not started: {}", self.reply)) as i32
    }

    fn error(&self) -> &str {
        self.reply["error"]
            .as_str()
            .unwrap_or_else(|| panic!("expected an error: {}", self.reply))
    }

    /// Wait for the supervisor, then for the wake it may have left behind.
    fn finish(&mut self) -> ExitStatus {
        let mut status = None;
        until("the supervisor to exit", || {
            status = self.child.try_wait().unwrap();
            status.is_some()
        });
        let group = self.child.id() as i32;
        until("the wake to exit", || !group_alive(group));
        status.unwrap()
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Some(pid) = self.reply["pid"].as_i64() {
            if group_alive(pid as i32) {
                kill_group(pid as i32);
            }
        }
        kill_group(self.child.id() as i32);
        let _ = self.child.wait();
    }
}

fn requests(model: &FakeModel) -> usize {
    model.requests.lock().unwrap().len()
}

fn closed(gait: &Gait, name: &str) -> Option<i32> {
    let (_, state, exit) = gait.run_of(name);
    assert!(matches!(state, State::Closed(_)), "{}", gait.registry());
    exit
}

#[test]
fn parent_is_woken_once_with_a_signed_notice() {
    let (gait, model) = Gait::with_parent();
    let cmd = format!("{WAIT_FOR_GO}; echo finished");
    let mut supervisor = gait.supervise(&Request::new("build", "r1", &cmd));
    let pid = supervisor.pid();
    let (pgid, state, _) = gait.run_of("build");
    assert_eq!(pgid, pid);
    assert!(matches!(state, State::Running(_)), "{state:?}");
    assert!(group_alive(pid), "the command runs after the reply");
    match gait.response("r1") {
        hand_response::Outcome::Feedback(feedback) => assert!(!feedback.events.is_empty()),
        other => panic!("{other:?}"),
    }

    std::fs::write(gait.code.join("go"), "").unwrap();
    assert!(supervisor.finish().success());

    assert_eq!(gait.log("r1"), "finished\n");
    assert_eq!(closed(&gait, "build"), Some(0));
    let notices = gait.notices();
    assert_eq!(notices.len(), 1);
    let ctx = gait_identity::IdentityContext::new(gait.identity.as_ref().unwrap().path()).unwrap();
    let verifier = gait_identity::DirectVerifier::from_context(&ctx).unwrap();
    assert_eq!(
        gait_identity::ProvenanceVerifier::verify_direct(&verifier, &notices[0], PARENT),
        Some(ctx.agent_id().clone())
    );
    assert_eq!(requests(&model), 2, "one wake turn");
}

#[test]
fn busy_parent_gets_one_notice() {
    let (gait, model) = Gait::with_parent();
    let turn = gait_state::session::lock::SessionLock::acquire(&gait.parent_dir()).unwrap();
    let mut supervisor = gait.supervise(&Request::new("build", "r1", "echo done"));
    until("the stop line", || {
        matches!(gait.run_of("build").1, State::Ended(_))
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(gait.notices().is_empty());
    assert!(!gait.registry().contains("notified"), "{}", gait.registry());
    assert!(supervisor.child.try_wait().unwrap().is_none(), "it retries");

    drop(turn);
    assert!(supervisor.finish().success());
    assert_eq!(closed(&gait, "build"), Some(0));
    assert_eq!(gait.notices().len(), 1);
    assert_eq!(requests(&model), 2);
}

#[test]
fn discarded_parent_closes_without_a_wake() {
    let (gait, model) = Gait::with_parent();
    let mut supervisor = gait.supervise(&Request::new("build", "r1", WAIT_FOR_GO));
    std::fs::remove_dir_all(gait.parent_dir()).unwrap();
    std::fs::write(gait.code.join("go"), "").unwrap();
    assert!(supervisor.finish().success());

    assert_eq!(closed(&gait, "build"), Some(0));
    assert!(gait.registry().contains("no_parent"), "{}", gait.registry());
    assert!(!gait.parent_dir().exists());
    assert_eq!(requests(&model), 1);
}

/// A workflow of one turn step, which the fake model answers as the child: a
/// detached command that waits for `go` and then prints `finished`, then the
/// step's own reply. `steps` follow the turn.
fn run_step_workflow(gait: &Gait, steps: &str) -> Ran {
    run_step_workflow_with(gait, steps, None)
}

/// [`run_step_workflow`], with `decoy` as the `GAIT_DIR` the run's process sees.
fn run_step_workflow_with(gait: &Gait, steps: &str, decoy: Option<&Path>) -> Ran {
    // The step's shell runs in the codebase, and so does its detached command.
    std::fs::create_dir_all(gait.gait_dir.join("codebase")).unwrap();
    std::fs::create_dir_all(gait.gait_dir.join("workflows")).unwrap();
    // `gait init` made the repo, on `master`; the workflow runs from `main`.
    for args in [
        &["symbolic-ref", "HEAD", "refs/heads/main"][..],
        &["commit", "--allow-empty", "-qm", "init"][..],
    ] {
        assert!(Command::new("git")
            .args(args)
            .current_dir(&gait.gait_dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .status()
            .unwrap()
            .success());
    }
    let script = format!(
        "await gait.wf.config({{ name: \"w\" }});\n\
         await gait.wf.turn({{ id: \"t\", prompt: \"STEP-TASK\", model: \"fake\", auto: true }});\n\
         {steps}"
    );
    std::fs::write(gait.gait_dir.join("workflows").join("w.js"), script).unwrap();
    let mut command = gait.command();
    command
        .arg("--gait-dir")
        .arg(&gait.gait_dir)
        .args(["workflow", "run", "w"]);
    if let Some(decoy) = decoy {
        command.env("GAIT_DIR", decoy);
    }
    ran(command)
}

/// The child's plan for [`run_step_workflow`]: the detached command, then text.
fn step_plan() -> HashMap<(Role, usize), Reply> {
    let args = serde_json::json!({
        "cmd": format!("{WAIT_FOR_GO}; echo finished"),
        "detached": true,
    });
    HashMap::from([
        ((Role::Parent, 0), Reply::Text("ready")),
        ((Role::Child, 0), Reply::Tool("shell", args.to_string())),
        ((Role::Child, 1), Reply::Text("step-done")),
    ])
}

/// A JS step that runs `script` in the shell.
fn shell_step(script: &str) -> String {
    format!(
        "await gait.wf.shell({{ id: \"s\", script: {} }});\n",
        serde_json::to_string(script).unwrap()
    )
}

/// No supervisor holds a lock, and no process runs from this gait dir: a wake is
/// only spawned, not waited for.
fn wakes_settled(gait: &Gait) {
    until("the supervisors and wakes to end", || {
        let idle = std::fs::read_dir(gait.gait_dir.join(LOCKS_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .all(|session| {
                std::fs::read_dir(session.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                    .all(|lock| matches!(try_lock(&lock.path()), Ok(Some(_))))
            });
        let needle = gait.gait_dir.display().to_string();
        let running = std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
            std::fs::read(entry.path().join("cmdline"))
                .is_ok_and(|cmd| String::from_utf8_lossy(&cmd).contains(&needle))
        });
        idle && !running
    });
}

#[test]
fn a_command_that_outlives_its_step_wakes_nobody() {
    let (gait, model) = Gait::with_parent_planned(step_plan(), |_| {});
    let registry = gait.gait_dir.join(processes::REGISTRY_FILE);
    let steps = shell_step(&format!(
        "touch \"$CODEBASE/go\"; i=0; until grep -q '\"kind\":\"notified\"' '{}' || [ $i -ge 600 ]; do sleep 0.1; i=$((i+1)); done",
        registry.display()
    ));
    let ran = run_step_workflow(&gait, &steps);
    assert_eq!(ran.code, Some(0), "{} {}", ran.stdout, ran.stderr);
    // The step's wait gives up after 60s: the command must really have ended.
    assert!(
        gait.registry().contains("\"kind\":\"notified\""),
        "the command's notice was never recorded"
    );
    wakes_settled(&gait);
    assert_eq!(requests(&model), 3, "one setup turn and the step's two");
}

#[test]
fn a_command_that_outlives_its_run_wakes_nobody() {
    let (gait, model) = Gait::with_parent_planned(step_plan(), |_| {});
    let ran = run_step_workflow(&gait, "");
    assert_eq!(ran.code, Some(0), "{} {}", ran.stdout, ran.stderr);
    std::fs::write(gait.gait_dir.join("codebase").join("go"), "").unwrap();
    until("the command's notice", || {
        gait.registry().contains("\"kind\":\"notified\"")
    });
    wakes_settled(&gait);
    assert_eq!(requests(&model), 3, "one setup turn and the step's two");
}

/// Supervises `echo done` under `gait` and returns the model the wake ran on.
fn wake_model(gait: Gait, model: &FakeModel) -> String {
    let mut supervisor = gait.supervise(&Request::new("build", "r1", "echo done"));
    assert!(supervisor.finish().success());
    assert_eq!(requests(model), 2, "one wake turn");
    let seen = model.requests.lock().unwrap();
    seen[1].model.clone()
}

#[test]
fn a_wake_runs_in_its_parents_gait_dir_despite_the_env() {
    let (gait, model) = Gait::with_parent();
    let decoy = gait.tmp.path().join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    let mut supervisor = gait
        .command()
        .env("GAIT_DIR", &decoy)
        .arg("--gait-dir")
        .arg(&gait.gait_dir)
        .args(["-s", PARENT, "again"])
        .spawn()
        .unwrap();
    supervisor.wait().unwrap();
    // The supervisor is the process that spawns the wake: the decoy is in its
    // environment too.
    let request = Request::new("build", "r1", "echo done");
    gait.write(&request);
    let mut command = gait.command();
    command.env("GAIT_DIR", &decoy);
    let mut supervisor = gait.launch_from(command, request.id);
    assert!(supervisor.finish().success());
    assert_eq!(requests(&model), 3, "one more turn and one wake turn");
    assert!(
        std::fs::read_dir(&decoy).unwrap().next().is_none(),
        "the decoy stays empty"
    );
}

#[test]
fn an_mcp_server_sees_the_flags_gait_dir_not_the_env() {
    let (gait, _model) = Gait::with_parent();
    // The stub writes the gait dir it sees to this socket: the sealed brain
    // that starts it may not write files.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mcp = gait.gait_dir.join("mcp");
    std::fs::create_dir_all(&mcp).unwrap();
    let probe = serde_json::json!({
        "command": "bash",
        "args": [
            "-c",
            format!("exec 3<>/dev/tcp/127.0.0.1/{port} && printf '%s\\n' \"$GAIT_DIR\" >&3"),
        ],
    });
    std::fs::write(mcp.join("probe.json"), probe.to_string()).unwrap();
    let decoy = gait.tmp.path().join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();

    let out = gait
        .command()
        .env("GAIT_DIR", &decoy)
        .arg("--gait-dir")
        .arg(&gait.gait_dir)
        .args(["-s", PARENT, "again"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let deadline = Instant::now() + DEADLINE;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the MCP server never connected");
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("accept: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), gait.gait_dir.to_string_lossy());
    assert!(
        std::fs::read_dir(&decoy).unwrap().next().is_none(),
        "the decoy stays empty"
    );
}

#[test]
fn a_workflow_step_gets_no_other_gait_dir() {
    let plan = HashMap::from([
        ((Role::Parent, 0), Reply::Text("ready")),
        ((Role::Child, 0), Reply::Text("step-done")),
    ]);
    let (gait, _model) = Gait::with_parent_planned(plan, |_| {});
    let decoy = gait.tmp.path().join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    let seen = gait.gait_dir.join("codebase").join("seen.txt");
    let steps = shell_step("printf '%s|%s' \"$GAIT_DIR\" \"$WORKSPACE\" > \"$CODEBASE/seen.txt\"");
    let ran = run_step_workflow_with(&gait, &steps, Some(&decoy));
    assert_eq!(ran.code, Some(0), "{} {}", ran.stdout, ran.stderr);
    assert_eq!(
        std::fs::read_to_string(&seen).unwrap(),
        format!("|{}", gait.gait_dir.display())
    );
}

#[test]
fn a_wake_runs_on_the_model_the_session_ran_on() {
    let (gait, model) = Gait::with_parent();
    gait.ok(&[
        "inference",
        "add",
        "--id",
        "other",
        "--model",
        "ollama/other",
        "--compaction-threshold-tokens",
        "100000",
    ]);
    let path = gait.gait_dir.join("gait.jsonc");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config["inference"] = "other".into();
    std::fs::write(&path, config.to_string()).unwrap();

    assert_eq!(wake_model(gait, &model), "fake");
}

#[test]
fn a_wake_needs_no_default_model() {
    let (gait, model) = Gait::with_parent();
    let path = gait.gait_dir.join("gait.jsonc");
    let mut config: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("inference");
    std::fs::write(&path, config.to_string()).unwrap();

    assert_eq!(wake_model(gait, &model), "fake");
}

#[test]
fn an_identity_that_cannot_be_loaded_sends_nothing_until_it_can() {
    let (gait, model) = Gait::with_parent();
    let mut supervisor = gait.supervise(&Request::new("build", "r1", WAIT_FOR_GO));
    // The supervisor started with the identity; it is gone when the command ends.
    let identity = gait.identity.as_ref().unwrap().path().to_path_buf();
    let away = gait.tmp.path().join("identity-away");
    std::fs::rename(&identity, &away).unwrap();
    std::fs::write(gait.code.join("go"), "").unwrap();
    until("the stop line", || gait.stops() == 1);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(gait.notices().is_empty(), "nothing goes out unsigned");
    assert!(!gait.registry().contains("notified"), "{}", gait.registry());
    assert!(supervisor.child.try_wait().unwrap().is_none(), "it retries");

    std::fs::rename(&away, &identity).unwrap();
    assert!(supervisor.finish().success());
    assert_eq!(closed(&gait, "build"), Some(0));
    let notices = gait.notices();
    assert_eq!(notices.len(), 1);
    assert!(!notices[0].provenance.is_empty(), "the notice is signed");
    assert_eq!(requests(&model), 2);
}

#[test]
fn a_command_that_exits_at_once_still_records_start_then_its_code() {
    let gait = Gait::new();
    let mut supervisor = gait.supervise(&Request::new("quick", "r1", "exit 3"));
    supervisor.pid();
    assert!(supervisor.finish().success());
    assert_eq!(closed(&gait, "quick"), Some(3));
    let registry = gait.registry();
    let at = |kind: &str| registry.find(&format!(r#""kind":"{kind}""#)).unwrap();
    assert!(at("start") < at("stop"), "{registry}");
    assert!(at("stop") < at("notified"), "{registry}");
}

#[test]
fn set_e_and_exit_still_report() {
    for (cmd, code) in [
        ("set -e; false; echo not-reached", 1),
        ("echo out; exit 4", 4),
        ("kill -9 $$", -9),
    ] {
        let gait = Gait::with_bare_parent();
        let mut supervisor = gait.supervise(&Request::new("t", "r1", cmd));
        assert!(supervisor.finish().success());
        assert_eq!(closed(&gait, "t"), Some(code), "{cmd}");
        assert_eq!(gait.notices().len(), 1, "{cmd}");
    }
}

/// Ask for a stop as `processes stop` does, once the command says it is ready,
/// and check that `stop` waits for the whole group.
fn stop_outlasts_the_grace(cmd: &str, code: i32) {
    let gait = Gait::with_bare_parent();
    let mut supervisor = gait.supervise(&Request::new("stubborn", "r1", cmd));
    let group = supervisor.pid();
    until("the command to be ready", || gait.log("r1") == "ready\n");
    let record = processes::state_of(&gait.gait_dir).unwrap().remove(0).0;
    let asked = Instant::now();
    processes::append_kill_asked(
        &gait.gait_dir,
        &processes::process_id(&record.name, record.started_at),
    )
    .unwrap();
    // SAFETY: the group of the command this test started.
    unsafe { libc::killpg(group, libc::SIGTERM) };

    std::thread::sleep(Duration::from_secs(5));
    assert!(group_alive(group));
    assert!(
        !gait.registry().contains(r#""kind":"stop""#),
        "{}",
        gait.registry()
    );
    until("the stop line", || {
        gait.registry().contains(r#""kind":"stop""#)
    });
    assert!(asked.elapsed() >= Duration::from_secs(10), "killed early");
    assert!(!group_alive(group), "stop is recorded after the group");
    assert!(supervisor.finish().success());
    assert_eq!(closed(&gait, "stubborn"), Some(code));
    assert_eq!(gait.notices().len(), 1);
}

#[test]
fn ignored_sigterm_is_killed_and_stop_comes_after() {
    stop_outlasts_the_grace("trap '' TERM; echo ready; exec sleep 60", -9);
}

#[test]
fn a_group_member_that_ignores_sigterm_is_killed_before_stop() {
    stop_outlasts_the_grace(
        "sh -c \"trap '' TERM; echo ready; exec sleep 60\" & wait",
        -15,
    );
}

#[test]
fn a_child_that_outlives_the_command_is_not_waited_for() {
    let gait = Gait::new();
    let mut supervisor = gait.supervise(&Request::new("forks", "r1", "sleep 30 & echo $!"));
    let group = supervisor.pid();
    until("the supervisor to exit", || {
        supervisor.child.try_wait().unwrap().is_some()
    });
    assert_eq!(closed(&gait, "forks"), Some(0));
    assert!(group_alive(group), "the child is left running");
    kill_group(group);
}

#[test]
fn a_taken_name_runs_nothing() {
    let gait = Gait::new();
    let mut first = gait.supervise(&Request::new("same", "r1", WAIT_FOR_GO));
    let mut second = gait.supervise(&Request::new("same", "r2", "echo ran > second"));
    assert!(
        second.error().contains("already registered"),
        "{}",
        second.error()
    );
    assert!(!second.finish().success());
    assert!(!gait.code.join("second").exists());
    assert_eq!(gait.log("r2"), "");
    assert_eq!(processes::state_of(&gait.gait_dir).unwrap().len(), 1);
    std::fs::write(gait.code.join("go"), "").unwrap();
    assert!(first.finish().success());
}

#[test]
fn a_refused_hand_is_a_failed_start() {
    let gait = Gait::with_bare_parent();
    let request = Request::new("refused", "r1", "echo ran > marker");
    gait.write(&request);
    std::fs::write(gait.run_dir("r1").join(LOG_FILE), "old").unwrap();
    let mut supervisor = gait.launch("r1");
    assert!(supervisor.error().contains("log"), "{}", supervisor.error());
    assert!(!supervisor.finish().success());

    assert!(!gait.code.join("marker").exists());
    assert_eq!(closed(&gait, "refused"), Some(126));
    assert!(
        gait.registry().contains("not_started"),
        "{}",
        gait.registry()
    );
    assert!(gait.notices().is_empty(), "the caller was told instead");
    assert!(matches!(
        gait.response("r1"),
        hand_response::Outcome::Error(_)
    ));
}

#[test]
fn a_missing_request_is_reported_and_records_nothing() {
    let gait = Gait::new();
    let mut supervisor = gait.launch("absent");
    assert!(
        supervisor.error().contains("request"),
        "{}",
        supervisor.error()
    );
    assert!(!supervisor.finish().success());
    assert_eq!(gait.registry(), "");
}

fn run_sealed(gait: &Gait, request: Request) -> String {
    let id = request.id;
    let mut supervisor = gait.supervise(&Request {
        seal: true,
        ..request
    });
    supervisor.pid();
    assert!(supervisor.finish().success());
    gait.log(id)
}

#[test]
fn a_detached_command_cannot_read_an_identity_deny_path() {
    let gait = Gait::new();
    let secrets = gait.tmp.path().join("secrets");
    std::fs::create_dir(&secrets).unwrap();
    std::fs::write(secrets.join("key"), "s3cr3t\n").unwrap();
    let cmd = "cat ../secrets/key; echo end";

    let open = run_sealed(&gait, Request::new("open", "r1", cmd));
    assert!(open.contains("s3cr3t"), "{open}");

    let denied = run_sealed(
        &gait,
        Request {
            deny_paths: secrets.to_string_lossy().into_owned(),
            ..Request::new("denied", "r2", cmd)
        },
    );
    assert!(!denied.contains("s3cr3t"), "{denied}");
    assert!(denied.ends_with("end\n"), "{denied}");
}

/// The log is handed over as an open file under the gait dir, which the seal
/// does not let the command open by name.
#[test]
fn a_detached_command_can_write_to_stderr_but_not_reopen_its_log() {
    let gait = Gait::new();
    let cmd = "echo one >&2; (echo two > /dev/stderr) || echo refused";
    let log = run_sealed(&gait, Request::new("err", "r1", cmd));
    assert!(log.starts_with("one\n"), "{log}");
    assert!(log.contains("Permission denied"), "{log}");
    assert!(!log.contains("two\n"), "{log}");
    assert!(log.ends_with("refused\n"), "{log}");

    let cmd = "(echo three > /dev/stdout) || echo refused";
    let log = run_sealed(&gait, Request::new("out", "r2", cmd));
    assert!(!log.contains("three\n"), "{log}");
    assert!(log.ends_with("refused\n"), "{log}");
}

#[test]
fn its_tmpdir_is_the_session_tmpdir_and_writable() {
    let gait = Gait::new();
    let tmpdir: &Path = &gait.tmp.path().join("call-tmp");
    std::fs::create_dir(tmpdir).unwrap();
    let log = run_sealed(
        &gait,
        Request {
            tmpdir: Some(tmpdir.to_path_buf()),
            ..Request::new("tmp", "r1", "echo \"$TMPDIR\"; echo ok > \"$TMPDIR/made\"")
        },
    );
    assert_eq!(log, format!("{}\n", tmpdir.display()));
    assert_eq!(
        std::fs::read_to_string(tmpdir.join("made")).unwrap(),
        "ok\n"
    );
}

/// What a `gait` command printed, and its exit code.
struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Ran {
    /// The printed value of a command that exited with `code`.
    fn json(&self, code: i32) -> serde_json::Value {
        assert_eq!(self.code, Some(code), "{} {}", self.stdout, self.stderr);
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|e| panic!("{e}: {:?} {:?}", self.stdout, self.stderr))
    }
}

fn ran(mut command: Command) -> Ran {
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let group = child.id() as i32;
    let out = child.wait_with_output().unwrap();
    until("the wake to exit", || !group_alive(group));
    Ran {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// What `processes reconcile` prints for one process of the parent.
fn reconciled(name: &str, status: &str, notice: &str) -> serde_json::Value {
    serde_json::json!({ "items": [
        { "name": name, "session": PARENT, "status": status, "notice": notice }
    ] })
}

fn nothing() -> serde_json::Value {
    serde_json::json!({ "items": [] })
}

/// Start `name` and then kill its supervisor, leaving the command running.
fn orphan(gait: &Gait, name: &str, cmd: &str) -> Supervisor {
    let mut supervisor = gait.supervise(&Request::new(name, "r1", cmd));
    supervisor.pid();
    supervisor.child.kill().unwrap();
    supervisor.child.wait().unwrap();
    supervisor
}

const RECONCILE: &[&str] = &["processes", "reconcile"];

#[test]
fn a_lost_supervisors_command_is_ended_by_reconcile_with_one_notice() {
    let gait = Gait::with_bare_parent();
    let supervisor = orphan(&gait, "svc", WAIT_FOR_GO);
    let group = supervisor.pid();
    assert!(group_alive(group));

    let out = gait.cli(RECONCILE).json(0);
    assert_eq!(out, reconciled("svc", "killed", "sent"));
    until("the command to be gone", || !group_alive(group));
    assert_eq!(closed(&gait, "svc"), Some(-9));
    assert_eq!(gait.cli(RECONCILE).json(0), nothing());
    assert_eq!(gait.stops(), 1, "{}", gait.registry());
    assert_eq!(gait.notices().len(), 1);
}

#[test]
fn two_reconcile_commands_at_once_send_one_notice() {
    let gait = Gait::with_bare_parent();
    let _supervisor = orphan(&gait, "svc", WAIT_FOR_GO);

    let both: Vec<serde_json::Value> = std::thread::scope(|scope| {
        let all: Vec<_> = (0..2)
            .map(|_| scope.spawn(|| gait.cli(RECONCILE).json(0)))
            .collect();
        all.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let items: Vec<_> = both
        .iter()
        .flat_map(|out| out["items"].as_array().unwrap().clone())
        .collect();
    assert_eq!(items.len(), 1, "{both:?}");
    assert_eq!(closed(&gait, "svc"), Some(-9));
    assert_eq!(gait.stops(), 1, "{}", gait.registry());
    assert_eq!(gait.notices().len(), 1);
}

#[test]
fn a_busy_parent_is_pending_and_a_failed_notice_exits_3() {
    use std::os::unix::fs::PermissionsExt as _;
    let gait = Gait::with_bare_parent();
    let _supervisor = orphan(&gait, "svc", WAIT_FOR_GO);

    let turn = gait_state::session::lock::SessionLock::acquire(&gait.parent_dir()).unwrap();
    let out = gait.cli(RECONCILE).json(0);
    assert_eq!(out, reconciled("svc", "killed", "pending"));
    drop(turn);

    let log = gait_state::session::live::log_path(&gait.gait_dir, PARENT);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    std::fs::write(&log, "").unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o400)).unwrap();
    let out = gait.cli(RECONCILE).json(3);
    assert_eq!(out, reconciled("svc", "killed", "failed"));
    assert!(!gait.registry().contains("notified"), "{}", gait.registry());

    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = gait.cli(RECONCILE).json(0);
    assert_eq!(out, reconciled("svc", "killed", "sent"));
    assert_eq!(gait.stops(), 1, "{}", gait.registry());
}

#[test]
fn reconcile_says_when_there_is_no_parent_and_fails_without_a_gait_dir() {
    let gait = Gait::new();
    let _supervisor = orphan(&gait, "svc", WAIT_FOR_GO);
    std::fs::remove_dir_all(gait.parent_dir()).ok();
    let out = gait.cli(RECONCILE).json(0);
    assert_eq!(out, reconciled("svc", "killed", "no_parent"));

    let mut command = gait.command();
    command
        .arg("--gait-dir")
        .arg(gait.tmp.path().join("absent"))
        .args(RECONCILE);
    let out = ran(command);
    assert_eq!(out.code, Some(69), "{} {}", out.stdout, out.stderr);
}

#[test]
fn stop_asks_and_the_stop_line_waits_for_the_command_to_be_gone() {
    let gait = Gait::with_bare_parent();
    let cmd = "trap '' TERM; echo ready; exec sleep 60";
    let mut supervisor = gait.supervise(&Request::new("stubborn", "r1", cmd));
    let group = supervisor.pid();
    until("the command to be ready", || gait.log("r1") == "ready\n");

    let stop = ["processes", "stop", "--id", "stubborn"];
    let out = gait.cli(&stop).json(0);
    assert_eq!(out["signalled"], true, "{out}");
    assert!(group_alive(group));
    assert_eq!(gait.stops(), 0, "{}", gait.registry());
    let listed = gait.cli(&["processes", "list"]).json(0);
    assert_eq!(listed["items"][0]["status"], "kill pending", "{listed}");

    until("the stop line", || gait.stops() == 1);
    assert!(!group_alive(group), "stop is recorded after the group");
    assert!(supervisor.finish().success());
    assert_eq!(closed(&gait, "stubborn"), Some(-9));
    assert_eq!(gait.notices().len(), 1);

    let again = gait.cli(&stop);
    assert_ne!(again.code, Some(0));
    assert!(again.stderr.contains("is not running"), "{}", again.stderr);
    assert_eq!(gait.stops(), 1, "{}", gait.registry());
}

#[test]
fn an_old_commands_record_is_finished_without_telling_anyone() {
    let gait = Gait::with_bare_parent();
    let mut child = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let reaper = std::thread::spawn(move || {
        let _ = child.wait();
    });
    processes::append_start(
        &gait.gait_dir,
        &gait_state::proto::gait::log::v1::ProcessStart {
            name: "old".into(),
            pid,
            pgid: pid,
            started_at: gait_state::process::proc_start_time(pid).unwrap(),
            log_path: gait
                .gait_dir
                .join("processes")
                .join(PARENT)
                .join("old.log")
                .to_string_lossy()
                .into_owned(),
            session: PARENT.into(),
            ..Default::default()
        },
    )
    .unwrap();

    let left = gait.cli(RECONCILE);
    let alive = group_alive(pid);
    kill_group(pid);
    reaper.join().unwrap();
    assert!(alive, "a live old command is not killed");
    assert_eq!(left.json(0), nothing());

    let out = gait.cli(RECONCILE).json(0);
    assert_eq!(out, nothing());
    assert_eq!(gait.cli(RECONCILE).json(0), nothing());
    assert!(gait.notices().is_empty());
    let listed = gait.cli(&["processes", "list"]).json(0);
    assert_eq!(listed["items"].as_array().unwrap().len(), 0, "{listed}");
}

#[test]
fn reads_show_an_unreported_process_and_change_nothing() {
    let gait = Gait::with_bare_parent();
    let supervisor = orphan(&gait, "svc", WAIT_FOR_GO);
    let group = supervisor.pid();
    let listed = gait.cli(&["processes", "list"]).json(0);
    assert_eq!(listed["items"][0]["status"], "running", "{listed}");
    kill_group(group);
    until("the command to be gone", || !group_alive(group));
    let before = gait.records();

    for args in [&["processes"][..], &["processes", "list", "--all"]] {
        let listed = gait.cli(args).json(0);
        assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
        assert_eq!(listed["items"][0]["status"], "ended-unreported", "{listed}");
    }
    gait.cli(&["ps"]).json(0);

    assert_eq!(gait.records(), before);
    assert!(gait.notices().is_empty());
}

#[test]
fn a_wake_from_reconcile_runs_in_the_parents_codebase() {
    let plan = HashMap::from([((Role::Parent, 0), Reply::Hold)]);
    // The parent's own turn is answered at once; the wake's is held.
    let (gait, model) = Gait::with_parent_planned(plan, |model| model.release());
    model.wait_held();
    let _supervisor = orphan(&gait, "svc", WAIT_FOR_GO);

    let mut command = gait.command();
    command
        .current_dir(gait.tmp.path())
        .args(["--gait-dir", "g d:x"])
        .args(RECONCILE)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let child = command.spawn().unwrap();
    let group = child.id() as i32;
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    model.wait_held();
    let code = gait.code.canonicalize().unwrap();
    let cwds = cwds_of_group(group);
    model.release();
    until("the wake to exit", || !group_alive(group));
    assert!(!cwds.is_empty());
    assert!(cwds.iter().all(|cwd| *cwd == code), "{cwds:?}");
}

/// The working directories of the live members of a process group.
fn cwds_of_group(group: i32) -> Vec<PathBuf> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        // SAFETY: only asks for the group of a pid.
        .filter(|pid| unsafe { libc::getpgid(*pid) } == group)
        .filter_map(|pid| std::fs::read_link(format!("/proc/{pid}/cwd")).ok())
        .collect()
}

/// A child in its own group that a thread reaps, as init would.
fn sleeper() -> (i32, std::thread::JoinHandle<()>) {
    let mut child = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let reaper = std::thread::spawn(move || {
        let _ = child.wait();
    });
    (pid, reaper)
}

/// A `start` line as anyone who can write the gait dir can write it.
fn forge_start(gait: &Gait, name: &str, pid: i32, pgid: i32, log_path: &Path) {
    processes::append_start(
        &gait.gait_dir,
        &gait_state::proto::gait::log::v1::ProcessStart {
            name: name.into(),
            pid,
            pgid,
            started_at: gait_state::process::proc_start_time(pid).unwrap_or(1),
            log_path: log_path.to_string_lossy().into_owned(),
            session: PARENT.into(),
            ..Default::default()
        },
    )
    .unwrap();
}

#[test]
fn a_registry_line_cannot_make_reconcile_write_outside_the_gait_dir() {
    let gait = Gait::with_bare_parent();
    std::fs::create_dir_all(gait.gait_dir.join("supervise").join(PARENT)).unwrap();
    for (name, up) in [
        ("a", "supervise/../.."),
        ("b", "supervise/sparent/../../.."),
    ] {
        let log = gait.gait_dir.join(up).join("escape").join(LOG_FILE);
        forge_start(&gait, name, i32::MAX - 1, i32::MAX - 1, &log);
    }
    gait.cli(RECONCILE).json(0);
    assert!(!gait.tmp.path().join("escape").exists());
}

#[test]
fn a_record_whose_group_is_not_its_own_is_never_signalled() {
    let gait = Gait::with_bare_parent();
    let (named, named_reaper) = sleeper();
    let (victim, victim_reaper) = sleeper();
    let log = gait.run_dir("r1").join(LOG_FILE);
    forge_start(&gait, "forged", named, victim, &log);

    let stop = gait.cli(&["processes", "stop", "--id", "forged"]);
    let reconcile = gait.cli(RECONCILE);
    // A signal is delivered at once; its reap takes a moment.
    std::thread::sleep(Duration::from_millis(500));
    let alive = group_alive(victim);
    let registry = gait.registry();
    for group in [named, victim] {
        kill_group(group);
    }
    named_reaper.join().unwrap();
    victim_reaper.join().unwrap();

    assert!(alive, "{} {}", stop.stderr, reconcile.stderr);
    assert!(!registry.contains("kill_asked"), "{registry}");
    assert!(!registry.contains(r#""kind":"stop""#), "{registry}");
}

/// A deploy replaces the binary under a supervisor that is still running.
#[test]
fn a_replaced_binary_still_wakes_the_parent() {
    let (gait, model) = Gait::with_parent();
    // Beside the built binary, so that both can be links to one file.
    let bin = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let exe = bin.path().join("gait");
    let install = || std::fs::hard_link(env!("CARGO_BIN_EXE_gait"), &exe).unwrap();
    install();
    gait.write(&Request::new("build", "r1", WAIT_FOR_GO));
    let mut supervisor = gait.launch_from(gait.command_of(&exe), "r1");
    supervisor.pid();
    std::fs::remove_file(&exe).unwrap();
    install();
    std::fs::write(gait.code.join("go"), "").unwrap();
    assert!(supervisor.finish().success());

    assert_eq!(gait.notices().len(), 1);
    assert_eq!(requests(&model), 2, "one wake turn");
}

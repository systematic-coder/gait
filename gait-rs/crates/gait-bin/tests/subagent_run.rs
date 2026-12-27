#![cfg(target_os = "linux")]

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use identity_keyfile::testkit::TempIdentityDir;
use serial_test::serial;

#[derive(Clone)]
pub(super) enum Reply {
    Tool(&'static str, String),
    Text(&'static str),
    Hold,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Role {
    Parent,
    Child,
    Deep,
    Peer,
}
pub(super) struct Request {
    pub(super) role: Role,
    pub(super) step: usize,
    pub(super) tools: String,
    pub(super) model: String,
}
pub(super) struct FakeModel {
    pub(super) port: u16,
    pub(super) requests: Arc<Mutex<Vec<Request>>>,
    hold: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}
impl FakeModel {
    pub(super) fn start(plan: HashMap<(Role, usize), Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let (arrive_tx, arrive_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let plan = Arc::new(plan);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let plan = Arc::clone(&plan);
                let seen = Arc::clone(&seen);
                let arrive_tx = arrive_tx.clone();
                let release_rx = Arc::clone(&release_rx);
                thread::spawn(move || handle(stream, plan, seen, arrive_tx, release_rx));
            }
        });
        Self {
            port,
            requests,
            hold: arrive_rx,
            release: release_tx,
        }
    }
    /// Wait for a [`Reply::Hold`] request to arrive.
    pub(super) fn wait_held(&self) {
        self.hold
            .recv_timeout(Duration::from_secs(60))
            .expect("the held model request arrives");
    }
    /// Answer one held request, now or when it arrives.
    pub(super) fn release(&self) {
        self.release.send(()).unwrap();
    }
}
fn handle(
    mut stream: TcpStream,
    plan: Arc<HashMap<(Role, usize), Reply>>,
    seen: Arc<Mutex<Vec<Request>>>,
    arrived: mpsc::Sender<()>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
) {
    let mut bytes = Vec::new();
    let mut buf = [0; 4096];
    let end;
    loop {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(p) = bytes.windows(4).position(|x| x == b"\r\n\r\n") {
            end = p + 4;
            break;
        }
    }
    let headers = String::from_utf8_lossy(&bytes[..end]);
    let len = headers
        .lines()
        .find_map(|x| {
            x.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    while bytes.len() < end + len {
        let n = stream.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let json: serde_json::Value = serde_json::from_slice(&bytes[end..end + len]).unwrap();
    let messages = json["messages"].as_array().unwrap();
    let user = messages
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let role = if user.contains("PARENT-PROMPT") {
        Role::Parent
    } else if user.contains("DEEP-TASK") {
        Role::Deep
    } else if user.contains("PEER-TASK") {
        Role::Peer
    } else {
        Role::Child
    };
    let tools = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let step = messages.iter().filter(|m| m["role"] == "tool").count();
    seen.lock().unwrap().push(Request {
        role,
        step,
        tools: tools.clone(),
        model: json["model"].as_str().unwrap_or_default().to_string(),
    });
    let reply = match plan.get(&(role, step)) {
        Some(reply) => reply.clone(),
        None => {
            eprintln!("unexpected request for role {role:?}, step {step}");
            Reply::Text("unexpected-request")
        }
    };
    // A planned tool call may name the session's spool dir as `{SPOOLS}`. A shell
    // cannot list `.active`, so the path comes from an earlier result's
    // `[full output: <dir>/outputs/tools/<id>/shell.txt ...]` line.
    let reply = match reply {
        Reply::Tool(name, args) if args.contains("{SPOOLS}") => {
            let spools = tools.split_once("[full output: ").and_then(|(_, rest)| {
                let end = rest.find("/outputs/tools/")?;
                Some(format!("{}/outputs/tools", &rest[..end]))
            });
            let spools =
                spools.expect("{SPOOLS} needs an earlier shell result with a full-output path");
            Reply::Tool(name, args.replace("{SPOOLS}", &spools))
        }
        other => other,
    };
    if matches!(reply, Reply::Hold) {
        arrived.send(()).unwrap();
        release.lock().unwrap().recv().unwrap();
    }
    write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n"
    )
    .unwrap();
    match reply {
        Reply::Tool(name, args) => {
            let delta = serde_json::json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":format!("call_{step}"),"type":"function","function":{"name":name,"arguments":args}}]},"finish_reason":null}]});
            let done = serde_json::json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
            sse(&mut stream, delta);
            sse(&mut stream, done);
        }
        Reply::Text(text) => {
            sse(
                &mut stream,
                serde_json::json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":text},"finish_reason":null}]}),
            );
            sse(
                &mut stream,
                serde_json::json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            );
        }
        Reply::Hold => {
            sse(
                &mut stream,
                serde_json::json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"parent-done"},"finish_reason":null}]}),
            );
            sse(
                &mut stream,
                serde_json::json!({"id":"x","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            );
        }
    }
    stream.write_all(b"data: [DONE]\n\n").unwrap();
}
fn sse(stream: &mut TcpStream, value: serde_json::Value) {
    write!(stream, "data: {}\n\n", value).unwrap();
    stream.flush().unwrap();
}

pub(super) struct Run {
    pub(super) _tmp: tempfile::TempDir,
    pub(super) gd: PathBuf,
    pub(super) code: PathBuf,
    pub(super) child: Child,
    pub(super) stderr: PathBuf,
    pub(super) model: FakeModel,
    pub(super) identity: TempIdentityDir,
    recorded: Arc<Mutex<Vec<i32>>>,
    pub(super) dirs_before: HashSet<OsString>,
}
impl Run {
    pub(super) fn start(plan: HashMap<(Role, usize), Reply>) -> Self {
        Self::start_in(&std::env::temp_dir(), plan)
    }

    pub(super) fn start_in(base: &Path, plan: HashMap<(Role, usize), Reply>) -> Self {
        Self::construct(base, plan, None, &[])
    }

    /// A run whose gait dir sits inside `base`, and `base` is a writable root of
    /// the sealed shell: the gait dir floor must still hold inside that root.
    pub(super) fn start_writable_base(plan: HashMap<(Role, usize), Reply>, base: &Path) -> Self {
        Self::construct_full(
            base,
            plan,
            None,
            &[],
            None,
            Some(serde_json::json!({"sandbox": {"writable": [base.to_str().unwrap()]}})),
            &[],
            None,
            true,
            None,
        )
    }

    /// A run inside `base` whose `gait.jsonc` also carries the top-level keys of
    /// `extra`. `seed` sees the run's gait dir and code dir before gait starts.
    pub(super) fn start_configured(
        plan: HashMap<(Role, usize), Reply>,
        base: &Path,
        extra: serde_json::Value,
        seed: &dyn Fn(&Path, &Path),
    ) -> Self {
        Self::construct_full(
            base,
            plan,
            None,
            &[],
            None,
            Some(extra),
            &[],
            Some(seed),
            true,
            None,
        )
    }

    /// [`Run::start_writable_base`] with `dirs` (relative to the gait dir) created
    /// before gait starts, so a sealed call has a real target there.
    pub(super) fn start_writable_base_with_dirs(
        plan: HashMap<(Role, usize), Reply>,
        base: &Path,
        dirs: &[&str],
    ) -> Self {
        Self::construct_full(
            base,
            plan,
            None,
            &[],
            None,
            Some(serde_json::json!({"sandbox": {"writable": [base.to_str().unwrap()]}})),
            dirs,
            None,
            true,
            None,
        )
    }

    pub(super) fn start_args(plan: HashMap<(Role, usize), Reply>, extra_args: &[&str]) -> Self {
        Self::construct(&std::env::temp_dir(), plan, None, extra_args)
    }

    /// A run without `--auto-approve`: a tool call no allow pattern matches
    /// pauses for permission, the run process exits, and the session is left
    /// `awaiting-permission`.
    pub(super) fn start_asking(plan: HashMap<(Role, usize), Reply>) -> Self {
        Self::construct_full(
            &std::env::temp_dir(),
            plan,
            None,
            &[],
            None,
            None,
            &[],
            None,
            false,
            None,
        )
    }

    /// A run whose parent process also sees `decoy` as `GAIT_DIR` in its
    /// environment, with `--gait-dir` naming the run's own gait dir.
    pub(super) fn start_with_decoy(plan: HashMap<(Role, usize), Reply>, decoy: &Path) -> Self {
        Self::construct_full(
            &std::env::temp_dir(),
            plan,
            None,
            &[],
            None,
            None,
            &[],
            None,
            true,
            Some(decoy),
        )
    }

    pub(super) fn start_with_config(
        plan: HashMap<(Role, usize), Reply>,
        key: &str,
        value: &str,
    ) -> Self {
        Self::construct_with_config(&std::env::temp_dir(), plan, None, &[], Some((key, value)))
    }

    fn start_with(plan: HashMap<(Role, usize), Reply>, brain_exe: Option<&Path>) -> Self {
        Self::construct(&std::env::temp_dir(), plan, brain_exe, &[])
    }

    fn construct(
        base: &Path,
        plan: HashMap<(Role, usize), Reply>,
        brain_exe: Option<&Path>,
        extra_args: &[&str],
    ) -> Self {
        Self::construct_with_config(base, plan, brain_exe, extra_args, None)
    }

    fn construct_with_config(
        base: &Path,
        plan: HashMap<(Role, usize), Reply>,
        brain_exe: Option<&Path>,
        extra_args: &[&str],
        config: Option<(&str, &str)>,
    ) -> Self {
        Self::construct_full(
            base,
            plan,
            brain_exe,
            extra_args,
            config,
            None,
            &[],
            None,
            true,
            None,
        )
    }

    fn construct_full(
        base: &Path,
        plan: HashMap<(Role, usize), Reply>,
        brain_exe: Option<&Path>,
        extra_args: &[&str],
        config: Option<(&str, &str)>,
        extra: Option<serde_json::Value>,
        dirs: &[&str],
        seed: Option<&dyn Fn(&Path, &Path)>,
        auto_approve: bool,
        decoy: Option<&Path>,
    ) -> Self {
        let tmp = tempfile::tempdir_in(base).unwrap();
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
        let model = FakeModel::start(plan);
        let dirs_before = gait_cgroup_names();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let identity = TempIdentityDir::new(now, 3_600);
        let base = |c: &mut Command| {
            c.env("HOME", &home)
                .env("GAIT_IDENTITY_DIR", identity.path())
                .env_remove("GAIT_DIR")
                .env_remove("GAIT_HOME")
                .env_remove("GAIT_BRAIN_EXE");
        };
        let mut init = Command::new(env!("CARGO_BIN_EXE_gait"));
        base(&mut init);
        assert!(init
            .args(["--gait-dir", gd.to_str().unwrap(), "init"])
            .status()
            .unwrap()
            .success());
        fs::write(gd.join("gait.jsonc"), providers_config(model.port)).unwrap();
        if let Some(extra) = extra {
            let mut cfg: serde_json::Value =
                serde_json::from_str(&providers_config(model.port)).unwrap();
            for (key, value) in extra.as_object().unwrap() {
                cfg[key.as_str()] = value.clone();
            }
            fs::write(gd.join("gait.jsonc"), cfg.to_string()).unwrap();
        }
        if let Some((key, value)) = config {
            let mut set = Command::new(env!("CARGO_BIN_EXE_gait"));
            base(&mut set);
            assert!(set
                .args([
                    "--gait-dir",
                    gd.to_str().unwrap(),
                    "config",
                    "set",
                    "--id",
                    key,
                    "--value",
                    value
                ])
                .status()
                .unwrap()
                .success());
        }
        let mut add = Command::new(env!("CARGO_BIN_EXE_gait"));
        base(&mut add);
        assert!(add
            .args([
                "--gait-dir",
                gd.to_str().unwrap(),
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
        for dir in dirs {
            fs::create_dir_all(gd.join(dir)).unwrap();
        }
        if let Some(seed) = seed {
            seed(&gd, &code);
        }
        let stderr = tmp.path().join("stderr");
        let stdout = tmp.path().join("stdout");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gait"));
        base(&mut cmd);
        if let Some(decoy) = decoy {
            cmd.env("GAIT_DIR", decoy);
        }
        if let Some(brain_exe) = brain_exe {
            cmd.env("GAIT_BRAIN_EXE", brain_exe);
        }
        let mut run_args = vec![
            "--gait-dir".to_string(),
            gd.to_str().unwrap().to_string(),
            "--inference".to_string(),
            "fake".to_string(),
        ];
        if auto_approve {
            run_args.push("--auto-approve".to_string());
        }
        let child = cmd
            .args(&run_args)
            .args(extra_args)
            .arg("PARENT-PROMPT")
            .current_dir(&code)
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            _tmp: tmp,
            gd,
            code,
            child,
            stderr,
            model,
            identity,
            recorded: Arc::new(Mutex::new(Vec::new())),
            dirs_before,
        }
    }
    pub(super) fn pid(&self) -> i32 {
        self.child.id() as i32
    }
    pub(super) fn release(&self) {
        self.model.release.send(()).unwrap();
    }
    pub(super) fn wait_held(&self) {
        self.model
            .hold
            .recv_timeout(Duration::from_secs(60))
            .unwrap_or_else(|e| {
                panic!("held model request did not arrive: {e}; {}", self.stderr())
            });
    }
    pub(super) fn tool_results(&self, role: Role, step: usize) -> String {
        self.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.role == role && r.step == step)
            .map(|r| r.tools.clone())
            .unwrap_or_default()
    }
    pub(super) fn finish(&mut self) -> i32 {
        self.finish_within(Duration::from_secs(60))
    }
    pub(super) fn finish_within(&mut self, limit: Duration) -> i32 {
        let d = Instant::now() + limit;
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s.code().unwrap_or(-1);
            }
            assert!(
                Instant::now() < d,
                "gait did not exit within {limit:?}; stderr:\n{}",
                self.stderr()
            );
            thread::sleep(Duration::from_millis(100));
        }
    }
    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }
    pub(super) fn record(&self, pids: &[i32]) {
        self.recorded.lock().unwrap().extend_from_slice(pids);
    }
}
impl Drop for Run {
    fn drop(&mut self) {
        let recorded = self.recorded.lock().unwrap().clone();
        let mut pids = recorded.clone();
        pids.extend(descendants(self.pid()));
        pids.push(self.pid());
        pids.sort_unstable();
        pids.dedup();
        unsafe {
            for p in &pids {
                if !recorded.contains(p) || run_process_matches(*p, &self.gd, self._tmp.path()) {
                    libc::kill(*p, libc::SIGKILL);
                }
            }
            libc::kill(-self.pid(), libc::SIGKILL);
        }
        let _ = self.child.wait();
        let killed = sweep_run_processes(&self.gd, self._tmp.path());
        pids.extend(killed);
        pids.sort_unstable();
        pids.dedup();
        let base = gait_cgroup_base();
        let mut dirs = Vec::new();
        if let Ok(entries) = fs::read_dir(&base) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !self.dirs_before.contains(&entry.file_name())
                    && pids
                        .iter()
                        .any(|pid| name.starts_with(&format!("gait-{pid}-")))
                {
                    collect_dirs(&entry.path(), &mut dirs);
                }
            }
        }
        dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for dir in dirs {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// The gait.jsonc text that points the built-in `ollama` provider at a fake model on `port`.
pub(super) fn providers_config(port: u16) -> String {
    format!(r#"{{"providers":[{{"id":"ollama","base_url":"http://127.0.0.1:{port}/v1"}}]}}"#)
}

pub(super) fn gait_cgroup_base() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    ))
}

pub(super) fn gait_cgroup_names() -> HashSet<OsString> {
    fs::read_dir(gait_cgroup_base())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().starts_with("gait-").then_some(name)
        })
        .collect()
}

fn collect_dirs(path: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                collect_dirs(&entry.path(), out);
            }
        }
    }
    out.push(path.to_path_buf());
}

fn run_process_matches(pid: i32, gd: &Path, tmp: &Path) -> bool {
    let gd = gd.as_os_str().as_encoded_bytes();
    let tmp = fs::canonicalize(tmp).unwrap();
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmdline| cmdline.windows(gd.len()).any(|window| window == gd))
        .unwrap_or(false)
        || fs::read_link(format!("/proc/{pid}/cwd"))
            .map(|cwd| cwd.starts_with(&tmp))
            .unwrap_or(false)
}

fn sweep_run_processes(gd: &Path, tmp: &Path) -> Vec<i32> {
    let own_pid = std::process::id() as i32;
    let mut killed = Vec::new();
    for pass in 0..20 {
        let mut found = false;
        for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            if pid == own_pid {
                continue;
            }
            if run_process_matches(pid, gd, tmp) {
                found = true;
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
                killed.push(pid);
            }
        }
        if !found || pass == 19 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    killed.sort_unstable();
    killed.dedup();
    killed
}

pub(super) fn alive(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rfind(')').map(|p| {
                s[p + 2..].starts_with('R')
                    || s[p + 2..].starts_with('S')
                    || s[p + 2..].starts_with('D')
            })
        })
        .unwrap_or(false)
}
pub(super) fn wait_dead(pid: i32, secs: u64) -> bool {
    let d = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < d {
        if !alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    !alive(pid)
}
pub(super) fn descendants(root: i32) -> Vec<i32> {
    let mut out = Vec::new();
    let mut todo = vec![root];
    while let Some(p) = todo.pop() {
        for e in fs::read_dir("/proc").into_iter().flatten().flatten() {
            let Ok(c) = e.file_name().to_string_lossy().parse::<i32>() else {
                continue;
            };
            let Ok(s) = fs::read_to_string(format!("/proc/{c}/stat")) else {
                continue;
            };
            let Some(x) = s.rfind(')') else { continue };
            let f: Vec<_> = s[x + 1..].split_whitespace().collect();
            if f.get(1).and_then(|x| x.parse().ok()) == Some(p) {
                out.push(c);
                todo.push(c);
            }
        }
    }
    out
}
pub(super) fn find_brain(parent: i32) -> i32 {
    for p in descendants(parent) {
        if fs::read(format!("/proc/{p}/cmdline"))
            .unwrap_or_default()
            .split(|x| *x == 0)
            .any(|x| x == b"__brain")
        {
            return p;
        }
    }
    panic!("no brain")
}
pub(super) fn cgroup_mode(pid: i32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .unwrap()
        .contains("/gait-")
}
pub(super) fn wait_file(dir: &Path, name: &str) -> i32 {
    let d = Instant::now() + Duration::from_secs(60);
    let p = dir.join(name);
    while Instant::now() < d {
        if let Ok(s) = fs::read_to_string(&p) {
            if let Ok(n) = s.trim().parse() {
                return n;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("did not get {}", p.display())
}
pub(super) fn shell(cmd: &str) -> Reply {
    Reply::Tool(
        "shell",
        serde_json::json!({"cmd": cmd, "reason": "integration test"}).to_string(),
    )
}
pub(super) fn spawn(task: &str) -> Reply {
    Reply::Tool(
        "spawn_agent",
        serde_json::json!({"task": task, "inference": "fake"}).to_string(),
    )
}
pub(super) fn context(run: &Run) -> String {
    format!(
        "stderr:\n{}\nrequests:\n{}",
        run.stderr(),
        run.model
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| format!("{}:{:?} {}", r.step, r.role, r.tools))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

#[test]
#[serial]
fn a_blocking_subagent_completes_and_the_parent_gets_its_result() {
    let mut p = HashMap::new();
    p.insert((Role::Parent, 0), spawn("CHILD-TASK"));
    p.insert((Role::Child, 0), Reply::Text("child-done"));
    p.insert((Role::Parent, 1), Reply::Hold);
    let mut run = Run::start(p);
    run.wait_held();
    let brain = find_brain(run.pid());
    let cg = cgroup_mode(brain);
    eprintln!(
        "containment mode: {}",
        if cg { "cgroup" } else { "process-group" }
    );
    run.release();
    assert_eq!(run.finish(), 0, "{}", context(&run));
    let parent_tools = run.tool_results(Role::Parent, 1);
    eprintln!("parent step-1 tool message: {parent_tools}");
    assert!(
        parent_tools.contains("child-done")
            // The tool result is JSON text inside the request's JSON: drop the escapes.
            && parent_tools.replace('\\', "").contains(r#""status":"done""#)
            && !parent_tools.contains("without completing"),
        "{}",
        context(&run)
    );
    let logs: Vec<_> = walk_logs(&run.gd);
    assert!(
        logs.len() >= 2 && logs.iter().filter(|x| x.contains("turnResult")).count() >= 2,
        "child session did not complete; logs: {logs:?}; {}",
        context(&run)
    );
}
pub(super) fn walk_logs(gd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![gd.join(".active")];
    while let Some(p) = stack.pop() {
        for e in fs::read_dir(p).into_iter().flatten().flatten() {
            let q = e.path();
            if q.file_name().is_some_and(|n| n == "log.jsonl") {
                out.push(fs::read_to_string(q).unwrap())
            } else if q.is_dir() {
                stack.push(q)
            }
        }
    }
    out
}

#[test]
#[serial]
fn a_subagent_runs_in_its_parents_gait_dir_despite_the_env() {
    let mut p = HashMap::new();
    p.insert((Role::Parent, 0), spawn("CHILD-TASK"));
    p.insert((Role::Child, 0), Reply::Text("child-done"));
    p.insert((Role::Parent, 1), Reply::Hold);
    let decoy = tempfile::tempdir().unwrap();
    let mut run = Run::start_with_decoy(p, decoy.path());
    run.wait_held();
    run.release();
    assert_eq!(run.finish(), 0, "{}", context(&run));
    let logs: Vec<_> = walk_logs(&run.gd);
    assert!(
        logs.iter().filter(|x| x.contains("turnResult")).count() >= 2,
        "child session did not complete under the run's gait dir; logs: {logs:?}; {}",
        context(&run)
    );
    assert!(
        fs::read_dir(decoy.path()).unwrap().next().is_none(),
        "the decoy stays empty"
    );
}

#[test]
#[serial]
fn a_subagents_leftover_dies_with_its_turn_and_the_parent_lives() {
    let mut p = HashMap::new();
    p.insert(
        (Role::Parent, 0),
        shell("setsid sleep 300 >/dev/null 2>&1 < /dev/null & echo $! > parent-bg.pid"),
    );
    p.insert((Role::Parent, 1), spawn("CHILD-TASK"));
    p.insert(
        (Role::Child, 0),
        shell("setsid sleep 300 >/dev/null 2>&1 < /dev/null & echo $! > leftover.pid"),
    );
    p.insert((Role::Child, 1), Reply::Text("child-done"));
    p.insert((Role::Parent, 2), Reply::Hold);
    let mut r = Run::start(p);
    let bg = wait_file(&r.code, "parent-bg.pid");
    r.record(&[bg]);
    r.wait_held();
    let brain = find_brain(r.pid());
    assert!(alive(brain), "parent brain is not alive; {}", context(&r));
    assert!(alive(r.pid()), "parent is not alive; {}", context(&r));
    let leftover = wait_file(&r.code, "leftover.pid");
    r.record(&[leftover]);
    let cg = cgroup_mode(brain);
    eprintln!(
        "containment mode: {}",
        if cg { "cgroup" } else { "process-group" }
    );
    let parent_step2 = r.tool_results(Role::Parent, 2);
    assert!(
        parent_step2.contains("child-done") && !parent_step2.contains("without completing"),
        "{}",
        context(&r)
    );
    if cg {
        assert!(
            wait_dead(leftover, 10),
            "leftover survived; {}",
            context(&r)
        );
    } else {
        eprintln!("leftover check skipped");
    }
    assert!(alive(brain), "parent brain died; {}", context(&r));
    assert!(alive(r.pid()) && alive(bg), "parent died; {}", context(&r));
    r.release();
    assert_eq!(r.finish(), 0, "{}", context(&r));
    if cg {
        assert!(wait_dead(bg, 10), "{}", context(&r));
    }
}

fn nested_plan() -> HashMap<(Role, usize), Reply> {
    let mut p = HashMap::new();
    p.insert(
        (Role::Parent, 0),
        shell("setsid sleep 300 >/dev/null 2>&1 < /dev/null & echo $! > parent-bg.pid"),
    );
    p.insert((Role::Parent, 1), spawn("CHILD-TASK"));
    p.insert((Role::Child, 0), spawn("DEEP-TASK"));
    p.insert(
        (Role::Deep, 0),
        shell("setsid sleep 300 >/dev/null 2>&1 < /dev/null & echo $! > deep.pid; touch deep-ready; sleep 300"),
    );
    p
}
fn stopping(kill: i32) {
    let mut r = Run::start(nested_plan());
    let bg = wait_file(&r.code, "parent-bg.pid");
    r.record(&[bg]);
    let deep = wait_file(&r.code, "deep.pid");
    r.record(&[deep]);
    let ready = r.code.join("deep-ready");
    let d = Instant::now() + Duration::from_secs(60);
    while !ready.exists() {
        assert!(Instant::now() < d, "deep not ready; {}", context(&r));
        thread::sleep(Duration::from_millis(100));
    }
    let ds = descendants(r.pid());
    assert!(
        ds.len() >= 5,
        "only {} descendants; {}",
        ds.len(),
        context(&r)
    );
    r.record(&ds);
    let brain = find_brain(r.pid());
    let cg = cgroup_mode(brain);
    eprintln!(
        "containment mode: {}",
        if cg { "cgroup" } else { "process-group" }
    );
    unsafe {
        libc::kill(r.pid(), kill);
    }
    assert!(r.finish() == 0 || kill == libc::SIGKILL, "{}", context(&r));
    if cg {
        for p in ds {
            assert!(wait_dead(p, 10), "pid {p} survived; {}", context(&r));
        }
        assert!(wait_dead(deep, 10), "deep survived; {}", context(&r));
        assert!(
            wait_dead(bg, 10),
            "the parent's own background process survived; {}",
            context(&r)
        );
    } else if kill == libc::SIGTERM {
        for p in ds.into_iter().filter(|p| *p != deep) {
            assert!(wait_dead(p, 10), "pid {p} survived; {}", context(&r));
        }
    } else if kill == libc::SIGKILL {
        eprintln!("nothing asserted");
    }
}

#[test]
#[serial]
fn a_parent_killed_during_a_childs_startup_leaves_no_process() {
    let mut p = HashMap::new();
    p.insert(
        (Role::Parent, 0),
        shell("setsid sleep 300 >/dev/null 2>&1 < /dev/null & echo $! > parent-bg.pid"),
    );
    p.insert((Role::Parent, 1), spawn("CHILD-TASK"));
    p.insert((Role::Child, 0), shell("sleep 300"));

    let wrapper_tmp = tempfile::TempDir::new().unwrap();
    let wrapper = wrapper_tmp.path().join("brain-wrapper");
    let mark = wrapper_tmp.path().join("wrapper.pid");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = run ]; then echo $$ > '{}.tmp'; mv '{}.tmp' '{}'; n=0; while kill -0 \"$PPID\" 2>/dev/null && [ \"$n\" -lt 400 ]; do sleep 0.05; n=$((n+1)); done; fi\nexec '{}' \"$@\"\n",
        mark.display(),
        mark.display(),
        mark.display(),
        env!("CARGO_BIN_EXE_gait"),
    );
    crate::write_executable::write_executable(&wrapper, &script);

    let mut r = Run::start_with(p, Some(&wrapper));
    let bg = wait_file(&r.code, "parent-bg.pid");
    r.record(&[bg]);
    let wrapper_pid = wait_file(wrapper_tmp.path(), "wrapper.pid");
    r.record(&[wrapper_pid]);
    let brain = find_brain(r.pid());
    let cg = cgroup_mode(brain);
    eprintln!(
        "containment mode: {}",
        if cg { "cgroup" } else { "process-group" }
    );

    unsafe {
        libc::kill(r.pid(), libc::SIGKILL);
    }
    r.finish();
    if cg {
        assert!(
            wait_dead(wrapper_pid, 10),
            "the wrapper process survived; {}",
            context(&r)
        );
        assert!(
            wait_dead(bg, 10),
            "the parent's own background process survived; {}",
            context(&r)
        );
    } else {
        eprintln!("nothing asserted");
    }
}

#[test]
#[serial]
fn stopping_the_parent_kills_a_nested_subagent() {
    stopping(libc::SIGTERM)
}
#[test]
#[serial]
fn a_sigkilled_parent_leaves_no_subagent_process() {
    stopping(libc::SIGKILL)
}

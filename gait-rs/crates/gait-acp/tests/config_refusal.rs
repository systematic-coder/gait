#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

type Requests = Arc<Mutex<usize>>;

struct FakeModel {
    port: u16,
    requests: Requests,
}

impl FakeModel {
    fn start() -> Self {
        Self::start_with_tool(false)
    }

    fn start_with_tool(tool_call: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(0));
        let seen = Arc::clone(&requests);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let seen = Arc::clone(&seen);
                thread::spawn(move || answer(stream, seen, tool_call));
            }
        });
        Self { port, requests }
    }

    fn count(&self) -> usize {
        *self.requests.lock().unwrap()
    }
}

fn answer(mut stream: TcpStream, requests: Requests, tool_call: bool) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut bytes = Vec::new();
    let mut buf = [0u8; 4096];
    let end = loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
        if let Some(p) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let headers = String::from_utf8_lossy(&bytes[..end]);
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name.eq_ignore_ascii_case("content-length"))
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    while bytes.len() < end + length {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            return;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let _: Value = serde_json::from_slice(&bytes[end..end + length]).unwrap();
    *requests.lock().unwrap() += 1;
    let (chunk, done) = if tool_call {
        (
            json!({"id":"fake","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_old","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo old\"}"}}]},"finish_reason":null}]}),
            json!({"id":"fake","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        )
    } else {
        (
            json!({"id":"fake","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"fake final"},"finish_reason":null}]}),
            json!({"id":"fake","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        )
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n"
    );
    let _ = stream.flush();
}

struct Run {
    _tmp: tempfile::TempDir,
    gait: PathBuf,
    repo: PathBuf,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    child: Option<Child>,
    stderr: PathBuf,
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
        }
    }
}

impl Run {
    fn new(model: &FakeModel) -> Self {
        Self::with_config(&good_config(model.port))
    }

    /// Starts the ACP binary with `config` as its gait.jsonc, so startup-only
    /// settings (the providers install) are in place before the first prompt.
    fn with_config(config: &str) -> Self {
        Self::spawn(config, None)
    }

    /// As `with_config`, with `env_gait_dir` as `$GAIT_DIR`. The workspace's gait
    /// dir is always passed as `--gait-dir`, which must win over the env value.
    fn spawn(config: &str, env_gait_dir: Option<&Path>) -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let gait = tmp.path().join("gait");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(gait.join("inferences/fake")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        git_repo(&gait, &home);
        git2::Repository::init(&repo).unwrap();
        fs::write(
            gait.join("inferences/fake/inference.textproto"),
            "model: \"ollama/fake\"\ncompaction_threshold_tokens: 100000\n",
        )
        .unwrap();
        fs::write(gait.join("gait.jsonc"), config).unwrap();
        let stderr = tmp.path().join("stderr");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gait-acp"));
        for name in [
            "GAIT_BRAIN_EXE",
            "GAIT_DIR",
            "GAIT_IDENTITY_DIR",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "HTTP_PROXY",
            "http_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "ALL_PROXY",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        ] {
            command.env_remove(name);
        }
        if let Some(dir) = env_gait_dir {
            command.env("GAIT_DIR", dir);
        }
        command.arg("--gait-dir").arg(&gait);
        let mut child = command
            .env("HOME", &home)
            .env("GAIT_HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Self {
            _tmp: tmp,
            gait,
            repo,
            stdin,
            lines,
            child: Some(child),
            stderr,
        }
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn response(&self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match self.lines.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    let value: Value = serde_json::from_str(&line).unwrap();
                    if value.get("id") == Some(&json!(id)) {
                        return value;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => panic!(
                    "ACP exited: {e}; stderr: {}",
                    fs::read_to_string(&self.stderr).unwrap_or_default()
                ),
            }
        }
        panic!(
            "ACP response timed out; stderr: {}",
            fs::read_to_string(&self.stderr).unwrap_or_default()
        );
    }

    fn response_canceling_permissions(&mut self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut permission_requests = 0;
        while Instant::now() < deadline {
            match self.lines.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    let value: Value = serde_json::from_str(&line).unwrap();
                    if value["method"] == "session/request_permission" {
                        permission_requests += 1;
                        assert_eq!(
                            permission_requests, 1,
                            "expected exactly one permission request, got: {value}"
                        );
                        self.send(json!({
                            "jsonrpc": "2.0",
                            "id": value["id"],
                            "result": {"outcome": {"outcome": "cancelled"}}
                        }));
                        continue;
                    }
                    if value.get("id") == Some(&json!(id)) {
                        assert_eq!(permission_requests, 1);
                        return value;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => panic!("ACP exited: {e}"),
            }
        }
        panic!("ACP response timed out");
    }

    fn response_without_client_requests(&self, id: u64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match self.lines.recv_timeout(Duration::from_millis(100)) {
                Ok(line) => {
                    let value: Value = serde_json::from_str(&line).unwrap();
                    if value.get("method").is_some() && value.get("id").is_some() {
                        panic!("unexpected client request: {value}");
                    }
                    if value.get("id") == Some(&json!(id)) {
                        return value;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(e) => panic!("ACP exited: {e}"),
            }
        }
        panic!("ACP response timed out");
    }

    fn start_session(&mut self) -> String {
        self.send(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true}}}}));
        assert!(self.response(0).get("result").is_some());
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":self.repo,"mcpServers":[]}}));
        let response = self.response(1);
        response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("session/new failed: {response}"))
            .to_owned()
    }
}

#[test]
fn a_refused_prompt_does_not_ask_for_an_older_pending_permission() {
    let model = FakeModel::start_with_tool(true);
    let mut run = Run::new(&model);
    let session = run.start_session();

    run.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"permission-prompt"}]}}));
    let first = run.response_canceling_permissions(2);
    assert!(
        first["result"].is_object(),
        "expected cancelled prompt result: {first}"
    );
    assert_eq!(first["result"]["stopReason"], "cancelled");
    let before = logs(&run.gait);
    assert!(
        before.contains("\"permissions\""),
        "missing permissions event: {before}"
    );
    assert!(
        !before.contains("permissionsReply"),
        "unexpected permissions reply: {before}"
    );

    fs::write(run.gait.join("gait.jsonc"), br#"{ "inference": "fake", }"#).unwrap();
    run.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"refused-prompt"}]}}));
    let refused = run.response_without_client_requests(3);
    assert_eq!(
        refused["error"]["data"]["code"], "gait.config.invalid",
        "wire error: {refused}"
    );
    let after = logs(&run.gait);
    assert_eq!(after, before);
    assert!(
        !after.contains("permissionsReply"),
        "unexpected permissions reply: {after}"
    );
    assert_eq!(model.count(), 1);
}

fn git_repo(path: &Path, home: &Path) {
    fs::create_dir_all(path).unwrap();
    let run = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(path)
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .status()
            .unwrap();
        assert!(status.success(), "git command failed: {args:?}");
    };
    run(&["init", "-q"]);
    run(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@example.invalid",
        "commit",
        "--allow-empty",
        "-qm",
        "init",
    ]);
}

/// The good gait.jsonc: the built-in `ollama` URL points at the fake model.
fn good_config(port: u16) -> String {
    format!(
        r#"{{ "inference": "fake", "providers": [{{ "id": "ollama", "base_url": "http://127.0.0.1:{port}/v1" }}] }}"#
    )
}

fn write_good(gait: &Path, port: u16) {
    fs::write(gait.join("gait.jsonc"), good_config(port)).unwrap();
}

fn logs(gait: &Path) -> String {
    let mut out = String::new();
    let mut stack = vec![gait.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = fs::read_dir(path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "log.jsonl") {
                out.push_str(&fs::read_to_string(path).unwrap_or_default());
            }
        }
    }
    out
}

fn exercise(invalid: &[u8], prompt: &str) {
    let model = FakeModel::start();
    let mut run = Run::new(&model);
    let session = run.start_session();
    fs::write(run.gait.join("gait.jsonc"), invalid).unwrap();
    run.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":prompt}]}}));
    let refused = run.response(2);
    assert!(
        refused.get("error").is_some(),
        "expected refusal: {refused}"
    );
    assert_eq!(
        refused["error"]["data"]["code"], "gait.config.invalid",
        "wire error: {refused}"
    );
    assert!(
        refused.to_string().contains("gait.jsonc"),
        "wire error omitted gait.jsonc: {refused}"
    );
    assert_eq!(model.count(), 0);
    let log = logs(&run.gait);
    assert!(!log.contains("turnStart"));
    assert!(!log.contains(prompt));
    write_good(&run.gait, model.port);
    run.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"repair-and-go"}]}}));
    let worked = run.response(3);
    assert_eq!(
        worked["result"]["stopReason"], "end_turn",
        "second prompt: {worked}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while model.count() != 1 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(model.count(), 1);
    let log = logs(&run.gait);
    assert!(log.contains("turnStart"));
    assert!(log.contains("repair-and-go"));
}

#[test]
fn acp_installs_user_providers_at_startup() {
    let model = FakeModel::start();
    let config = format!(
        r#"{{ "inference": "studio", "providers": [{{ "id": "studio", "base_url": "http://127.0.0.1:{}/v1", "requires_key": false }}] }}"#,
        model.port
    );
    let mut run = Run::with_config(&config);
    fs::create_dir_all(run.gait.join("inferences/studio")).unwrap();
    fs::write(
        run.gait.join("inferences/studio/inference.textproto"),
        "model: \"studio/fake\"\ncompaction_threshold_tokens: 100000\n",
    )
    .unwrap();
    let session = run.start_session();
    run.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"studio-prompt"}]}}));
    let worked = run.response(2);
    assert_eq!(
        worked["result"]["stopReason"], "end_turn",
        "a user provider from gait.jsonc must be installed at startup: {worked}"
    );
    assert_eq!(model.count(), 1);
}

#[test]
fn acp_turn_with_a_typo_in_gait_jsonc_is_refused_then_works_once_repaired() {
    exercise(
        br#"{ "inference": "fake", "deny": ["shell:*"] , }"#,
        "unique-typo-refusal-prompt",
    );
}

#[test]
fn acp_turn_with_a_non_utf8_gait_jsonc_is_refused_then_works_once_repaired() {
    exercise(&[0xff, 0xfe, 0x00], "unique-non-utf8-refusal-prompt");
}

#[test]
fn the_gait_dir_flag_wins_over_gait_dir_env() {
    let model = FakeModel::start();
    let env_dir = tempfile::TempDir::new().unwrap();
    fs::write(env_dir.path().join("gait.jsonc"), "{ not json").unwrap();
    let mut run = Run::spawn(&good_config(model.port), Some(env_dir.path()));
    let session = run.start_session();
    run.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"flag-wins-prompt"}]}}));
    let worked = run.response(2);
    assert_eq!(
        worked["result"]["stopReason"], "end_turn",
        "the flag's gait dir must be the one in use: {worked}"
    );
    assert!(
        logs(&run.gait).contains("flag-wins-prompt"),
        "the turn must be recorded under the flag's gait dir"
    );
}

#[test]
fn an_mcp_server_sees_the_flags_gait_dir_not_the_env() {
    let model = FakeModel::start();
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    probe.set_nonblocking(true).unwrap();
    let port = probe.local_addr().unwrap().port();
    let env_dir = tempfile::TempDir::new().unwrap();
    let mut run = Run::spawn(&good_config(model.port), Some(env_dir.path()));
    // The MCP server reports `$GAIT_DIR` over a socket: the sealed brain may not write files.
    fs::create_dir_all(run.gait.join("mcp")).unwrap();
    fs::write(
        run.gait.join("mcp/probe.json"),
        json!({"command": "bash", "args": ["-c", format!("exec 3<>/dev/tcp/127.0.0.1/{port} && printf '%s\\n' \"$GAIT_DIR\" >&3")]}).to_string(),
    )
    .unwrap();
    let session = run.start_session();
    run.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"mcp-probe-prompt"}]}}));
    let worked = run.response(2);
    assert_eq!(worked["result"]["stopReason"], "end_turn", "{worked}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let stream = loop {
        match probe.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the MCP server never connected");
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), run.gait.display().to_string());
}

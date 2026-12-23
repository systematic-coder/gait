//! A failed prompt's `error.data.errorKind`: the desktop client reads it to
//! tell a refused credential or a spent limit from every other failure. The
//! real gait-acp and its real brain talk to a fake provider on localhost.
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Text the fake provider puts in every error body. It must not reach the client.
const BODY_MARK: &str = "quoted-request-mark";

/// Answers every request with the same response; returns its base URL.
fn fake_provider(status: &'static str, content_type: &'static str, body: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let body = body.clone();
            thread::spawn(move || answer(stream, status, content_type, &body));
        }
    });
    url
}

fn answer(mut stream: TcpStream, status: &str, content_type: &str, body: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.to_ascii_lowercase();
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
            break;
        }
    }
    let mut request = vec![0; length];
    if reader.read_exact(&mut request).is_err() {
        return;
    }
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
         retry-after: 0\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    // A client that hung up has its own failure to report.
    drop(stream.write_all(response.as_bytes()));
}

fn refusing(status: &'static str) -> String {
    fake_provider(
        status,
        "application/json",
        json!({"error": {"message": BODY_MARK}}).to_string(),
    )
}

fn streaming_error(code: &str) -> String {
    let error = json!({"error": {"code": code, "message": BODY_MARK}});
    fake_provider("200 OK", "text/event-stream", format!("data: {error}\n\n"))
}

fn git_repo(path: &Path, home: &Path) {
    fs::create_dir_all(path).unwrap();
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
    ] {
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
    }
}

struct Agent(Child);

impl Drop for Agent {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.0.id() as i32), libc::SIGKILL);
        }
        drop(self.0.wait());
    }
}

/// The JSON-RPC error of one prompt run with `model` and `config`.
fn prompt_error(model: &str, config: Value) -> Value {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let gait_dir = tmp.path().join("gait");
    let repo = tmp.path().join("repo");
    for dir in [&home, &gait_dir] {
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    git_repo(&gait_dir, &home);
    git_repo(&repo, &home);
    fs::write(
        repo.join(".gaitref"),
        format!("gaitdir: {}\n", gait_dir.display()),
    )
    .unwrap();
    fs::create_dir_all(gait_dir.join("inferences/t")).unwrap();
    fs::write(
        gait_dir.join("inferences/t/inference.textproto"),
        format!("model: \"{model}\"\ncompaction_threshold_tokens: 128000\n"),
    )
    .unwrap();
    fs::write(gait_dir.join("gait.jsonc"), config.to_string()).unwrap();

    let stderr = tmp.path().join("stderr");
    let mut command = Command::new(env!("CARGO_BIN_EXE_gait-acp"));
    for name in [
        "GAIT_BRAIN_EXE",
        "GAIT_DIR",
        "GAIT_IDENTITY_DIR",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GROQ_API_KEY",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    ] {
        command.env_remove(name);
    }
    let mut child = Agent(
        command
            .env("HOME", &home)
            .env("GAIT_HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let mut stdin = child.0.stdin.take().unwrap();
    let stdout = child.0.stdout.take().unwrap();
    let (tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut request = |id: u32, method: &str, params: Value| -> Value {
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
        loop {
            let line = lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| {
                    let stderr = fs::read_to_string(&stderr).unwrap_or_default();
                    panic!("no answer to {method}: {e}; stderr: {stderr}")
                });
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["id"] == json!(id) && value.get("method").is_none() {
                return value;
            }
        }
    };
    request(
        0,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    let session = request(1, "session/new", json!({"cwd": repo, "mcpServers": []}));
    let session_id = session["result"]["sessionId"].clone();
    assert!(session_id.is_string(), "{session}");
    let answer = request(
        2,
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "hi"}]}),
    );
    assert!(
        answer["error"].is_object(),
        "the prompt succeeded: {answer}"
    );
    assert!(!answer.to_string().contains(BODY_MARK), "{answer}");
    answer["error"].clone()
}

fn prompt_against(base_url: String) -> Value {
    prompt_error(
        "fake/model",
        json!({
            "inference": "t",
            "providers": [{"id": "fake", "base_url": base_url, "requires_key": false}],
        }),
    )
}

#[track_caller]
fn assert_kind(error: &Value, rpc_code: i64, kind: &str, code: &str) {
    assert_eq!(error["data"]["errorKind"], kind, "{error}");
    assert_eq!(error["data"]["code"], code, "{error}");
    assert_eq!(error["code"], rpc_code, "{error}");
}

#[test]
fn a_401_is_authentication_failed() {
    let error = prompt_against(refusing("401 Unauthorized"));
    assert_kind(
        &error,
        -32603,
        "authentication_failed",
        "gait.provider.authentication_failed",
    );
}

#[test]
fn a_403_that_names_no_bad_credential_has_no_kind() {
    let error = prompt_against(refusing("403 Forbidden"));
    assert!(error["data"].get("errorKind").is_none(), "{error}");
    // Like any failure without a kind, the failed brain's code is not kept.
    assert_eq!(error["data"]["code"], "gait.acp.prompt.internal", "{error}");
}

#[test]
fn a_429_is_rate_limit() {
    let error = prompt_against(refusing("429 Too Many Requests"));
    assert_kind(&error, -32603, "rate_limit", "gait.provider.rate_limit");
    assert_eq!(error["data"]["class"], "transient", "{error}");
}

#[test]
fn a_limit_error_inside_a_200_stream_is_rate_limit() {
    let error = prompt_against(streaming_error("rate_limit_exceeded"));
    assert_kind(&error, -32603, "rate_limit", "gait.provider.rate_limit");
    assert_eq!(error["data"]["class"], "transient", "{error}");
}

#[test]
fn a_credential_error_inside_a_200_stream_is_logical_like_a_401() {
    for error in [
        prompt_against(streaming_error("invalid_api_key")),
        prompt_against(refusing("401 Unauthorized")),
    ] {
        assert_eq!(error["data"]["class"], "logical", "{error}");
    }
}

#[test]
fn a_plain_500_has_no_kind() {
    let error = prompt_against(refusing("500 Internal Server Error"));
    assert_eq!(error["data"]["code"], "gait.acp.prompt.internal", "{error}");
    assert!(error["data"].get("errorKind").is_none(), "{error}");
    assert_eq!(error["code"], -32603, "{error}");
}

#[test]
fn a_missing_sign_in_is_authentication_failed() {
    let error = prompt_error("openai-signin/model", json!({"inference": "t"}));
    assert_eq!(
        error["data"]["errorKind"], "authentication_failed",
        "{error}"
    );
    assert_eq!(error["data"]["code"], "gait.auth.login_required", "{error}");
    assert_eq!(error["code"], -32603, "{error}");
}

#[test]
fn a_missing_credential_is_authentication_failed() {
    let error = prompt_error("groq/model", json!({"inference": "t"}));
    assert_kind(
        &error,
        -32603,
        "authentication_failed",
        "gait.provider.factory.missing_api_key",
    );
}

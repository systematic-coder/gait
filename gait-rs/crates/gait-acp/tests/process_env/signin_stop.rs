#![cfg(unix)]

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gait_auth::SubscriptionCredential;
use gait_auth::signin::{SignInSecret, SignInTokens};
use gait_proto::gait::log::v1::{event, payload, turn_result};
use gait_proto::gait::sandbox::v1::{
    Append, Impulse, OutputCaptureMode, Signal, Terminated, signal,
};
use gait_proto::wire::read_events;
use identity_crypto::jwk_duo::GenerationService;
use identity_crypto::{PrincipalId, PublicKeyDuo, SessionCredential, Timestamp};
use identity_crypto::{delegate_device, mint_session, now_unix, pb, principal_id, signing_public};
use identity_keyfile::testkit::TempIdentityDir;
use message_attestation::{
    DEFAULT_META_KEY, OutgoingMessage, UnsignedDelivery, attach, sign_delivery, sign_message,
};
use prost::Message;
use serde_json::{Map, Value};
use serial_test::serial;

fn remove_inherited_env(command: &mut Command) {
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "HTTP_PROXY",
        "http_proxy",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "GAIT_BRAIN_EXE",
        "BAGGAGE",
    ] {
        command.env_remove(variable);
    }
}

struct Proxy {
    port: u16,
    arrived: Receiver<()>,
    release: Sender<()>,
    connections: Arc<AtomicUsize>,
}

struct Author {
    session: SessionCredential,
    delegation: pb::KeyDelegation,
}

struct Deliverer {
    id: PrincipalId,
    device: identity_crypto::jwk_duo::KeyDuo,
    delegation: pb::KeyDelegation,
}

struct Fixture {
    agent: TempIdentityDir,
    state: tempfile::TempDir,
    deliverer: Deliverer,
    author: Author,
}

impl Fixture {
    fn new() -> Self {
        let now = now_unix();
        let root = GenerationService::generate_key_duo();
        let device = GenerationService::generate_key_duo();
        let id = principal_id(&root);
        let delegation =
            delegate_device(&root, &id, &PublicKeyDuo::from(&device), now, now + 86_400).unwrap();
        let author_root = GenerationService::generate_key_duo();
        let author_device = GenerationService::generate_key_duo();
        let author_id = principal_id(&author_root);
        let author_delegation = delegate_device(
            &author_root,
            &author_id,
            &PublicKeyDuo::from(&author_device),
            now,
            now + 86_400,
        )
        .unwrap();
        Self {
            agent: TempIdentityDir::new(now, 86_400),
            state: tempfile::TempDir::new().unwrap(),
            deliverer: Deliverer {
                id,
                device,
                delegation,
            },
            author: Author {
                session: mint_session(
                    author_device.signing_key_pair(),
                    &signing_public(&author_root),
                    now,
                    now + 3600,
                )
                .unwrap(),
                delegation: author_delegation,
            },
        }
    }

    fn meta(&self, delivery_id: &str, sequence: u64, message_id: &str) -> Map<String, Value> {
        let now = now_unix();
        let message = pb::Message {
            message_id: message_id.into(),
            to: vec![pb::Target {
                target: Some(pb::target::Target::RoomId("room-general".into())),
            }],
            reply: pb::ReplyExpected::NotNeeded as i32,
            authored_at: Some(Timestamp {
                seconds: now,
                nanos: 0,
            }),
            body: "hi".into(),
            ..Default::default()
        };
        let outgoing = OutgoingMessage {
            message: sign_message(
                &self.author.session,
                self.author.delegation.clone(),
                &self.deliverer.id.to_string(),
                now,
                &message,
            )
            .unwrap(),
            via: vec![pb::Target {
                target: Some(pb::target::Target::RoomId("room-general".into())),
            }],
        };
        let keys = self.agent.load().unwrap();
        let recipient_device = identity_keyfile::device_keys_at(&keys, now_unix())
            .into_iter()
            .next()
            .unwrap();
        let delivery = sign_delivery(
            self.deliverer.device.signing_key_pair(),
            &self.deliverer.delegation,
            UnsignedDelivery {
                delivery_id: delivery_id.into(),
                recipient_id: keys.principal_id,
                recipient_devices: vec![recipient_device],
                sequence,
                attested_at: Timestamp {
                    seconds: now,
                    nanos: 0,
                },
                messages: vec![outgoing],
                names: vec![],
            },
        )
        .unwrap();
        let mut meta = Map::new();
        attach(&mut meta, DEFAULT_META_KEY, &delivery).unwrap();
        meta
    }
}

impl Proxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (arrived_tx, arrived) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let connections = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&connections);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { continue };
                let connection = count.fetch_add(1, Ordering::SeqCst) + 1;
                if connection == 1 {
                    let arrived_tx = arrived_tx.clone();
                    let release_rx = Arc::clone(&release_rx);
                    thread::spawn(move || {
                        let mut stream = stream;
                        let mut request = Vec::new();
                        let mut buf = [0u8; 4096];
                        loop {
                            let n = stream.read(&mut buf).unwrap();
                            if n == 0 {
                                return;
                            }
                            request.extend_from_slice(&buf[..n]);
                            if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let first = String::from_utf8_lossy(&request)
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_owned();
                        assert!(first.starts_with("CONNECT auth.openai.com:443"));
                        arrived_tx.send(()).unwrap();
                        let _ = release_rx.lock().unwrap().recv();
                        let _ = stream.shutdown(Shutdown::Both);
                    });
                } else {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
        });
        Self {
            port,
            arrived,
            release,
            connections,
        }
    }
}

fn git_repo(path: &Path, home: &Path) {
    fs::create_dir_all(path).unwrap();
    let mut init = Command::new("git");
    remove_inherited_env(&mut init);
    let init_status = init
        .args(["init", "-q"])
        .current_dir(path)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .status()
        .unwrap();
    assert!(init_status.success(), "git init failed: {init_status}");
    let mut commit = Command::new("git");
    remove_inherited_env(&mut commit);
    let commit_status = commit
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
        .current_dir(path)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .status()
        .unwrap();
    assert!(
        commit_status.success(),
        "git commit failed: {commit_status}"
    );
}

struct Run {
    _tmp: tempfile::TempDir,
    tool_tmp: PathBuf,
    fixture: Fixture,
    gait_dir: PathBuf,
    repo: PathBuf,
    gait_b: PathBuf,
    repo_b: PathBuf,
    child: Child,
    brain_pid: Option<i32>,
    stderr: PathBuf,
    proxy: Proxy,
}

impl Run {
    fn start() -> Self {
        Self::start_with_b(None, None)
    }

    fn start_with_b(frames: Option<Vec<u8>>, frames_on_term: Option<Vec<u8>>) -> Self {
        let use_mock_brain = frames.is_some() || frames_on_term.is_some();
        let tmp = tempfile::TempDir::new().unwrap();
        let tool_tmp = tmp.path().join("tmpdir");
        let fixture = Fixture::new();
        let home = tmp.path().join("home");
        let gait_home = tmp.path().join("gait-home");
        let gait_dir = tmp.path().join("gait");
        let repo = tmp.path().join("repo");
        let gait_b = tmp.path().join("gait_b");
        let repo_b = tmp.path().join("repo_b");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&gait_home).unwrap();
        fs::create_dir_all(&gait_dir).unwrap();
        fs::create_dir_all(&tool_tmp).unwrap();
        fs::set_permissions(&gait_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&gait_dir, fs::Permissions::from_mode(0o700)).unwrap();
        git_repo(&gait_dir, &home);
        git_repo(&repo, &home);
        git_repo(&gait_b, &home);
        git_repo(&repo_b, &home);
        fs::write(
            repo.join(".gaitref"),
            format!("gaitdir: {}\n", gait_dir.display()),
        )
        .unwrap();
        fs::write(
            repo_b.join(".gaitref"),
            format!("gaitdir: {}\n", gait_b.display()),
        )
        .unwrap();
        fs::set_permissions(&gait_b, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(gait_b.join("inferences/mock")).unwrap();
        fs::write(
            gait_b.join("inferences/mock/inference.textproto"),
            "model: \"mock/model\"\ncompaction_threshold_tokens: 128000\n",
        )
        .unwrap();
        fs::write(gait_b.join("gait.jsonc"), r#"{ "inference": "mock" }"#).unwrap();
        if let Some(bytes) = frames {
            fs::write(gait_b.join("mock_frames.bin"), bytes).unwrap();
        }
        if let Some(bytes) = frames_on_term {
            fs::write(gait_b.join("mock_frames_on_term.bin"), bytes).unwrap();
        }
        fs::create_dir_all(gait_dir.join("inferences/signin")).unwrap();
        fs::write(
            gait_dir.join("inferences/signin/inference.textproto"),
            "model: \"openai-signin/gpt-test\"\ncompaction_threshold_tokens: 128000\n",
        )
        .unwrap();
        fs::write(gait_dir.join("gait.jsonc"), r#"{ "inference": "signin" }"#).unwrap();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let secret = SignInSecret {
            client_id: Some("test-client".into()),
            host_id: "test-host".into(),
            subject: Some("test-subject".into()),
            tokens: Some(SignInTokens {
                access_token: "test-access".into(),
                refresh_token: "test-refresh".into(),
                id_token: "test-id".into(),
                scopes: vec!["openid".into()],
                expires_at_unix_s: now + 10,
                earliest_refresh_at_unix_s: None,
            }),
        };
        let credential = SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(now + 10),
            account_label: None,
            secret: serde_json::to_value(secret).unwrap(),
        };
        gait_state::auth::write_subscription_credential_to(
            &gait_home.join("auth.json"),
            "openai-signin",
            &credential,
        )
        .unwrap();
        let proxy = Proxy::start();
        let stderr = tmp.path().join("stderr");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gait-acp"));
        remove_inherited_env(&mut command);
        command
            .env("HOME", &home)
            .env("GAIT_HOME", &gait_home)
            .env("TMPDIR", &tool_tmp)
            .env("HTTPS_PROXY", format!("http://127.0.0.1:{}", proxy.port))
            .env("https_proxy", format!("http://127.0.0.1:{}", proxy.port))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .env_remove("GAIT_DIR")
            .env_remove("GAIT_IDENTITY_DIR");
        if use_mock_brain {
            command.env("GAIT_BRAIN_EXE", env!("CARGO_BIN_EXE_mock_brain_acp"));
        }
        command
            .env("GAIT_IDENTITY_DIR", fixture.agent.path())
            .arg("--require-attestation")
            .arg("--state-dir")
            .arg(fixture.state.path())
            .arg("--trusted-deliverer")
            .arg(fixture.deliverer.id.to_string());
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            _tmp: tmp,
            tool_tmp,
            fixture,
            gait_dir,
            repo,
            gait_b,
            repo_b,
            child,
            brain_pid: None,
            stderr,
            proxy,
        }
    }

    fn finish(mut self, session_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "gait-acp did not exit; stderr: {}",
                fs::read_to_string(&self.stderr).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(100));
        };
        let mut log = None;
        let mut stack = vec![self.gait_dir.clone()];
        while let Some(path) = stack.pop() {
            for entry in fs::read_dir(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())) {
                let path = entry.unwrap().path();
                if path.file_name().is_some_and(|n| n == "log.jsonl") {
                    let text = fs::read_to_string(&path).unwrap_or_default();
                    if path.to_string_lossy().contains(session_id) || text.contains(session_id) {
                        log = Some(text);
                        break;
                    }
                }
                if path.is_dir() {
                    stack.push(path);
                }
            }
            if log.is_some() {
                break;
            }
        }
        let stderr = fs::read_to_string(&self.stderr).unwrap();
        let log =
            log.unwrap_or_else(|| panic!("no log for session {session_id}; stderr: {stderr}"));
        let context = format!("stderr:\n{stderr}\nlog:\n{log}");
        assert_eq!(status.code(), Some(0), "{context}");
        assert!(log.contains("cancellationSignal"), "{context}");
        assert!(log.contains("runCancelled"), "{context}");
        assert!(!log.contains("runFailed"), "{context}");
        assert_eq!(
            self.proxy.connections.load(Ordering::SeqCst),
            1,
            "{context}"
        );
    }

    fn finish_refresh(&mut self, session_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "gait-acp did not exit; stderr: {}",
                fs::read_to_string(&self.stderr).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(100));
        };
        let path = gait_state::session::live::log_path(&self.gait_dir, session_id);
        let events = read_events(&path).unwrap();
        let log = fs::read_to_string(&path).unwrap();
        let stderr = fs::read_to_string(&self.stderr).unwrap();
        let context = format!("stderr:\n{stderr}\nlog:\n{log}");
        assert_eq!(status.code(), Some(0), "{context}");
        assert!(!log.contains("cancellationSignal"), "{context}");
        assert!(!log.contains("runCancelled"), "{context}");
        assert!(!log.contains("runFailed"), "{context}");
        assert!(
            events.iter().all(|event| match event.body.as_ref() {
                Some(event::Body::Payload(payload)) => {
                    !matches!(payload.kind, Some(payload::Kind::TurnResult(_)))
                }
                _ => true,
            }),
            "refreshing turn must not write a TurnResult: {context}"
        );
        assert_eq!(
            gait_acp::last_turn::last_turn_over(&events, &["m1".to_string()]),
            gait_acp::last_turn::LastTurn::Unserved(None),
            "{context}"
        );
        assert_eq!(
            self.proxy.connections.load(Ordering::SeqCst),
            1,
            "{context}"
        );
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if let Some(pid) = self.brain_pid {
            let still_brain = match fs::read(format!("/proc/{pid}/cmdline")) {
                Ok(cmdline) => String::from_utf8_lossy(&cmdline).contains("mock_brain_acp"),
                Err(_) => false,
            };
            if still_brain {
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
        if self.child.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

struct ClientIo {
    stdin: ChildStdin,
    lines: Receiver<String>,
}

fn frame(signal: &Signal) -> Vec<u8> {
    let body = signal.encode_to_vec();
    let mut frame = vec![1u8];
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn b_clarify_frames() -> Vec<u8> {
    let item = gait_core::proto::gait::log::v1::ClarifyItem {
        id: "c1".into(),
        content: "which db?".into(),
        why: "needed".into(),
        kind: gait_core::proto::gait::log::v1::ClarifyKind::Is as i32,
        options: vec![],
    };
    let clarify = gait_core::proto::events::clarify(&[item]);
    let append = Signal {
        corr_id: 0,
        body: Some(signal::Body::Append(Append {
            event: Some(gait_core::proto::envelope::mint(
                clarify,
                None,
                gait_core::proto::envelope::EventScope::Step {
                    run: 0,
                    turn: 0,
                    step: 0,
                },
            )),
        })),
    };
    let terminated = Signal {
        corr_id: 0,
        body: Some(signal::Body::Terminated(Terminated {
            turn: Some(gait_proto::gait::sandbox::v1::FinalizedTurn {
                outcome: gait_proto::gait::sandbox::v1::FinalizedTurnOutcome::Clarify as i32,
                message: "ok".into(),
                ..Default::default()
            }),
            failed: false,
        })),
    };
    [frame(&append), frame(&terminated)].concat()
}

fn b_cancelled_on_term_frames() -> Vec<u8> {
    let append = Signal {
        corr_id: 0,
        body: Some(signal::Body::Append(Append {
            event: Some(gait_core::proto::envelope::mint(
                gait_core::proto::events::cancellation_signal(None),
                None,
                gait_core::proto::envelope::EventScope::Step {
                    run: 0,
                    turn: 0,
                    step: 0,
                },
            )),
        })),
    };
    let terminated = Signal {
        corr_id: 0,
        body: Some(signal::Body::Terminated(Terminated {
            turn: Some(gait_proto::gait::sandbox::v1::FinalizedTurn {
                outcome: gait_proto::gait::sandbox::v1::FinalizedTurnOutcome::Cancelled as i32,
                message: "cancelled".into(),
                ..Default::default()
            }),
            failed: false,
        })),
    };
    [frame(&append), frame(&terminated)].concat()
}

fn b_tool_frames() -> (Vec<u8>, Vec<u8>) {
    let impulse = Impulse {
        tool: "write".into(),
        args: Some(
            serde_json::from_value(serde_json::json!({
                "file_path": "new.txt",
                "content": "made\n"
            }))
            .unwrap(),
        ),
        output_capture_mode: OutputCaptureMode::Returned as i32,
        ..Default::default()
    };
    let tool = Signal {
        corr_id: 1,
        body: Some(signal::Body::Impulse(impulse)),
    };
    let ending = [
        frame(&Signal {
            corr_id: 0,
            body: Some(signal::Body::Append(Append {
                event: Some(gait_core::proto::envelope::mint(
                    gait_core::proto::events::assistant_text("done".into()),
                    None,
                    gait_core::proto::envelope::EventScope::Step {
                        run: 0,
                        turn: 0,
                        step: 0,
                    },
                )),
            })),
        }),
        frame(&Signal {
            corr_id: 0,
            body: Some(signal::Body::Terminated(Terminated {
                turn: Some(gait_proto::gait::sandbox::v1::FinalizedTurn {
                    outcome: gait_proto::gait::sandbox::v1::FinalizedTurnOutcome::TextDone as i32,
                    message: r#"{"done":{"message":"ok"}}"#.into(),
                    ..Default::default()
                }),
                failed: false,
            })),
        }),
    ]
    .concat();
    (frame(&tool), ending)
}

fn next_stdout_line(
    lines: &Receiver<String>,
    deadline: Instant,
    waiting_for: &str,
    stderr: &Path,
) -> String {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{waiting_for} did not arrive before the deadline; stderr: {}",
                fs::read_to_string(stderr).unwrap_or_default()
            );
        }
        match lines.recv_timeout(remaining.min(Duration::from_millis(100))) {
            Ok(line) => return line,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!(
                "stdout disconnected while waiting for {waiting_for}; stderr: {}",
                fs::read_to_string(stderr).unwrap_or_default()
            ),
        }
    }
}

fn start_client_impl(run: &mut Run, fs_capability: bool) -> ClientIo {
    let stdin = run.child.stdin.take().unwrap();
    let stdout = run.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let mut client = ClientIo { stdin, lines: rx };
    let initialize = if fs_capability {
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"elicitation":{"form":{}},"fs":{"readTextFile":true,"writeTextFile":true}}}}"#
    } else {
        r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"elicitation":{"form":{}}}}}"#
    };
    writeln!(client.stdin, "{initialize}").unwrap();
    client.stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let line = next_stdout_line(&client.lines, deadline, "initialize", &run.stderr);
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("id") == Some(&serde_json::json!(0)) {
            break;
        }
    }
    client
}

fn start_client(run: &mut Run) -> ClientIo {
    start_client_impl(run, false)
}

fn start_client_with_fs(run: &mut Run) -> ClientIo {
    start_client_impl(run, true)
}

fn new_session(run: &Run, client: &mut ClientIo, id: i64, repo: &Path) -> String {
    writeln!(
        client.stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": {"cwd": repo, "mcpServers": []}
        })
    )
    .unwrap();
    client.stdin.flush().unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let line = next_stdout_line(&client.lines, deadline, "session/new", &run.stderr);
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value.get("id") == Some(&serde_json::json!(id)) {
            return value["result"]["sessionId"].as_str().unwrap().to_owned();
        }
    }
}

fn prompt(
    run: &Run,
    client: &mut ClientIo,
    id: i64,
    session: &str,
    message_id: &str,
    sequence: u64,
) {
    let meta = run
        .fixture
        .meta(&format!("d{message_id}"), sequence, message_id);
    writeln!(
        client.stdin,
        "{}",
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": session,
                "prompt": [{"type": "text", "text": "hi"}],
                "_meta": meta,
            }
        })
    )
    .unwrap();
    client.stdin.flush().unwrap();
}

fn start_a_sign_in_refresh(run: &mut Run, client: &mut ClientIo) -> String {
    let session_id = new_session(run, client, 1, &run.repo);
    prompt(run, client, 2, &session_id, "m1", 2);
    assert!(
        run.proxy
            .arrived
            .recv_timeout(Duration::from_secs(60))
            .is_ok(),
        "refresh request did not arrive; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    session_id
}

fn wait_for_message_value(client: &ClientIo, method: &str, stderr: &Path) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let line = next_stdout_line(&client.lines, deadline, method, stderr);
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("method").and_then(Value::as_str) == Some(method) {
            return value;
        }
    }
}

fn wait_for_message(client: &ClientIo, method: &str, stderr: &Path) {
    let _ = wait_for_message_value(client, method, stderr);
}

fn finish_held_exit(run: &mut Run, client: ClientIo, session_a: &str, session_b: &str) {
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(2));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited while the refresh request was in flight; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    assert!(!run.gait_b.join("mock_feedback").exists());
    run.proxy.release.send(()).unwrap();
    let ClientIo { stdin, lines } = client;
    drop(stdin);
    run.finish_refresh(session_a);
    assert_held_exit_did_no_file_work(run, &lines, session_b);
}

fn assert_b_has_no_cancel(gait_b: &Path, session_b: &str) {
    let path = gait_state::session::live::log_path(gait_b, session_b);
    let log = fs::read_to_string(&path).unwrap();
    let events = read_events(&path).unwrap();
    for event in events {
        let Some(event::Body::Payload(payload)) = event.body else {
            continue;
        };
        match payload.kind {
            Some(payload::Kind::CancellationSignal(_)) => {
                panic!("B recorded a CancellationSignal: {log}");
            }
            Some(payload::Kind::TurnResult(result)) => {
                assert!(
                    !matches!(result.outcome, Some(turn_result::Outcome::Cancelled(_))),
                    "B recorded a cancelled TurnResult: {log}"
                );
            }
            _ => {}
        }
    }
    assert!(!log.contains("cancellationSignal"), "{log}");
    assert!(!log.contains("runCancelled"), "{log}");
}

fn assert_held_exit_did_no_file_work(run: &Run, lines: &Receiver<String>, session_b: &str) {
    loop {
        match lines.recv_timeout(Duration::from_secs(10)) {
            Ok(line) => {
                let value: Value = serde_json::from_str(&line).unwrap();
                if value
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| method.starts_with("fs/"))
                {
                    panic!("held exit sent a file request: {line}");
                }
                assert_ne!(
                    value.get("id"),
                    Some(&serde_json::json!(11)),
                    "held exit completed B's request: {line}"
                );
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => panic!("client stdout did not close"),
        }
    }
    assert!(
        !run.gait_b.join("mock_feedback").exists(),
        "mock feedback was written"
    );
    let path = gait_state::session::live::log_path(&run.gait_b, session_b);
    let events = read_events(&path).unwrap();
    assert!(
        events.iter().all(|event| !matches!(
            event.body.as_ref(),
            Some(event::Body::Payload(payload))
                if matches!(payload.kind, Some(payload::Kind::TurnResult(_)))
        )),
        "B recorded a TurnResult"
    );
    assert_eq!(
        gait_acp::last_turn::last_turn_over(&events, &["m2".to_string()]),
        gait_acp::last_turn::LastTurn::Unserved(None)
    );
    assert_b_has_no_cancel(&run.gait_b, session_b);
}

fn wait_for_mock_pid(run: &mut Run) {
    let pid_path = run.gait_b.join("mock_pid");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pid_path.exists() {
        assert!(Instant::now() < deadline, "mock brain did not start");
        thread::sleep(Duration::from_millis(50));
    }
    run.brain_pid = Some(
        fs::read_to_string(pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    );
}

fn install_tool_fixture(run: &Run) {
    let (tool, ending) = b_tool_frames();
    fs::write(run.gait_b.join("mock_tool_after_stop"), "").unwrap();
    fs::write(run.gait_b.join("mock_tool.bin"), tool).unwrap();
    fs::write(run.gait_b.join("mock_frames_after_tool.bin"), ending).unwrap();
}

#[test]
#[serial]
fn a_held_exit_sends_no_file_request_for_a_later_tool() {
    let mut run = Run::start_with_b(Some(Vec::new()), None);
    install_tool_fixture(&run);
    let mut client = start_client_with_fs(&mut run);
    let session_b = new_session(&run, &mut client, 10, &run.repo_b);
    prompt(&run, &mut client, 11, &session_b, "m2", 1);
    wait_for_mock_pid(&mut run);
    let session_a = start_a_sign_in_refresh(&mut run, &mut client);
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(2));
    fs::write(run.gait_b.join("mock_go"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !run.gait_b.join("mock_feedback").exists()
        && !fs::read_dir(&run.tool_tmp).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("gait-hand-")
        })
    {
        assert!(
            Instant::now() < deadline,
            "tool did not reach file path; stderr: {}",
            fs::read_to_string(&run.stderr).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(100));
    }
    thread::sleep(Duration::from_secs(2));
    finish_held_exit(&mut run, client, &session_a, &session_b);
}

#[test]
#[serial]
fn a_held_exit_reports_no_failure_for_a_read_in_flight() {
    let mut run = Run::start_with_b(Some(Vec::new()), None);
    install_tool_fixture(&run);
    fs::write(run.gait_b.join("mock_go"), "").unwrap();
    let mut client = start_client_with_fs(&mut run);
    let session_b = new_session(&run, &mut client, 10, &run.repo_b);
    prompt(&run, &mut client, 11, &session_b, "m2", 1);
    wait_for_message(&client, "fs/read_text_file", &run.stderr);
    wait_for_mock_pid(&mut run);
    let session_a = start_a_sign_in_refresh(&mut run, &mut client);
    finish_held_exit(&mut run, client, &session_a, &session_b);
}

#[test]
#[serial]
fn a_held_exit_reports_no_failure_for_a_write_in_flight() {
    let mut run = Run::start_with_b(Some(Vec::new()), None);
    install_tool_fixture(&run);
    fs::write(run.gait_b.join("mock_go"), "").unwrap();
    let mut client = start_client_with_fs(&mut run);
    let session_b = new_session(&run, &mut client, 10, &run.repo_b);
    prompt(&run, &mut client, 11, &session_b, "m2", 1);
    let read = wait_for_message_value(&client, "fs/read_text_file", &run.stderr);
    writeln!(
        client.stdin,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":read["id"],"error":{"code":-32002,"message":"missing"}})
    )
    .unwrap();
    client.stdin.flush().unwrap();
    wait_for_message(&client, "fs/write_text_file", &run.stderr);
    wait_for_mock_pid(&mut run);
    let session_a = start_a_sign_in_refresh(&mut run, &mut client);
    finish_held_exit(&mut run, client, &session_a, &session_b);
}

#[test]
#[serial]
fn a_signal_during_a_sign_in_refresh_waits_for_it() {
    let mut run = Run::start();
    let mut client = start_client(&mut run);
    let session_id = start_a_sign_in_refresh(&mut run, &mut client);
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(2));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited while the refresh request was in flight; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    run.proxy.release.send(()).unwrap();
    drop(client);
    run.finish_refresh(&session_id);
}

#[test]
#[serial]
fn a_signal_cancels_no_turn_waiting_on_the_client() {
    // Check that the second session's turn, waiting on the client, records no
    // cancel while the refresh is settling.
    let mut run = Run::start_with_b(Some(b_clarify_frames()), None);
    let mut client = start_client(&mut run);
    let session_b = new_session(&run, &mut client, 1, &run.repo_b);
    prompt(&run, &mut client, 2, &session_b, "m2", 1);
    wait_for_message(&client, "elicitation/create", &run.stderr);
    let session_id = start_a_sign_in_refresh(&mut run, &mut client);
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(2));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited while the refresh request was in flight; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    run.proxy.release.send(()).unwrap();
    drop(client);
    run.finish_refresh(&session_id);
    assert_b_has_no_cancel(&run.gait_b, &session_b);
}

#[test]
#[serial]
fn a_signalled_brain_during_the_refresh_wait_records_no_cancel() {
    // Check that the second session's turn, waiting on a signalled brain,
    // records no cancel while the refresh is settling.
    let mut run = Run::start_with_b(Some(Vec::new()), Some(b_cancelled_on_term_frames()));
    let mut client = start_client(&mut run);
    let session_b = new_session(&run, &mut client, 1, &run.repo_b);
    prompt(&run, &mut client, 2, &session_b, "m2", 1);
    let pid_path = run.gait_b.join("mock_pid");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pid_path.exists() {
        assert!(Instant::now() < deadline, "mock brain did not start");
        thread::sleep(Duration::from_millis(50));
    }
    let brain_pid: i32 = fs::read_to_string(&pid_path)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    run.brain_pid = Some(brain_pid);
    let session_id = start_a_sign_in_refresh(&mut run, &mut client);
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
        thread::sleep(Duration::from_millis(300));
        libc::kill(brain_pid, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(2));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited while the refresh request was in flight; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
    run.proxy.release.send(()).unwrap();
    drop(client);
    run.finish_refresh(&session_id);
    assert_b_has_no_cancel(&run.gait_b, &session_b);
}

#[test]
#[serial]
fn the_settle_limit_does_not_drop_a_sign_in_refresh() {
    let mut run = Run::start();
    let mut client = start_client(&mut run);
    let session_id = start_a_sign_in_refresh(&mut run, &mut client);
    let mut stdin = client.stdin;
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":3,"method":"session/close","params":{{"sessionId":"{}"}}}}"#,
        session_id
    )
    .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(500));
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_secs(12));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited at its settle limit while the refresh request was in flight"
    );
    run.proxy.release.send(()).unwrap();
    let released = Instant::now();
    drop(stdin);
    run.finish(&session_id);
    assert!(
        released.elapsed() < Duration::from_secs(5),
        "gait-acp did not exit within five seconds of releasing the refresh proxy"
    );
}

#[test]
#[serial]
fn a_cancel_just_before_the_signal_is_recorded() {
    let mut run = Run::start();
    let mut client = start_client(&mut run);
    let session_id = start_a_sign_in_refresh(&mut run, &mut client);
    let mut stdin = client.stdin;
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"session/cancel","params":{{"sessionId":"{}"}}}}"#,
        session_id
    )
    .unwrap();
    stdin.flush().unwrap();
    thread::sleep(Duration::from_millis(200));
    unsafe {
        libc::kill(run.child.id() as i32, libc::SIGTERM);
    }
    thread::sleep(Duration::from_millis(200));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait-acp exited before the held refresh was released"
    );
    run.proxy.release.send(()).unwrap();
    let released = Instant::now();
    drop(stdin);
    run.finish(&session_id);
    assert!(
        released.elapsed() < Duration::from_millis(1200),
        "gait-acp did not exit within 1200 ms of releasing the refresh proxy"
    );
}

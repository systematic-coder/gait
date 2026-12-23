#![cfg(unix)]

use std::fs::{self, File};
use std::io::Read;
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gait_auth::signin::{SignInSecret, SignInTokens};
use gait_auth::SubscriptionCredential;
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

struct Run {
    _tmp: tempfile::TempDir,
    gd: PathBuf,
    child: Child,
    stdout: PathBuf,
    stderr: PathBuf,
    proxy: Proxy,
}

impl Run {
    fn start() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let gait_home = tmp.path().join("gait-home");
        let gd = tmp.path().join("gd");
        let code = tmp.path().join("code");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&gait_home).unwrap();
        fs::create_dir_all(&gd).unwrap();
        fs::create_dir_all(&code).unwrap();
        fs::set_permissions(&gait_home, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&gd, fs::Permissions::from_mode(0o700)).unwrap();
        let mut init = Command::new("git");
        remove_inherited_env(&mut init);
        let init_status = init
            .args(["init", "-q"])
            .current_dir(&code)
            .env("HOME", &home)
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
            .current_dir(&code)
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("XDG_CONFIG_HOME")
            .status()
            .unwrap();
        assert!(
            commit_status.success(),
            "git commit failed: {commit_status}"
        );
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
        let base = |cmd: &mut Command| {
            remove_inherited_env(cmd);
            cmd.env("HOME", &home)
                .env("GAIT_HOME", &gait_home)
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
                .env_remove("GAIT_IDENTITY_DIR")
                .env_remove("GAIT_BRAIN_EXE");
        };
        let mut init = Command::new(env!("CARGO_BIN_EXE_gait"));
        base(&mut init);
        assert!(init
            .args(["--gait-dir", gd.to_str().unwrap(), "init"])
            .status()
            .unwrap()
            .success());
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
                "openai-signin/gpt-test",
                "--compaction-threshold-tokens",
                "100000"
            ])
            .status()
            .unwrap()
            .success());
        let stdout = tmp.path().join("stdout");
        let stderr = tmp.path().join("stderr");
        let mut run = Command::new(env!("CARGO_BIN_EXE_gait"));
        base(&mut run);
        let child = run
            .args([
                "--gait-dir",
                gd.to_str().unwrap(),
                "--codebase",
                code.to_str().unwrap(),
                "--auto-approve",
                "--inference",
                "fake",
                "say hi",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::from(File::create(&stdout).unwrap()))
            .stderr(Stdio::from(File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        Self {
            _tmp: tmp,
            gd,
            child,
            stdout,
            stderr,
            proxy,
        }
    }

    fn signal(&self) {
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGINT);
        }
    }

    fn finish(mut self, result_expected: bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "gait did not exit; stderr: {}",
                fs::read_to_string(&self.stderr).unwrap_or_default()
            );
            thread::sleep(Duration::from_millis(100));
        };
        let mut found = None;
        let mut stack = vec![self.gd.join(".active")];
        while let Some(path) = stack.pop() {
            for entry in fs::read_dir(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())) {
                let path = entry.unwrap().path();
                if path.file_name().is_some_and(|n| n == "log.jsonl") {
                    found = Some(path);
                    break;
                }
                if path.is_dir() {
                    stack.push(path);
                }
            }
            if found.is_some() {
                break;
            }
        }
        let stderr = fs::read_to_string(&self.stderr).unwrap();
        let log = fs::read_to_string(found.unwrap_or_else(|| panic!("no log; stderr: {stderr}")))
            .unwrap();
        let context = format!("stderr:\n{stderr}\nlog:\n{log}");
        assert_eq!(status.code(), Some(0), "{context}");
        assert!(log.contains("cancellationSignal"), "{context}");
        assert!(log.contains("runCancelled"), "{context}");
        assert!(!log.contains("runFailed"), "{context}");
        let stdout = fs::read_to_string(&self.stdout).unwrap();
        let stdout_lines: Vec<_> = stdout.lines().collect();
        if result_expected {
            assert_eq!(stdout_lines.len(), 2, "stdout: {stdout}\n{context}");
            assert!(
                stdout_lines[0].contains("sessionId") || stdout_lines[0].contains("session_id"),
                "stdout: {stdout}\n{context}"
            );
            assert!(
                stdout_lines[1].contains("cancelled"),
                "stdout: {stdout}\n{context}"
            );
        } else {
            assert_eq!(stdout_lines.len(), 1, "stdout: {stdout}\n{context}");
            assert!(
                stdout_lines[0].contains("sessionId") || stdout_lines[0].contains("session_id"),
                "stdout: {stdout}\n{context}"
            );
        }
        assert_eq!(
            self.proxy.connections.load(Ordering::SeqCst),
            1,
            "{context}"
        );
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

fn wait_for_request(run: &Run) {
    assert!(
        run.proxy
            .arrived
            .recv_timeout(Duration::from_secs(60))
            .is_ok(),
        "refresh request did not arrive; stderr: {}",
        fs::read_to_string(&run.stderr).unwrap_or_default()
    );
}

#[test]
#[serial]
fn a_stop_during_a_sign_in_refresh_waits_for_it() {
    let mut run = Run::start();
    wait_for_request(&run);
    run.signal();
    thread::sleep(Duration::from_secs(5));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait exited while the refresh request was in flight"
    );
    run.proxy.release.send(()).unwrap();
    run.finish(true);
}

#[test]
#[serial]
fn a_second_stop_during_a_sign_in_refresh_waits_for_it() {
    let mut run = Run::start();
    wait_for_request(&run);
    run.signal();
    thread::sleep(Duration::from_millis(300));
    run.signal();
    thread::sleep(Duration::from_secs(3));
    assert!(
        run.child.try_wait().unwrap().is_none(),
        "gait exited while the refresh request was in flight"
    );
    run.proxy.release.send(()).unwrap();
    run.finish(false);
}

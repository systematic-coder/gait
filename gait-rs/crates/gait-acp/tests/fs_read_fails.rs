#![cfg(unix)]

use gait_proto::gait::sandbox::v1::{
    Append, Impulse, OutputCaptureMode, Signal, Terminated, signal,
};
use prost::Message;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

fn frame(signal: Signal) -> Vec<u8> {
    let bytes = signal.encode_to_vec();
    let mut out = vec![1];
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&bytes);
    out
}

fn append(body: gait_core::proto::gait::log::v1::event::Body) -> Signal {
    Signal {
        corr_id: 0,
        body: Some(signal::Body::Append(Append {
            event: Some(gait_core::proto::envelope::mint(
                body,
                None,
                gait_core::proto::envelope::EventScope::Step {
                    run: 0,
                    turn: 0,
                    step: 0,
                },
            )),
        })),
    }
}

fn terminated() -> Signal {
    Signal {
        corr_id: 0,
        body: Some(signal::Body::Terminated(Terminated {
            turn: Some(gait_core::proto::gait::sandbox::v1::FinalizedTurn {
                outcome: gait_core::proto::gait::sandbox::v1::FinalizedTurnOutcome::TextDone as i32,
                message: r#"{"done":{"message":"ok"}}"#.into(),
                ..Default::default()
            }),
            failed: false,
        })),
    }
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

struct Run {
    _tmp: Option<tempfile::TempDir>,
    gait_dir: PathBuf,
    repo: PathBuf,
    child: Option<Child>,
    stdin: ChildStdin,
    lines: Receiver<String>,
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
    fn new(tool: &str, args: Value) -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let gait_dir = tmp.path().join("gait");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&gait_dir).unwrap();
        fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        fs::set_permissions(
            &gait_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        git_repo(&gait_dir, &home);
        git_repo(&repo, &home);
        fs::write(repo.join("a.txt"), "local\n").unwrap();
        fs::write(
            repo.join(".gaitref"),
            format!("gaitdir: {}\n", gait_dir.display()),
        )
        .unwrap();
        fs::create_dir_all(gait_dir.join("inferences/mock")).unwrap();
        fs::write(
            gait_dir.join("inferences/mock/inference.textproto"),
            "model: \"mock/model\"\ncompaction_threshold_tokens: 128000\n",
        )
        .unwrap();
        fs::write(gait_dir.join("gait.jsonc"), r#"{ "inference": "mock" }"#).unwrap();
        fs::write(gait_dir.join("mock_tool_after_stop"), "").unwrap();

        let impulse = Impulse {
            tool: tool.into(),
            args: Some(serde_json::from_value(args).unwrap()),
            output_capture_mode: OutputCaptureMode::Returned as i32,
            ..Default::default()
        };
        fs::write(
            gait_dir.join("mock_tool.bin"),
            frame(Signal {
                corr_id: 1,
                body: Some(signal::Body::Impulse(impulse)),
            }),
        )
        .unwrap();
        let mut ending = Vec::new();
        ending.extend(frame(append(gait_core::proto::events::assistant_text(
            "done".into(),
        ))));
        ending.extend(frame(terminated()));
        fs::write(gait_dir.join("mock_frames_after_tool.bin"), ending).unwrap();

        let stderr = tmp.path().join("stderr");
        let mut command = Command::new(env!("CARGO_BIN_EXE_gait-acp"));
        for name in [
            "GAIT_DIR",
            "GAIT_IDENTITY_DIR",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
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
        let child = command
            .env("HOME", &home)
            .env("GAIT_HOME", &home)
            .env("GAIT_BRAIN_EXE", env!("CARGO_BIN_EXE_mock_brain_acp"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(std::fs::File::create(&stderr).unwrap()))
            .process_group(0)
            .spawn()
            .unwrap();
        let mut child = child;
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        Self {
            _tmp: Some(tmp),
            gait_dir,
            repo,
            child: Some(child),
            stdin,
            lines,
            stderr,
        }
    }

    fn send(&mut self, value: Value) {
        writeln!(self.stdin, "{value}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn run(mut self, read: Read) -> Outcome {
        self.send(json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":true,"writeTextFile":true}}}}));
        self.request_result(0, "initialize");
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":self.repo,"mcpServers":[]}}));
        let sid = self.request_result(1, "session/new")["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
        self.send(json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":[{"type":"text","text":"go"}]}}));
        fs::write(self.gait_dir.join("mock_go"), "").unwrap();
        let mut requests = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut prompt = Value::Null;
        let mut feedback_since = None;
        while Instant::now() < deadline {
            let line = match self.lines.recv_timeout(Duration::from_millis(200)) {
                Ok(x) => x,
                Err(RecvTimeoutError::Timeout) => {
                    if self.gait_dir.join("mock_feedback").exists() {
                        let since = *feedback_since.get_or_insert_with(Instant::now);
                        if !prompt.is_null() && since.elapsed() >= Duration::from_millis(500) {
                            break;
                        }
                    }
                    continue;
                }
                Err(_) => break,
            };
            let value: Value = serde_json::from_str(&line).unwrap();
            if value.get("method").and_then(Value::as_str) == Some("fs/read_text_file") {
                requests.push(value.clone());
                match read {
                    Read::Content(content) => self.send(json!({"jsonrpc":"2.0","id":value["id"],"result":{"content":content}})),
                    Read::Error(code) => self.send(json!({"jsonrpc":"2.0","id":value["id"],"error":{"code":code,"message":"test read failure"}})),
                }
            } else if value.get("method").and_then(Value::as_str) == Some("fs/write_text_file") {
                requests.push(value.clone());
                self.send(json!({"jsonrpc":"2.0","id":value["id"],"result":{}}));
            } else if value.get("id") == Some(&json!(2)) {
                prompt = value;
            }
        }
        assert!(
            !prompt.is_null(),
            "prompt timed out; stderr: {}",
            fs::read_to_string(&self.stderr).unwrap_or_default()
        );
        let feedback = self.wait_feedback();
        let stderr = fs::read_to_string(&self.stderr).unwrap_or_default();
        let stop_reason = prompt["result"]["stopReason"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        assert_eq!(stop_reason, "end_turn");
        if let Some(mut child) = self.child.take() {
            unsafe {
                libc::kill(-(child.id() as i32), libc::SIGKILL);
            }
            let _ = child.wait();
        }
        Outcome {
            requests,
            feedback,
            stderr,
            repo: self.repo.clone(),
            _tmp: self._tmp.take().unwrap(),
        }
    }

    fn request_result(&self, id: i32, what: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            match self.lines.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    if v.get("id") == Some(&json!(id)) {
                        return v["result"].clone();
                    }
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            }
        }
        panic!(
            "{what} timed out; stderr: {}",
            fs::read_to_string(&self.stderr).unwrap_or_default()
        );
    }

    fn wait_feedback(&self) -> String {
        let path = self.gait_dir.join("mock_feedback");
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(text) = fs::read_to_string(&path) {
                return text;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "mock feedback missing; stderr: {}",
            fs::read_to_string(&self.stderr).unwrap_or_default()
        );
    }
}

struct Outcome {
    requests: Vec<Value>,
    feedback: String,
    stderr: String,
    repo: PathBuf,
    _tmp: tempfile::TempDir,
}

#[derive(Clone, Copy)]
enum Read {
    Content(&'static str),
    Error(i32),
}

fn read_count(out: &Outcome) -> usize {
    out.requests
        .iter()
        .filter(|r| r["method"] == "fs/read_text_file")
        .count()
}

#[test]
fn a_file_the_client_reports_as_not_found_is_created() {
    let out = Run::new("write", json!({"file_path":"new.txt","content":"made\n"}))
        .run(Read::Error(-32002));
    assert_eq!(read_count(&out), 1);
    let writes: Vec<_> = out
        .requests
        .iter()
        .filter(|r| r["method"] == "fs/write_text_file")
        .collect();
    assert_eq!(
        writes.len(),
        1,
        "requests: {:#?} feedback: {}",
        out.requests,
        out.feedback
    );
    assert_eq!(writes[0]["params"]["content"], "made\n");
    assert!(!out.feedback.contains("fs delegate"));
    assert!(!out.repo.join("new.txt").exists());
    assert_eq!(
        fs::read_to_string(out.repo.join("a.txt")).unwrap(),
        "local\n"
    );
}

#[test]
fn the_clients_not_found_wins_over_a_local_file() {
    let out =
        Run::new("write", json!({"file_path":"a.txt","content":"made\n"})).run(Read::Error(-32002));
    assert_eq!(read_count(&out), 1);
    let writes: Vec<_> = out
        .requests
        .iter()
        .filter(|r| r["method"] == "fs/write_text_file")
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["params"]["content"], "made\n");
    assert!(!out.feedback.contains("fs delegate"));
    assert_eq!(
        fs::read_to_string(out.repo.join("a.txt")).unwrap(),
        "local\n"
    );
}

#[test]
fn a_read_that_fails_with_internal_error_sends_no_write() {
    let out = Run::new("write", json!({"file_path":"a.txt","content":"clobber\n"}))
        .run(Read::Error(-32603));
    assert_eq!(read_count(&out), 1);
    assert!(
        out.requests
            .iter()
            .all(|r| r["method"] != "fs/write_text_file")
    );
    assert!(
        out.feedback.contains("fs delegate read failed"),
        "feedback: {} requests: {:#?} stderr: {}",
        out.feedback,
        out.requests,
        out.stderr
    );
    assert_eq!(
        fs::read_to_string(out.repo.join("a.txt")).unwrap(),
        "local\n"
    );
}

#[test]
fn a_read_that_fails_with_invalid_params_sends_no_write() {
    let out = Run::new("write", json!({"file_path":"a.txt","content":"clobber\n"}))
        .run(Read::Error(-32602));
    assert_eq!(read_count(&out), 1);
    assert!(
        out.requests
            .iter()
            .all(|r| r["method"] != "fs/write_text_file")
    );
    assert!(
        out.feedback.contains("fs delegate read failed"),
        "feedback: {} stderr: {}",
        out.feedback,
        out.stderr
    );
    assert_eq!(
        fs::read_to_string(out.repo.join("a.txt")).unwrap(),
        "local\n"
    );
}

#[test]
fn a_patch_after_a_failed_read_sends_no_write() {
    let out = Run::new(
        "apply_patch",
        json!({"patch":"*** Begin Patch\n*** Add File: added.txt\n+added\n*** End Patch"}),
    )
    .run(Read::Error(-32603));
    assert_eq!(read_count(&out), 1);
    assert!(
        out.requests
            .iter()
            .all(|r| r["method"] != "fs/write_text_file")
    );
    assert!(
        out.feedback.contains("fs delegate read failed"),
        "feedback: {} stderr: {}",
        out.feedback,
        out.stderr
    );
    assert!(!out.repo.join("added.txt").exists());
}

#[test]
fn an_existing_file_that_reads_fine_is_still_edited() {
    let out = Run::new(
        "apply_patch",
        json!({"patch":"*** Begin Patch\n*** Update File: a.txt\n@@\n-old line\n+new line\n*** End Patch"}),
    )
    .run(Read::Content("old line\n"));
    assert_eq!(read_count(&out), 1);
    let writes: Vec<_> = out
        .requests
        .iter()
        .filter(|r| r["method"] == "fs/write_text_file")
        .collect();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0]["params"]["content"], "new line\n");
    assert!(
        writes[0]["params"]["path"]
            .as_str()
            .unwrap()
            .ends_with("a.txt")
    );
    assert!(!out.feedback.contains("fs delegate"));
    assert_eq!(
        fs::read_to_string(out.repo.join("a.txt")).unwrap(),
        "local\n"
    );
}

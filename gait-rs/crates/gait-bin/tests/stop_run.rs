#![cfg(unix)]

use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serial_test::serial;

#[derive(Clone, Copy)]
enum Mode {
    NoHeaders,
    Stream,
}

struct FakeModel {
    port: u16,
    arrived: Receiver<()>,
}

impl FakeModel {
    fn start(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut streams = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 4096];
                let header_end = loop {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break request.len();
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() < header_end + length {
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..n]);
                }
                match mode {
                    Mode::NoHeaders => {}
                    Mode::Stream => {
                        write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").unwrap();
                        write!(stream, "data: {{\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"fake\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"partial-reply\"}},\"finish_reason\":null}}]}}\n\n").unwrap();
                        stream.flush().unwrap();
                    }
                }
                tx.send(()).unwrap();
                streams.push(stream);
            }
        });
        Self { port, arrived: rx }
    }
}

struct Run {
    _tmp: tempfile::TempDir,
    gd: PathBuf,
    child: Child,
    stderr: PathBuf,
    stdout: PathBuf,
    _model: FakeModel,
}

struct Finished {
    code: Option<i32>,
    log: String,
    stderr: String,
    stdout: String,
}

impl Run {
    fn start(mode: Mode) -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let code = tmp.path().join("code");
        let gd = tmp.path().join("gd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&code).unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&code)
            .status()
            .unwrap();
        Command::new("git")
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
            .status()
            .unwrap();
        let model = FakeModel::start(mode);
        let base_env = |cmd: &mut Command| {
            cmd.env("HOME", &home)
                .env_remove("GAIT_DIR")
                .env_remove("GAIT_IDENTITY_DIR")
                .env_remove("GAIT_HOME")
                .env_remove("GAIT_BRAIN_EXE")
                .env_remove("GAIT_PROCESS_EXE");
        };
        let mut init = Command::new(env!("CARGO_BIN_EXE_gait"));
        base_env(&mut init);
        assert!(init
            .args(["--gait-dir", gd.to_str().unwrap(), "init"])
            .status()
            .unwrap()
            .success());
        let mut add = Command::new(env!("CARGO_BIN_EXE_gait"));
        base_env(&mut add);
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
        fs::write(
            gd.join("gait.jsonc"),
            super::subagent_run::providers_config(model.port),
        )
        .unwrap();
        let stderr = tmp.path().join("stderr");
        let stdout = tmp.path().join("stdout");
        let mut run = Command::new(env!("CARGO_BIN_EXE_gait"));
        base_env(&mut run);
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
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if model
                .arrived
                .recv_timeout(Duration::from_millis(100))
                .is_ok()
            {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "model request did not arrive: {}",
            fs::read_to_string(&stderr).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(500));
        Self {
            _tmp: tmp,
            gd,
            child,
            stderr,
            stdout,
            _model: model,
        }
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn finish(mut self) -> Finished {
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "gait did not exit within 60s");
            thread::sleep(Duration::from_millis(100));
        };
        let mut log_path = None;
        let mut stack = vec![self.gd.join(".active")];
        while let Some(path) = stack.pop() {
            for entry in fs::read_dir(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
            {
                let path = entry.unwrap().path();
                if path.file_name().is_some_and(|n| n == "log.jsonl") {
                    log_path = Some(path);
                    break;
                }
                if path.is_dir() {
                    stack.push(path);
                }
            }
            if log_path.is_some() {
                break;
            }
        }
        let stderr = fs::read_to_string(self.stderr.clone()).unwrap();
        let log_path = log_path.unwrap_or_else(|| {
            panic!(
                "no log.jsonl was found under {}/.active; stderr:\n{}",
                self.gd.display(),
                stderr
            )
        });
        Finished {
            code: status.code(),
            log: fs::read_to_string(log_path).unwrap(),
            stderr,
            stdout: fs::read_to_string(self.stdout.clone()).unwrap(),
        }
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

fn assert_recorded_cancel(f: &Finished) {
    let context = || format!("log:\n{}\nstderr:\n{}", f.log, f.stderr);
    assert_eq!(f.code, Some(0), "{}", context());
    for event in ["llmCallCompleted", "cancellationSignal", "runCancelled"] {
        assert!(f.log.contains(event), "missing {event}: {}", context());
    }
    assert!(!f.log.contains("runFailed"), "{}", context());
    assert!(!f.log.contains("\"error\""), "{}", context());
    assert!(
        !f.log.contains("provider cancelled during connect"),
        "{}",
        context()
    );
    assert!(
        !f.stderr.contains("provider cancelled during connect"),
        "{}",
        context()
    );
    assert!(!f.stderr.contains("turn failed"), "{}", context());
}

#[test]
#[serial]
fn a_stop_before_the_provider_answers_is_a_cancel() {
    let run = Run::start(Mode::NoHeaders);
    unsafe {
        libc::kill(run.pid(), libc::SIGTERM);
    }
    let finished = run.finish();
    assert_recorded_cancel(&finished);
}

#[test]
#[serial]
fn a_stop_mid_stream_is_a_cancel() {
    let run = Run::start(Mode::Stream);
    unsafe {
        libc::kill(run.pid(), libc::SIGTERM);
    }
    let finished = run.finish();
    assert_recorded_cancel(&finished);
    assert!(
        finished.stdout.contains("partial-reply") || finished.stderr.contains("partial-reply"),
        "missing streamed reply; stdout:\n{}\nstderr:\n{}",
        finished.stdout,
        finished.stderr
    );
    assert!(
        finished.log.contains("\"hadText\":true"),
        "missing hadText in completion; stdout:\n{}\nstderr:\n{}\nlog:\n{}",
        finished.stdout,
        finished.stderr,
        finished.log,
    );
}

#[cfg(target_os = "linux")]
fn find_brain(parent: i32) -> i32 {
    for entry in fs::read_dir("/proc").unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(after_comm) = stat.rfind(')') else {
            continue;
        };
        let fields: Vec<&str> = stat[after_comm + 1..].split_whitespace().collect();
        if fields.get(1).and_then(|value| value.parse::<i32>().ok()) != Some(parent) {
            continue;
        }
        let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if cmdline
            .split(|byte| *byte == 0)
            .any(|arg| arg == b"__brain")
        {
            return pid;
        }
    }
    panic!("no __brain child found for gait process {parent}");
}

#[test]
#[cfg(target_os = "linux")]
#[serial]
fn ctrl_c_is_a_cancel() {
    let run = Run::start(Mode::Stream);
    unsafe {
        libc::kill(-run.pid(), libc::SIGINT);
    }
    let finished = run.finish();
    assert_recorded_cancel(&finished);
}

#[test]
#[cfg(target_os = "linux")]
#[serial]
fn ctrl_c_that_reaches_the_brain_first_is_a_cancel() {
    let run = Run::start(Mode::Stream);
    let brain = find_brain(run.pid());
    // Ctrl-C signals the whole group at once; this fixes the order in which the
    // brain is the first to act on it.
    let shared_group = unsafe { libc::getpgid(brain) == run.pid() };
    if shared_group {
        eprintln!("ctrl_c_that_reaches_the_brain_first_is_a_cancel: cgroup case");
        unsafe {
            libc::kill(brain, libc::SIGINT);
        }
        thread::sleep(Duration::from_millis(200));
    } else {
        eprintln!("ctrl_c_that_reaches_the_brain_first_is_a_cancel: separate-group case");
    }
    unsafe {
        libc::kill(-run.pid(), libc::SIGINT);
    }
    let finished = run.finish();
    assert_recorded_cancel(&finished);
}

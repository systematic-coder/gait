//! `gait workflow run --lock-file` against the real binary: what a second run
//! says, and that the lock ends with the gait process even when a command of
//! the run outlives it.
#![cfg(unix)]

use std::fs::{File, TryLockError};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use super::closed_pipe::{gait, gait_dir_with_workflow};

/// Kills the gait process, also when the test fails.
pub(super) struct Gait(pub(super) Child);

impl Drop for Gait {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Kills the command that outlives its gait process.
pub(super) struct Leftover(pub(super) libc::pid_t);

impl Drop for Leftover {
    fn drop(&mut self) {
        // SAFETY: kill takes no pointers.
        unsafe { libc::kill(self.0, libc::SIGKILL) };
    }
}

pub(super) fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_held_lock_file_exits_73_and_names_the_holder() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let lock = root.path().join("run.lock");
    std::fs::write(&lock, "4242").unwrap();
    let holder = File::open(&lock).unwrap();
    holder.try_lock().unwrap();

    let path = lock.to_str().unwrap();
    let output = gait(&dir, &["workflow", "run", "--lock-file", path, "w"])
        .env("HOME", root.path())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(73), "{stderr}");
    let expected = format!("[gait] --lock-file {path} is held by another run (pid 4242)");
    assert!(stderr.contains(&expected), "{stderr}");
    assert_eq!(std::fs::read_to_string(&lock).unwrap(), "4242");
}

#[test]
fn killing_gait_frees_the_lock_while_a_command_of_the_run_lives() {
    let root = tempfile::tempdir().unwrap();
    let dir = gait_dir_with_workflow(root.path());
    let lock = root.path().join("run.lock");
    let pid_file = root.path().join("command.pid");
    // `exec` keeps the shell's pid, so the file names the process that stays.
    let script = format!(
        "echo $$ > '{0}.tmp' && mv '{0}.tmp' '{0}' && exec sleep 600",
        pid_file.display()
    );
    std::fs::write(
        dir.join("workflows").join("w.js"),
        format!(
            "await gait.wf.config({{ name: \"w\" }});\nawait gait.wf.shell({{ id: \"s\", script: {} }});\n",
            serde_json::to_string(&script).unwrap()
        ),
    )
    .unwrap();

    let mut run = Gait(
        gait(
            &dir,
            &[
                "workflow",
                "run",
                "--lock-file",
                lock.to_str().unwrap(),
                "w",
            ],
        )
        .env("HOME", root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    );
    wait_until("the run's command", || {
        let exited = run.0.try_wait().unwrap();
        assert!(exited.is_none(), "gait ended early: {exited:?}");
        pid_file.exists()
    });
    let command = Leftover(
        std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
    );

    let other = File::open(&lock).unwrap();
    assert!(matches!(other.try_lock(), Err(TryLockError::WouldBlock)));
    assert_eq!(
        std::fs::read_to_string(&lock).unwrap(),
        run.0.id().to_string()
    );

    // `Child::kill` is SIGKILL.
    run.0.kill().unwrap();
    run.0.wait().unwrap();
    wait_until("the lock to be free", || other.try_lock().is_ok());
    // SAFETY: signal 0 only asks whether the process exists.
    assert_eq!(
        unsafe { libc::kill(command.0, 0) },
        0,
        "the command is gone"
    );
}

use std::collections::HashMap;
use std::path::Path;

use crate::clock::{within, Clock, SystemClock};

/// Run a hook command with a CLEARED environment: only the shared step env
/// (`step::build_shell_env`) is visible. `cwd`, when given, is the hook's
/// working directory.
pub async fn run_hook(
    cmd: &str,
    env_vars: &HashMap<String, String>,
    timeout_ms: u64,
    cwd: Option<&Path>,
) -> (i32, String) {
    run_hook_on(&SystemClock::new(), cmd, env_vars, timeout_ms, cwd).await
}

/// [`run_hook`] with its timeout driven by `clock`.
pub async fn run_hook_on(
    clock: &dyn Clock,
    cmd: &str,
    env_vars: &HashMap<String, String>,
    timeout_ms: u64,
    cwd: Option<&Path>,
) -> (i32, String) {
    let mut command = tokio::process::Command::new("sh");
    command.arg("-c").arg(cmd).env_clear().envs(env_vars);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    // Without this, a timed-out hook's `sh` (and whatever it spawned) leaks as
    // an orphan on drop — same fix as exec_shell.rs's finding #4 kill_on_drop.
    command.kill_on_drop(true);

    let result = within(clock, timeout_ms, command.output()).await;

    match result {
        Some(Ok(o)) => {
            let exit = o.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&o.stdout).to_string();
            let stderr = String::from_utf8_lossy(&o.stderr).to_string();
            let out = if stderr.is_empty() {
                stdout
            } else {
                format!("{}{}", stdout, stderr)
            };
            (exit, out)
        }
        Some(Err(_)) => (-1, String::new()),
        None => (-1, format!("hook timed out after {}ms", timeout_ms)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hook_runs_and_returns_exit() {
        let (exit, out) = run_hook("echo hello", &Default::default(), 5_000, None).await;
        assert_eq!(exit, 0);
        assert!(out.contains("hello"));
    }

    #[tokio::test]
    async fn hook_nonzero_exit_captured() {
        let (exit, _) = run_hook("exit 2", &Default::default(), 5_000, None).await;
        assert_eq!(exit, 2);
    }

    #[tokio::test]
    async fn hook_times_out_and_reports_negative_exit() {
        let start = tokio::time::Instant::now();
        let (exit, out) = run_hook("sleep 5", &Default::default(), 50, None).await;
        let elapsed = start.elapsed();
        assert_eq!(exit, -1, "a timed-out hook must report exit -1");
        assert!(
            out.contains("timed out"),
            "timeout message should be descriptive, got: {out}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "must return near the 50ms timeout bound, not wait for the full 5s sleep; took {elapsed:?}"
        );
    }
}

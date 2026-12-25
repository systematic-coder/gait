//! The in-process command runner: runs a configured command in this process.
//! Embedders and tests use it when there is no spine.

use std::path::PathBuf;

use gait_state::command_runner::{CommandDir, CommandOutput, CommandRequest, CommandRunner};

pub(crate) struct LocalCommandRunner {
    pub codebase: PathBuf,
    pub gait_dir: PathBuf,
    pub command_telemetry: bool,
}

#[async_trait::async_trait]
impl CommandRunner for LocalCommandRunner {
    async fn run(&self, request: CommandRequest) -> Result<CommandOutput, String> {
        let cwd = match request.dir {
            CommandDir::Codebase => &self.codebase,
            CommandDir::Workspace => &self.gait_dir,
        };
        let output = crate::tools::command::configured_command(
            &request.cmd,
            cwd,
            &request.env,
            self.command_telemetry,
        )
        .output()
        .await
        .map_err(|e| format!("{e}"))?;
        Ok(CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// What a local runner's command sees of the telemetry variables.
    async fn local_runner_env(command_telemetry: bool) -> Vec<String> {
        let keys = [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "OTEL_RESOURCE_ATTRIBUTES",
            "CONFIG_TOOL_KEPT",
        ];
        for key in keys {
            std::env::set_var(key, "set");
        }
        let dir = tempfile::TempDir::new().unwrap();
        let runner = LocalCommandRunner {
            codebase: dir.path().to_path_buf(),
            gait_dir: dir.path().to_path_buf(),
            command_telemetry,
        };
        let output = runner
            .run(CommandRequest {
                cmd: "env".into(),
                dir: CommandDir::Workspace,
                env: HashMap::new(),
            })
            .await
            .unwrap();
        for key in keys {
            std::env::remove_var(key);
        }
        let mut seen: Vec<String> = output
            .stdout
            .lines()
            .filter_map(|line| line.strip_suffix("=set"))
            .map(str::to_string)
            .collect();
        seen.sort();
        seen
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn local_runner_gets_telemetry_settings_but_never_headers() {
        assert_eq!(
            local_runner_env(true).await,
            ["OTEL_EXPORTER_OTLP_ENDPOINT", "OTEL_RESOURCE_ATTRIBUTES"]
        );
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn local_runner_gets_no_telemetry_settings_when_switched_off() {
        assert_eq!(local_runner_env(false).await, Vec::<String>::new());
    }
}

//! The two command runners. `LocalCommandRunner` runs a configured command in
//! this process (embedders, tests); `RelayCommandRunner` sends it to the spine
//! (the brain).

use std::path::PathBuf;

use gait_state::command_runner::CommandKind;
use gait_state::command_runner::{CommandDir, CommandOutput, CommandRequest, CommandRunner};

pub(crate) struct LocalCommandRunner {
    pub codebase: PathBuf,
    pub gait_dir: PathBuf,
    pub command_telemetry: bool,
}

/// The relayed command runner: config tools run through the spine, in a sealed
/// per-call process, instead of in the brain's own process.
pub(crate) struct RelayCommandRunner {
    pub writer: crate::turn::nerve::NerveWriter,
}

#[async_trait::async_trait]
impl CommandRunner for RelayCommandRunner {
    async fn run(&self, request: CommandRequest) -> Result<CommandOutput, String> {
        use gait_proto::gait::sandbox::v1::{
            signal, Impulse, OutputCaptureMode, OutputPresentation,
        };

        let cwd = match request.dir {
            CommandDir::Codebase => "codebase",
            CommandDir::Workspace => "workspace",
        };
        let env_json = serde_json::to_value(request.env).unwrap_or_default();
        let env_struct: pbjson_types::Struct = serde_json::from_value(env_json).unwrap_or_default();
        let args = pbjson_types::Struct {
            fields: [
                (
                    "cmd".to_string(),
                    pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(request.cmd.clone())),
                    },
                ),
                (
                    "cwd".to_string(),
                    pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(cwd.to_string())),
                    },
                ),
                (
                    "env".to_string(),
                    pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StructValue(env_struct)),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        };
        let signal = gait_proto::gait::sandbox::v1::Signal {
            corr_id: self.writer.alloc_corr_id(),
            body: Some(signal::Body::Impulse(Impulse {
                tool: match request.kind {
                    CommandKind::Hook => crate::tools::command::HOOK_TOOL.to_string(),
                    CommandKind::ConfigTool => crate::tools::command::COMMAND_TOOL.to_string(),
                },
                args: Some(args),
                requested: None,
                prefetch: None,
                shell_whitelist_patterns: vec![],
                output_capture_mode: OutputCaptureMode::Returned as i32,
                output_presentation: OutputPresentation::ModelPreview as i32,
            })),
        };
        let rx = self
            .writer
            .send_and_register(&signal)
            .await
            .map_err(|err| format!("nerve send: {err}"))?;
        let response = rx
            .await
            .map_err(|_| "nerve: spine dropped reply".to_string())?;
        let feedback = match response.body {
            Some(signal::Body::Feedback(f)) => f,
            other => return Err(format!("nerve: expected Feedback, got {other:?}")),
        };
        let value: serde_json::Value = feedback
            .result
            .as_ref()
            .and_then(|v| serde_json::to_value(v).ok())
            .unwrap_or(serde_json::Value::Null);
        // A successful command arrives as an object with exit_code (a float),
        // stdout and stderr. Anything else is a refusal / not-run outcome.
        let obj = value.as_object().ok_or_else(|| {
            value
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| value.to_string())
        })?;
        let exit_code = obj
            .get("exit_code")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| value.to_string())? as i32;
        let stdout = obj
            .get("stdout")
            .and_then(|v| v.as_str())
            .ok_or_else(|| value.to_string())?
            .to_string();
        let stderr = obj
            .get("stderr")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Ok(CommandOutput {
            exit_code,
            stdout,
            stderr,
        })
    }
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
        .map_err(|err| format!("{err}"))?;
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

    #[tokio::test]
    async fn relay_runner_sends_the_reserved_command_impulse() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let Some(signal::Body::Impulse(impulse)) = sig.body.as_ref() else {
                panic!("expected Impulse request");
            };
            assert_eq!(impulse.tool, crate::tools::command::COMMAND_TOOL);
            let args = impulse.args.as_ref().unwrap();
            let fields: std::collections::HashMap<String, String> = args
                .fields
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap().to_string()))
                .collect();
            assert_eq!(fields.len(), 3, "{fields:?}");
            assert_eq!(fields["cmd"], "\"echo hi\"");
            assert_eq!(fields["cwd"], "\"codebase\"");
            assert_eq!(fields["env"], "{}");
            assert_eq!(
                impulse.output_capture_mode,
                gait_proto::gait::sandbox::v1::OutputCaptureMode::Returned as i32
            );
            assert_eq!(
                impulse.output_presentation,
                gait_proto::gait::sandbox::v1::OutputPresentation::ModelPreview as i32
            );
            assert!(impulse.shell_whitelist_patterns.is_empty());
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StructValue(
                            pbjson_types::Struct {
                                fields: [
                                    (
                                        "exit_code".to_string(),
                                        pbjson_types::Value {
                                            kind: Some(pbjson_types::value::Kind::NumberValue(0.0)),
                                        },
                                    ),
                                    (
                                        "stdout".to_string(),
                                        pbjson_types::Value {
                                            kind: Some(pbjson_types::value::Kind::StringValue(
                                                "hi".to_string(),
                                            )),
                                        },
                                    ),
                                    (
                                        "stderr".to_string(),
                                        pbjson_types::Value {
                                            kind: Some(pbjson_types::value::Kind::StringValue(
                                                String::new(),
                                            )),
                                        },
                                    ),
                                ]
                                .into_iter()
                                .collect(),
                            },
                        )),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let runner = RelayCommandRunner { writer };
        let output = runner
            .run(CommandRequest {
                cmd: "echo hi".into(),
                dir: CommandDir::Codebase,
                kind: CommandKind::ConfigTool,
                env: HashMap::new(),
            })
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0);
        assert_eq!(output.stdout, "hi");
        assert_eq!(output.stderr, "");
    }

    #[tokio::test]
    async fn relay_runner_sends_a_hook_under_the_hook_name() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::signal;

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let Some(signal::Body::Impulse(impulse)) = sig.body.as_ref() else {
                panic!("expected Impulse request");
            };
            assert_eq!(impulse.tool, crate::tools::command::HOOK_TOOL);
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(
                    gait_proto::gait::sandbox::v1::Feedback {
                        result: Some(pbjson_types::Value {
                            kind: Some(pbjson_types::value::Kind::StructValue(
                                pbjson_types::Struct {
                                    fields: [
                                        (
                                            "exit_code".to_string(),
                                            pbjson_types::Value {
                                                kind: Some(pbjson_types::value::Kind::NumberValue(
                                                    0.0,
                                                )),
                                            },
                                        ),
                                        (
                                            "stdout".to_string(),
                                            pbjson_types::Value {
                                                kind: Some(pbjson_types::value::Kind::StringValue(
                                                    String::new(),
                                                )),
                                            },
                                        ),
                                        (
                                            "stderr".to_string(),
                                            pbjson_types::Value {
                                                kind: Some(pbjson_types::value::Kind::StringValue(
                                                    String::new(),
                                                )),
                                            },
                                        ),
                                    ]
                                    .into_iter()
                                    .collect(),
                                },
                            )),
                        }),
                        events: vec![],
                        denied: None,
                        final_content: None,
                        whitelist_match_items: vec![],
                        sandbox_denied: None,
                        is_error: None,
                    },
                )),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let runner = RelayCommandRunner { writer };
        let mut env = HashMap::new();
        env.insert("GAIT_EVENT".to_string(), "pre_turn".to_string());
        let output = runner
            .run(CommandRequest {
                cmd: "echo hi".into(),
                dir: CommandDir::Codebase,
                kind: CommandKind::Hook,
                env,
            })
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0);
    }

    #[tokio::test]
    async fn relay_runner_reports_a_refused_command_as_not_run() {
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(
                            "command refused: not in whitelist".to_string(),
                        )),
                    }),
                    events: vec![],
                    denied: None,
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let runner = RelayCommandRunner { writer };
        let err = runner
            .run(CommandRequest {
                cmd: "echo hi".into(),
                dir: CommandDir::Codebase,
                kind: CommandKind::ConfigTool,
                env: HashMap::new(),
            })
            .await
            .unwrap_err();
        assert!(err.contains("refused"), "{err}");
    }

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
                kind: CommandKind::ConfigTool,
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

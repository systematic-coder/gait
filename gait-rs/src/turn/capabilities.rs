//! Turn-scoped capability dispatch below the model transcript boundary.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::config::McpToolDef;
use crate::types::{Rec, Tool};
use async_trait::async_trait;
use serde_json::Value;

// Under `min` (neither `mcp` nor `code-mode`), nothing in production code
// reaches these types — the only reachable path (the `code` tool downcasting
// into `CapabilityDispatcher::invoke`) lives in the `gait-codemode` crate,
// which `min` never pulls in. They stay exercised by this module's own
// `#[cfg(test)]` suite regardless, so the dead-code lint only fires on the
// non-test compilation of a `min` build.
#[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityAddress {
    Native { tool: String },
    Mcp { server: String, tool: String },
}

#[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
#[derive(Clone, Debug, PartialEq)]
pub struct CapabilityInvocation {
    pub address: CapabilityAddress,
    pub args: Value,
}

#[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
// the must_use comes from the async_trait expansion
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait McpInvoker: Send + Sync {
    async fn call(
        &self,
        tool: &str,
        args: Value,
        output_schema: Option<&Value>,
    ) -> anyhow::Result<Value>;
}

#[cfg(feature = "mcp")]
#[async_trait]
impl McpInvoker for crate::mcp::McpClient {
    async fn call(
        &self,
        tool: &str,
        args: Value,
        output_schema: Option<&Value>,
    ) -> anyhow::Result<Value> {
        self.call_tool(tool, args, output_schema).await
    }
}

#[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.capability")]
pub enum CapabilityError {
    #[error("unknown native capability `{0}`")]
    #[coded(code = "unknown_native", class = Logical)]
    UnknownNative(String),
    #[error("unknown MCP server `{0}`")]
    #[coded(code = "unknown_mcp_server", class = Logical)]
    UnknownMcpServer(String),
    #[error("MCP server `{0}` is disabled")]
    #[coded(code = "disabled_mcp_server", class = Logical)]
    DisabledMcpServer(String),
    #[error("unknown MCP tool `{server}.{tool}`")]
    #[coded(code = "unknown_mcp_tool", class = Logical)]
    UnknownMcpTool { server: String, tool: String },
    #[error("invalid arguments for `{address}`: {message}")]
    #[coded(code = "invalid_arguments", class = Logical)]
    InvalidArguments { address: String, message: String },
    #[error("capability `{0}` is reserved")]
    #[coded(code = "reserved", class = Logical)]
    Reserved(String),
    #[error("permission denied: `{tool}` matches deny pattern `{pattern}`")]
    #[coded(code = "denied", class = Logical)]
    Denied { tool: String, pattern: String },
}

#[cfg(test)]
mod coded_error_tests {
    use super::CapabilityError;
    use coded_error::{CodedError, ErrorClass};

    #[test]
    fn capability_error_codes_are_unique() {
        coded_error::check_codes("gait.capability.", &[CapabilityError::ALL_CODES]).unwrap();
    }

    #[test]
    fn capability_error_codes_and_classes_per_variant() {
        let cases = [
            (
                CapabilityError::UnknownNative("x".into()),
                "gait.capability.unknown_native",
            ),
            (
                CapabilityError::UnknownMcpServer("s".into()),
                "gait.capability.unknown_mcp_server",
            ),
            (
                CapabilityError::DisabledMcpServer("s".into()),
                "gait.capability.disabled_mcp_server",
            ),
            (
                CapabilityError::UnknownMcpTool {
                    server: "s".into(),
                    tool: "t".into(),
                },
                "gait.capability.unknown_mcp_tool",
            ),
            (
                CapabilityError::InvalidArguments {
                    address: "s.t".into(),
                    message: "m".into(),
                },
                "gait.capability.invalid_arguments",
            ),
            (
                CapabilityError::Reserved("x".into()),
                "gait.capability.reserved",
            ),
            (
                CapabilityError::Denied {
                    tool: "t".into(),
                    pattern: "p".into(),
                },
                "gait.capability.denied",
            ),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code);
            assert_eq!(error.class(), ErrorClass::Logical);
        }
    }

    #[test]
    fn display_texts_unchanged() {
        assert_eq!(
            CapabilityError::UnknownNative("x".into()).to_string(),
            "unknown native capability `x`"
        );
        assert_eq!(
            CapabilityError::Denied {
                tool: "shell".into(),
                pattern: "rm *".into(),
            }
            .to_string(),
            "permission denied: `shell` matches deny pattern `rm *`"
        );
    }
}

/// Turn-scoped capability resolver. Its native tool map is a one-shot
/// snapshot of `TurnState.tools`, built once in `setup::finish_after_resume`
/// after tool-gating and before any in-loop mutation of `state.tools`. If
/// `state.tools` ever becomes mutable again mid-turn, this map must be
/// rebuilt to match — it is not kept in sync automatically.
pub struct CapabilityDispatcher {
    native: HashMap<String, Arc<dyn Tool>>,
    mcp: HashMap<String, Arc<dyn McpInvoker>>,
    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    registry: Vec<McpToolDef>,
    enabled: RwLock<HashSet<String>>,
    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    relay: Option<crate::turn::nerve::NerveWriter>,
    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    deny: Vec<String>,
}

impl std::fmt::Debug for CapabilityDispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapabilityDispatcher")
            .field("native", &self.native.keys().collect::<Vec<_>>())
            .field("mcp", &self.mcp.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl CapabilityDispatcher {
    #[cfg(test)]
    pub(super) fn native_tool_arc(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.native.get(name).cloned()
    }
    pub fn new(
        tools: impl IntoIterator<Item = Arc<dyn Tool>>,
        registry: Vec<McpToolDef>,
        clients: HashMap<String, Arc<dyn McpInvoker>>,
        enabled: impl IntoIterator<Item = String>,
        relay: Option<crate::turn::nerve::NerveWriter>,
        deny: Vec<String>,
    ) -> Self {
        Self {
            native: tools
                .into_iter()
                .map(|t| (t.name().to_owned(), t))
                .collect(),
            mcp: clients,
            registry,
            enabled: RwLock::new(enabled.into_iter().collect()),
            relay,
            deny,
        }
    }
    pub fn set_enabled(&self, server: impl Into<String>, value: bool) {
        let server = server.into();
        let mut enabled = self.enabled.write().expect("dispatcher lock");
        if value {
            enabled.insert(server);
        } else {
            enabled.remove(&server);
        }
    }
    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    pub fn is_enabled(&self, server: &str) -> bool {
        self.enabled
            .read()
            .expect("dispatcher lock")
            .contains(server)
    }

    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    pub fn mcp_tools<'a>(&'a self, server: &'a str) -> impl Iterator<Item = &'a McpToolDef> + 'a {
        self.registry
            .iter()
            .filter(move |tool| tool.server_name == server)
    }

    /// Execute without recording ToolCall/ToolResult events. Native tools still
    /// receive the recorder they require for their own durable side effects.
    #[cfg_attr(not(any(feature = "mcp", feature = "code-mode")), allow(dead_code))]
    pub async fn invoke(
        &self,
        invocation: CapabilityInvocation,
        rec: &dyn Rec,
    ) -> anyhow::Result<Value> {
        match invocation.address {
            CapabilityAddress::Native { tool } => {
                // These names are owned by the outer turn protocol. They must
                // never be callable from guest code (doing so would create
                // nested transcript/control events).
                if is_reserved_native(&tool) {
                    return Err(coded_error::into_anyhow(CapabilityError::Reserved(tool)));
                }
                let t = self.native.get(&tool).ok_or_else(|| {
                    coded_error::into_anyhow(CapabilityError::UnknownNative(tool.clone()))
                })?;
                // Deny is a hard floor for outer tool calls (checked before allow,
                // applies even in auto mode — see permissions::gate::classify) but
                // nested Code Mode calls never pass through that gate at all, since
                // they never become a `ToolCall` the outer loop classifies. Re-check
                // the same deny list here so one approved `code` call can't bypass
                // config-level deny patterns for everything it calls inside. There
                // is no equivalent allow/ask check: nested calls can't pause the
                // turn for a permission prompt, per this plan's Global Constraints.
                if let crate::types::ToolPermission::RequiresApproval(requests) =
                    t.permission(&invocation.args)
                {
                    if let Some(pattern) = requests.iter().find_map(|req| {
                        crate::permissions::find_matched_deny_pattern(&tool, req, &self.deny)
                    }) {
                        return Err(coded_error::into_anyhow(CapabilityError::Denied {
                            tool,
                            pattern,
                        }));
                    }
                }
                // CodemodeFull: the spine already materializes the full
                // archived value into Feedback.result before it crosses back
                // here (see spine/handlers/output.rs's finalize_feedback) --
                // this brain-side code never touches disk itself.
                let outcome = super::exec::execute_capability_raw(
                    t.as_ref(),
                    invocation.args,
                    rec,
                    self.relay.as_ref(),
                    crate::types::OutputPresentation::CodemodeFull,
                )
                .await?;
                if let Some(sd) = &outcome.sandbox_denied {
                    return Err(anyhow::anyhow!(
                        "sandbox denied {} on {} ({})",
                        sd.dimension,
                        sd.tool_name,
                        sd.resource
                    ));
                }
                let mut value = outcome.value;
                // A failed sealed command tells the script what the sandbox
                // limited; `output` and `exit_code` stay as the tool returned them.
                if let (Some((_, applied)), Some(object)) =
                    (&outcome.failed_limits, value.as_object_mut())
                {
                    object.insert("sandbox_limits".to_string(), serde_json::to_value(applied)?);
                    object.insert(
                        "sandbox_note".to_string(),
                        Value::String(super::limits_note::limits_note(applied)),
                    );
                }
                Ok(value)
            }
            CapabilityAddress::Mcp { server, tool } => {
                let client = self.mcp.get(&server).ok_or_else(|| {
                    coded_error::into_anyhow(CapabilityError::UnknownMcpServer(server.clone()))
                })?;
                if !self.is_enabled(&server) {
                    return Err(coded_error::into_anyhow(
                        CapabilityError::DisabledMcpServer(server),
                    ));
                }
                let def = self
                    .registry
                    .iter()
                    .find(|d| d.server_name == server && d.name == tool)
                    .ok_or_else(|| {
                        coded_error::into_anyhow(CapabilityError::UnknownMcpTool {
                            server: server.clone(),
                            tool: tool.clone(),
                        })
                    })?;
                if let crate::types::ToolPermission::RequiresApproval(requests) =
                    crate::permissions::mcp_permission(&server, &tool)
                {
                    if let Some(pattern) = requests.iter().find_map(|req| {
                        crate::permissions::find_matched_deny_pattern(&tool, req, &self.deny)
                    }) {
                        return Err(coded_error::into_anyhow(CapabilityError::Denied {
                            tool: tool.clone(),
                            pattern,
                        }));
                    }
                }
                let schema = jsonschema::JSONSchema::compile(&def.schema).map_err(|e| {
                    coded_error::into_anyhow(CapabilityError::InvalidArguments {
                        address: format!("{server}.{tool}"),
                        message: e.to_string(),
                    })
                })?;
                if let Err(errors) = schema.validate(&invocation.args) {
                    let message = errors.map(|e| e.to_string()).collect::<Vec<_>>().join("; ");
                    return Err(coded_error::into_anyhow(
                        CapabilityError::InvalidArguments {
                            address: format!("{server}.{tool}"),
                            message,
                        },
                    ));
                }
                client
                    .call(&tool, invocation.args, def.output_schema.as_ref())
                    .await
            }
        }
    }
}

pub(super) fn is_reserved_native(name: &str) -> bool {
    matches!(
        name,
        "code"
            | "output"
            | "structured_done"
            | "clarify"
            | "inform"
            | "prune"
            | "enable"
            | "annotate"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TouchTool;
    #[async_trait]
    impl Tool for TouchTool {
        fn name(&self) -> &str {
            "touch"
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> &Value {
            static P: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            P.get_or_init(|| serde_json::json!({"type":"object"}))
        }
        async fn execute(
            &self,
            _args: Value,
            rec: &dyn Rec,
        ) -> Result<Value, crate::tools::ToolError> {
            rec.record(crate::proto::events::cwd("/from-tool")).unwrap();
            Ok(Value::String("ok".into()))
        }
        fn access(&self) -> crate::types::ToolAccess {
            crate::types::ToolAccess {
                reads: true,
                ..Default::default()
            }
        }
    }

    struct EchoArgsTool;
    #[async_trait]
    impl Tool for EchoArgsTool {
        fn name(&self) -> &str {
            "echo_args"
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters(&self) -> &Value {
            static P: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
            P.get_or_init(
                || serde_json::json!({"type":"object","properties":{"n":{"type":"integer"}}}),
            )
        }
        async fn execute(
            &self,
            args: Value,
            _rec: &dyn Rec,
        ) -> Result<Value, crate::tools::ToolError> {
            Ok(args)
        }
    }

    fn recorder(dir: &std::path::Path, id: &str) -> crate::proto::Recorder {
        std::fs::create_dir_all(crate::session::live::log_path(dir, id).parent().unwrap()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        crate::proto::Recorder::for_session(dir, id, tx)
    }

    #[tokio::test]
    async fn native_calls_now_succeed_after_dispatcher_wiring() {
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            None,
            Vec::new(),
        );
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sbaseline1");
        let result = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();
        assert_eq!(result, serde_json::json!("ok"));
    }

    #[tokio::test]
    async fn all_reserved_names_are_rejected_including_the_widened_set() {
        let dispatcher = CapabilityDispatcher::new(
            std::iter::empty::<Arc<dyn Tool>>(),
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            None,
            Vec::new(),
        );
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sreserved1");
        for reserved in [
            "code",
            "output",
            "structured_done",
            "clarify",
            "inform",
            "prune",
        ] {
            let err = dispatcher
                .invoke(
                    CapabilityInvocation {
                        address: CapabilityAddress::Native {
                            tool: reserved.into(),
                        },
                        args: serde_json::json!({}),
                    },
                    &rec,
                )
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("capability `{reserved}` is reserved")
            );
        }
        for name in ["enable", "annotate"] {
            let err = dispatcher
                .invoke(
                    CapabilityInvocation {
                        address: CapabilityAddress::Native { tool: name.into() },
                        args: serde_json::json!({}),
                    },
                    &rec,
                )
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), format!("capability `{name}` is reserved"));
        }
    }

    #[tokio::test]
    async fn baseline_nested_native_call_executes_directly_today() {
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            None,
            Vec::new(),
        );
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sdirect1");
        let result = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();
        assert_eq!(result, serde_json::json!("ok"));
        let log = std::fs::read_to_string(&rec.tx_path).unwrap();
        assert!(log.contains("/from-tool"));
        assert!(!log.contains("\"toolCall\""));
        assert!(!log.contains("\"toolResult\""));
    }

    #[tokio::test]
    async fn nested_native_calls_now_route_through_the_hand_like_outer_calls() {
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sprobe1");
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn crate::types::Tool>],
            Vec::new(),
            std::collections::HashMap::new(),
            std::iter::empty::<String>(),
            None,
            Vec::new(),
        );
        dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();
        let log = std::fs::read_to_string(&rec.tx_path).unwrap();
        assert!(log.contains("/from-tool"));
        assert!(!log.contains("\"toolCall\""));
        assert!(!log.contains("\"toolResult\""));
    }

    #[tokio::test]
    async fn nested_sandbox_denial_becomes_a_catchable_error_not_a_pause() {
        // InProcessSynapse::fire hardcodes sandbox_denied: None (it's
        // unsandboxed by construction), so a denial can only be observed
        // through RelaySynapse — mirror synapse.rs's own fake-spine pattern
        // (relay_synapse_fake_spine_returns_feedback) rather than guessing
        // at the mechanism.
        use crate::turn::nerve;
        use gait_proto::gait::sandbox::v1::{signal, Feedback};

        let (brain_read, spine_write_half) = tokio::io::duplex(4096);
        let (spine_read_half, brain_write) = tokio::io::duplex(4096);
        let (writer, _handle) = nerve::start_nerve(brain_read, brain_write);

        tokio::spawn(async move {
            let mut r = spine_read_half;
            let mut w = spine_write_half;
            let sig = nerve::read_signal(&mut r).await.unwrap();
            let Some(signal::Body::Impulse(_)) = sig.body.as_ref() else {
                panic!("expected Impulse request");
            };
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: None,
                    events: vec![],
                    final_content: None,
                    whitelist_match_items: vec![],
                    is_error: None,
                    sandbox_denied: Some(crate::proto::gait::log::v1::SandboxDenied {
                        tool_name: "touch".into(),
                        resource: "/etc/shadow".into(),
                        dimension: "write".into(),
                        matched_deny_pattern: None,
                    }),
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sdenied1");
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn crate::types::Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            Some(writer),
            Vec::new(),
        );
        let err = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("write"), "message: {msg}");
        assert!(msg.contains("touch"), "message: {msg}");
        assert!(msg.contains("/etc/shadow"), "message: {msg}");
    }

    #[tokio::test]
    async fn a_failed_sealed_nested_shell_returns_its_limits_to_the_script() {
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
                    result: Some(
                        serde_json::from_value(serde_json::json!({
                            "output": "boom", "exit_code": 1
                        }))
                        .unwrap(),
                    ),
                    events: vec![crate::proto::envelope::mint(
                        crate::proto::events::sandbox_applied("active", vec![], None, None),
                        None,
                        crate::proto::envelope::EventScope::Session,
                    )],
                    final_content: None,
                    whitelist_match_items: vec![],
                    is_error: None,
                    sandbox_denied: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "slimits1");
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn crate::types::Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            Some(writer),
            Vec::new(),
        );
        let value = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();

        assert_eq!(value["output"], serde_json::json!("boom"));
        assert_eq!(value["exit_code"], serde_json::json!(1.0));
        assert!(value["sandbox_limits"].is_object(), "got: {value}");
        let note = value["sandbox_note"].as_str().expect("sandbox_note");
        assert!(note.starts_with("[sandbox] This command ran in a sandbox."));
        assert!(note.ends_with("Gait can't tell whether the sandbox was the cause."));
    }

    #[tokio::test]
    async fn nested_native_call_gets_the_spine_materialized_full_value_not_a_marker() {
        // The real bug this fixes: invoke()'s Native branch used to call a
        // brain-side disk read (read_archived_or_raw) on whatever the hand
        // returned, which always failed with a real EPERM (the brain has no
        // disk access). Now the spine materializes the full value itself
        // (CodemodeFull presentation) and hands it back ready to use --
        // invoke() must return it as-is, no brain-side I/O at all.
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
            assert_eq!(
                impulse.output_presentation,
                gait_proto::gait::sandbox::v1::OutputPresentation::CodemodeFull as i32,
                "a Code Mode capability dispatch must request the full value, \
                 not the human-facing preview"
            );
            // Simulates what the real spine sends back once it has already
            // materialized the archive itself (see finalize_feedback) --
            // the real content, not a "[full output: ...]" marker string.
            let canned = gait_proto::gait::sandbox::v1::Signal {
                corr_id: sig.corr_id,
                body: Some(signal::Body::Feedback(Feedback {
                    result: Some(pbjson_types::Value {
                        kind: Some(pbjson_types::value::Kind::StringValue(
                            "the complete file content".to_string(),
                        )),
                    }),
                    events: vec![],
                    final_content: None,
                    whitelist_match_items: vec![],
                    sandbox_denied: None,
                    is_error: None,
                })),
            };
            nerve::write_signal(&mut w, &canned).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "scodemode1");
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn crate::types::Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            Some(writer),
            Vec::new(),
        );
        let result = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();
        assert_eq!(result, serde_json::json!("the complete file content"));
    }

    #[tokio::test]
    async fn nested_deny_listed_call_is_rejected_before_execution_and_is_catchable() {
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sdenylist1");
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            None,
            vec!["touch".to_string()],
        );
        let err = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("permission denied"), "message: {msg}");
        assert!(msg.contains("touch"), "message: {msg}");
        // The tool never actually ran: nothing was recorded at all (TouchTool's
        // only side effect is the /from-tool cwd event it emits on execute()).
        let log = std::fs::read_to_string(&rec.tx_path).unwrap_or_default();
        assert!(!log.contains("/from-tool"));
    }

    #[tokio::test]
    async fn nested_call_not_matching_deny_list_still_executes() {
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "sdenylist2");
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(TouchTool) as Arc<dyn Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            None,
            vec!["shell:rm *".to_string()],
        );
        let result = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "touch".into(),
                    },
                    args: serde_json::json!({}),
                },
                &rec,
            )
            .await
            .unwrap();
        assert_eq!(result, serde_json::json!("ok"));
    }

    #[tokio::test]
    async fn baseline_nested_native_call_coerces_scalar_params_today() {
        let dispatcher = CapabilityDispatcher::new(
            vec![Arc::new(EchoArgsTool) as Arc<dyn Tool>],
            Vec::new(),
            HashMap::new(),
            std::iter::empty::<String>(),
            None,
            Vec::new(),
        );
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "scoerce1");
        let result = dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Native {
                        tool: "echo_args".into(),
                    },
                    args: serde_json::json!({"n":"3"}),
                },
                &rec,
            )
            .await
            .unwrap();
        assert_eq!(result, serde_json::json!({"n": 3}));
    }

    struct MockMcp;

    #[async_trait]
    impl McpInvoker for MockMcp {
        async fn call(
            &self,
            _tool: &str,
            _args: Value,
            _output_schema: Option<&Value>,
        ) -> anyhow::Result<Value> {
            Ok(serde_json::json!("mcp-ran"))
        }
    }

    fn mcp_dispatcher_with_deny(deny: Vec<String>) -> CapabilityDispatcher {
        let registry = vec![
            crate::config::McpToolDef {
                server_name: "alpha".to_string(),
                name: "ping".to_string(),
                description: "ping alpha".to_string(),
                schema: serde_json::json!({"type":"object"}),
                output_schema: None,
            },
            crate::config::McpToolDef {
                server_name: "beta".to_string(),
                name: "ping".to_string(),
                description: "ping beta".to_string(),
                schema: serde_json::json!({"type":"object"}),
                output_schema: None,
            },
        ];
        let mut clients: HashMap<String, Arc<dyn McpInvoker>> = HashMap::new();
        clients.insert("alpha".to_string(), Arc::new(MockMcp));
        clients.insert("beta".to_string(), Arc::new(MockMcp));
        CapabilityDispatcher::new(
            std::iter::empty::<Arc<dyn Tool>>(),
            registry,
            clients,
            vec!["alpha".to_string(), "beta".to_string()],
            None,
            deny,
        )
    }

    async fn invoke_mcp_ping(
        dispatcher: &CapabilityDispatcher,
        server: &str,
        rec: &dyn Rec,
    ) -> anyhow::Result<Value> {
        dispatcher
            .invoke(
                CapabilityInvocation {
                    address: CapabilityAddress::Mcp {
                        server: server.to_string(),
                        tool: "ping".to_string(),
                    },
                    args: serde_json::json!({}),
                },
                rec,
            )
            .await
    }

    #[tokio::test]
    async fn mcp_server_deny_pattern_blocks_that_servers_tool() {
        let dispatcher = mcp_dispatcher_with_deny(vec!["mcp:alpha".to_string()]);
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "smcpdeny1");
        let err = invoke_mcp_ping(&dispatcher, "alpha", &rec)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("permission denied"), "message: {msg}");
        assert!(msg.contains("mcp:alpha"), "message: {msg}");
        let result = invoke_mcp_ping(&dispatcher, "beta", &rec).await.unwrap();
        assert_eq!(result, serde_json::json!("mcp-ran"));
    }

    #[tokio::test]
    async fn mcp_tool_deny_pattern_blocks_only_that_tool() {
        let dispatcher = mcp_dispatcher_with_deny(vec!["mcp:alpha:ping".to_string()]);
        let dir = tempfile::tempdir().unwrap();
        let rec = recorder(dir.path(), "smcpdeny2");
        let err = invoke_mcp_ping(&dispatcher, "alpha", &rec)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("permission denied"), "message: {msg}");
        assert!(msg.contains("mcp:alpha:ping"), "message: {msg}");
        let result = invoke_mcp_ping(&dispatcher, "beta", &rec).await.unwrap();
        assert_eq!(result, serde_json::json!("mcp-ran"));
    }
}

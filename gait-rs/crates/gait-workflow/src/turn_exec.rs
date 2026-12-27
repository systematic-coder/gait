//! The `TurnExecutor` abstraction over a single model turn, the shared
//! `TurnSpec`/`turn_run_opts` builder, and the shared `drive_turn` runner.
//! `turn_run_opts` and `drive_turn` are each the single path used by the
//! script turn executor (`script_turns::ScriptTurnExecutor`) — one path, no
//! duplication.
//!
//! `testing::ScriptedTurnExecutor` is a public fake returning scripted
//! outcomes per request; exhausting the script is a hard error, never a
//! silent empty output.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::step::StepUsage;

/// A request for one model turn, in the shape script/JS workflow steps author
/// against (mirrors `step::TurnOpts`, with substitution already applied by the
/// caller).
#[derive(Debug, Clone, Default)]
pub struct TurnRequest {
    pub id: String,
    /// The session id this turn runs in: `continue_session` when given, else
    /// the freshly generated id the host chose for this step (chosen once,
    /// before any retry attempt, so retries reuse it).
    pub session_id: String,
    pub prompt: String,
    pub model: Option<String>,
    pub auto: Option<bool>,
    pub allow: Vec<String>,
    pub agent: Option<String>,
    pub codebase: Option<PathBuf>,
    pub continue_session: Option<String>,
    pub output_schema: Option<Value>,
    /// The per-attempt limit in milliseconds (`timeout`), or `None` for no limit.
    pub timeout_ms: Option<u64>,
}

/// Why a turn step failed with a stable code (the code reaches the script as
/// `errorCode`).
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.turn")]
pub enum TurnError {
    #[error("turn timed out after {0}ms")]
    #[coded(code = "timed_out", class = Transient)]
    TimedOut(u64),
}

/// The stable code of a coded error, or `None` for an uncoded one.
pub(crate) fn error_code(error: &anyhow::Error) -> Option<String> {
    coded_error::from_anyhow(error).map(|coded| coded.facts().code.to_owned())
}

/// The outcome of one completed turn.
#[derive(Debug, Clone, Default)]
pub struct TurnOutcome {
    pub output: String,
    pub exit: Option<i32>,
    pub json: Option<Value>,
    pub session_id: Option<String>,
    /// The token usage of the turn's last `TurnResult`, when it reported one.
    pub usage: Option<StepUsage>,
}

/// The usage of a run's LAST turn, or `None` when there is no turn or that
/// turn carries no usage.
pub(crate) fn usage_of_run_result(
    run_result: &gait_core::proto::gait::log::v1::RunResult,
) -> Option<StepUsage> {
    let usage = run_result.turns.last()?.usage.as_ref()?;
    Some(StepUsage {
        input: usage.input,
        output: usage.output,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
    })
}

/// One model turn, behind a trait so a scripted fake can stand in for the
/// real one.
#[async_trait(?Send)]
// The must_use comes from the async_trait expansion (Pin<Box<dyn Future>> return).
#[allow(clippy::double_must_use)]
pub trait TurnExecutor: Send + Sync {
    async fn run_turn(&self, req: TurnRequest) -> anyhow::Result<TurnOutcome>;

    /// The run driver hands the executor the channel that turn output is
    /// rendered through (a `SinkFrame` stream). Default: ignore — executors
    /// that do not stream their output through the driver's channel need not
    /// override this.
    fn attach_output(
        &self,
        _frames: tokio::sync::mpsc::UnboundedSender<gait_core::embed::SinkFrame>,
    ) {
    }
}

/// Everything `turn_run_opts` needs to build one turn's `TurnRunOpts`.
/// The script turn executor fills this from a `TurnRequest`.
pub(crate) struct TurnSpec {
    /// The script request's fields.
    pub per_call_inference: Option<String>,
    /// `Some` when the caller supplied an allow list, including an empty one.
    pub per_call_allow: Option<Vec<String>>,
    pub per_call_agent: Option<String>,
    /// The request's effective `auto` (request default already folded).
    pub auto: bool,
    /// Caller-supplied result schema (already parsed where an error message
    /// with context is required).
    pub result_schema: Option<Value>,
    pub codebase: PathBuf,
    pub session_id: String,
    pub continue_session: String,
    pub run_id: String,
    pub gait_dir: PathBuf,
    /// The run's process-lifetime kill handle: the brain (and its children)
    /// enrol in its cascade group, so a signal can stop the whole tree.
    pub cascade: Option<gait_core::embed::CascadeKillHandle>,
}

/// The single place that builds a `gait_turn_runner::TurnRunOpts` for script
/// turns. Config is loaded once by the turn runner, not here.
pub(crate) fn turn_run_opts(spec: TurnSpec) -> gait_turn_runner::TurnRunOpts {
    gait_turn_runner::TurnRunOpts {
        // The workflow run's own id (doubles as SESSION_ID env /
        // workflow_id default), threaded through as the turn's run identity.
        run_id: spec.run_id,
        session_id: spec.session_id,
        continue_session: spec.continue_session,
        gait_dir: spec.gait_dir,
        codebase: spec.codebase,
        args: Vec::new(),
        sandbox_on: Some(true),
        cascade_group_arg: None,
        cascade: spec.cascade,
        profile: Some(gait_turn_runner::TurnProfileOverride {
            verified_goal: None,
            inference: spec.per_call_inference,
            explicit_inference_override: false,
            resolved_inference: None,
            session_updates: Default::default(),
            allow: spec.per_call_allow,
            deny: Vec::new(),
            agent: spec.per_call_agent,
            max_iter: None,
            result_schema: spec.result_schema,
            auto: Some(spec.auto),
            status_block: None,
        }),
        fs_delegate: None,
        allow_intree: false,
        unlock: vec![],
    }
}

/// The single place that runs one turn and maps its outcome to a
/// `TurnOutcome`: capture the sink frames onto `frames`, drive
/// `run_single_prompt`, and translate the runner's outcome. Shared by all
/// turn executors — one path, not two.
///
/// No deadline here: `TurnRequest::timeout_ms` is enforced by the caller that
/// owns the run's `Clock` (`StepEngine::handle_turn`, per attempt), because a
/// `TurnExecutor` need not be this path — a timeout must cover whatever the
/// executor runs, not only `drive_turn`.
pub(crate) async fn drive_turn(
    opts: gait_turn_runner::TurnRunOpts,
    task: String,
    frames: tokio::sync::mpsc::UnboundedSender<gait_core::embed::SinkFrame>,
) -> anyhow::Result<TurnOutcome> {
    let session_id = opts.session_id.clone();
    let mut sink = crate::capturing_sink::CapturingSink::new(frames);
    let outcome = gait_turn_runner::run_single_prompt(opts, Some(task), &mut sink)
        .await
        .map_err(wrap_config_error)?;
    // A stop kills the brain, and a killed turn does not always come back failed:
    // it can end Cancelled, or with no result at all (exit code None, the same
    // as a turn that finished). While a stop is under way that is an error, so the
    // host logs the step as stopped (`StepEngine::log_stopped`), not as finished.
    if crate::live_stop::is_stopping() && ended_without_finishing(&outcome) {
        anyhow::bail!("turn stopped before it finished");
    }
    // A failed turn is an error, so `retry` and `onFail` apply to it.
    if outcome.exit_code.is_some_and(|code| code != 0) {
        anyhow::bail!("turn failed: {}", outcome.text.unwrap_or_default());
    }
    Ok(TurnOutcome {
        output: outcome.text.unwrap_or_default(),
        exit: outcome.exit_code,
        json: outcome.json,
        session_id: Some(session_id),
        usage: outcome.run_result.as_ref().and_then(usage_of_run_result),
    })
}

/// Whether a turn ended Cancelled or without any result (the run ended open),
/// rather than with a result of its own (done, paused or failed).
fn ended_without_finishing(outcome: &gait_turn_runner::TurnRunOutcome) -> bool {
    use gait_core::proto::gait::log::v1::turn_result::Outcome;
    let last = outcome
        .run_result
        .as_ref()
        .and_then(|run| run.turns.last())
        .and_then(|turn| turn.outcome.as_ref());
    outcome.opened || matches!(last, Some(Outcome::Cancelled(_)))
}

fn wrap_config_error(error: anyhow::Error) -> anyhow::Error {
    if coded_error::facts_anyhow(&error).code == "gait.config.invalid" {
        // The workflow log records only this display text, while context keeps the coded cause.
        let message = error.to_string();
        error.context(format!("gait.config.invalid: {message}"))
    } else {
        error
    }
}

// ── Scripted fake (public, for tests and dry-run paths) ────────────────────

enum ScriptedOutcome {
    Text {
        output: String,
        session_id: Option<String>,
    },
    Json {
        json: Value,
        session_id: Option<String>,
    },
    Failure(String),
}

/// A public fake: returns scripted text / json / session id / failure per
/// request, in order. Exhausting the script is a hard error, never a silent
/// empty output.
#[derive(Default, Clone)]
pub struct ScriptedTurnExecutor {
    script: Arc<std::sync::Mutex<VecDeque<ScriptedOutcome>>>,
}

impl ScriptedTurnExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Script the next turn's literal text output.
    pub fn script_text(&mut self, output: impl Into<String>) -> &mut Self {
        self.script
            .lock()
            .unwrap()
            .push_back(ScriptedOutcome::Text {
                output: output.into(),
                session_id: None,
            });
        self
    }

    /// Set the session id reported by the most recently scripted text or
    /// json outcome (a fake session that persists across the scripted
    /// turns).
    pub fn session_id(&mut self, id: impl Into<String>) -> &mut Self {
        let mut q = self.script.lock().unwrap();
        match q.back_mut() {
            Some(ScriptedOutcome::Text { session_id, .. }) => *session_id = Some(id.into()),
            Some(ScriptedOutcome::Json { session_id, .. }) => *session_id = Some(id.into()),
            _ => q.push_back(ScriptedOutcome::Text {
                output: String::new(),
                session_id: Some(id.into()),
            }),
        }
        drop(q);
        self
    }

    /// Script the next turn to fail with the given message.
    pub fn script_failure(&mut self, msg: impl Into<String>) -> &mut Self {
        self.script
            .lock()
            .unwrap()
            .push_back(ScriptedOutcome::Failure(msg.into()));
        self
    }

    /// Script the next turn to return a JSON value (the output is the raw
    /// JSON text, as a real schema turn's stdout would be).
    pub fn script_json(&mut self, json: Value) -> &mut Self {
        self.script
            .lock()
            .unwrap()
            .push_back(ScriptedOutcome::Json {
                json,
                session_id: None,
            });
        self
    }
}

#[async_trait(?Send)]
impl TurnExecutor for ScriptedTurnExecutor {
    async fn run_turn(&self, _req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        let next = self.script.lock().unwrap().pop_front();
        match next {
            Some(ScriptedOutcome::Text { output, session_id }) => Ok(TurnOutcome {
                output,
                exit: Some(0),
                session_id,
                ..TurnOutcome::default()
            }),
            Some(ScriptedOutcome::Json { json, session_id }) => Ok(TurnOutcome {
                output: serde_json::to_string(&json).unwrap_or_default(),
                exit: Some(0),
                json: Some(json),
                session_id,
                usage: None,
            }),
            Some(ScriptedOutcome::Failure(msg)) => anyhow::bail!("{msg}"),
            None => {
                anyhow::bail!("scripted turn executor: no scripted outcome left for the request")
            }
        }
    }
}

/// Re-export under `testing` (the name the tests import).
pub mod testing {
    pub use super::ScriptedTurnExecutor;
}

#[async_trait(?Send)]
impl TurnExecutor for Arc<dyn TurnExecutor> {
    async fn run_turn(&self, req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        (**self).run_turn(req).await
    }

    fn attach_output(
        &self,
        frames: tokio::sync::mpsc::UnboundedSender<gait_core::embed::SinkFrame>,
    ) {
        (**self).attach_output(frames)
    }
}

#[async_trait(?Send)]
impl TurnExecutor for Box<dyn TurnExecutor> {
    async fn run_turn(&self, req: TurnRequest) -> anyhow::Result<TurnOutcome> {
        (**self).run_turn(req).await
    }

    fn attach_output(
        &self,
        frames: tokio::sync::mpsc::UnboundedSender<gait_core::embed::SinkFrame>,
    ) {
        (**self).attach_output(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::wrap_config_error;

    fn wrapped(error: anyhow::Error) -> anyhow::Error {
        wrap_config_error(error)
    }

    #[test]
    fn invalid_config_is_visible_without_losing_its_code() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gait.jsonc"), "{").unwrap();
        let error = gait_core::config::load_config_with(
            dir.path(),
            gait_core::config::ConfigLoadPolicy::Strict,
        )
        .unwrap_err();

        let wrapped = wrapped(error);
        let text = wrapped.to_string();
        assert!(text.contains("gait.config.invalid"));
        assert!(text.contains("gait.jsonc"));
        assert_eq!(
            coded_error::facts_anyhow(&wrapped).code,
            "gait.config.invalid"
        );
    }

    #[test]
    fn uncoded_error_is_unchanged() {
        let error = anyhow::anyhow!("plain error");
        assert_eq!(wrapped(error).to_string(), "plain error");
    }

    fn run_outcome(
        opened: bool,
        last: Option<gait_core::proto::gait::log::v1::turn_result::Outcome>,
    ) -> gait_turn_runner::TurnRunOutcome {
        use gait_core::proto::gait::log::v1::{RunResult, TurnResult};
        gait_turn_runner::TurnRunOutcome {
            completed: !opened,
            opened,
            text: None,
            json: None,
            exit_code: None,
            run_result: Some(RunResult {
                turns: vec![TurnResult {
                    outcome: last,
                    ..TurnResult::default()
                }],
                ..RunResult::default()
            }),
            failure: None,
        }
    }

    /// A killed turn can come back with no exit code, as a normal finish does:
    /// only a cancelled turn or one with no result is "not finished".
    #[test]
    fn a_cancelled_or_resultless_turn_did_not_finish_and_a_done_one_did() {
        use gait_core::proto::gait::log::v1::turn_result::Outcome;
        assert!(super::ended_without_finishing(&run_outcome(
            false,
            Some(Outcome::Cancelled(Default::default()))
        )));
        assert!(super::ended_without_finishing(&run_outcome(true, None)));
        assert!(!super::ended_without_finishing(&run_outcome(
            false,
            Some(Outcome::Done(Default::default()))
        )));
        assert!(!super::ended_without_finishing(&run_outcome(
            false,
            Some(Outcome::Pause(Default::default()))
        )));
    }

    fn turn_with_usage(input: u64) -> gait_core::proto::gait::log::v1::TurnResult {
        use gait_core::proto::gait::log::v1::{TurnResult, TurnTokenUsage};
        TurnResult {
            usage: Some(TurnTokenUsage {
                input,
                output: input + 1,
                cache_read: input + 2,
                cache_write: input + 3,
            }),
            ..TurnResult::default()
        }
    }

    #[test]
    fn usage_of_run_result_is_the_last_turns_counts() {
        use gait_core::proto::gait::log::v1::RunResult;
        let run = RunResult {
            turns: vec![turn_with_usage(10), turn_with_usage(20)],
            ..RunResult::default()
        };
        let usage = super::usage_of_run_result(&run).expect("last turn has usage");
        assert_eq!(usage.input, 20);
        assert_eq!(usage.output, 21);
        assert_eq!(usage.cache_read, 22);
        assert_eq!(usage.cache_write, 23);
    }

    #[test]
    fn usage_of_run_result_is_none_without_turns() {
        use gait_core::proto::gait::log::v1::RunResult;
        assert!(super::usage_of_run_result(&RunResult::default()).is_none());
    }

    #[test]
    fn usage_of_run_result_is_none_when_last_turn_has_no_usage() {
        use gait_core::proto::gait::log::v1::{RunResult, TurnResult};
        let run = RunResult {
            turns: vec![turn_with_usage(10), TurnResult::default()],
            ..RunResult::default()
        };
        assert!(super::usage_of_run_result(&run).is_none());
    }
}

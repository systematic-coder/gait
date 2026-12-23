//! The RunLifecycle state machine: one pure table that decides what may
//! happen next in a run. See the lane design (m1); the run-lifecycle callers
//! route every decision through `transition`.

use state_graph::{machine, Machine};

use crate::proto::gait::log::v1 as pb;
#[cfg(test)]
use crate::proto::gait::log::v1::payload;
use crate::proto::gait::log::v1::Event;

machine! {
    name: RunLifecycle;
    refusals: "gait.run_lifecycle";
    derive: Debug, Clone, PartialEq;

    states  { Closed, Opened, Running, Paused, Done, Cancelled, Failed }
    inputs  { RunOpened, BeginTurn, TurnPaused, TurnDone, TurnCancelled, TurnFailed, RunClosed }

    start: Closed;
    final: [];

    transitions {
        Closed    + RunOpened     => Opened;
        Closed    + BeginTurn     => refused(no_run);
        Closed    + TurnPaused    => refused(no_run);
        Closed    + TurnDone      => refused(no_run);
        Closed    + TurnCancelled => refused(no_run);
        Closed    + TurnFailed    => refused(no_run);
        Closed    + RunClosed     => refused(no_run_to_close);

        Opened    + RunOpened     => refused(run_open);
        Opened    + BeginTurn     => Running;
        Opened    + TurnPaused    => refused(no_run);
        Opened    + TurnDone      => refused(no_run);
        Opened    + TurnCancelled => refused(no_run);
        Opened    + TurnFailed    => refused(no_run);
        Opened    + RunClosed     => refused(no_run_to_close);

        Running   + RunOpened     => refused(run_open);
        Running   + BeginTurn     => refused(turn_open);
        Running   + TurnPaused    => Paused;
        Running   + TurnDone      => Done;
        Running   + TurnCancelled => Cancelled;
        Running   + TurnFailed    => Failed;
        Running   + RunClosed     => refused(no_run_to_close);

        Paused    + RunOpened     => refused(run_open);
        Paused    + BeginTurn     => Running;
        Paused    + TurnPaused    => refused(no_run);
        Paused    + TurnDone      => refused(no_run);
        Paused    + TurnCancelled => refused(no_run);
        Paused    + TurnFailed    => refused(no_run);
        Paused    + RunClosed     => refused(no_run_to_close);

        Done      + RunOpened     => refused(unclosed_run);
        Done      + BeginTurn     => refused(unclosed_run);
        Done      + TurnPaused    => refused(no_turn);
        Done      + TurnDone      => refused(no_turn);
        Done      + TurnCancelled => refused(no_turn);
        Done      + TurnFailed    => refused(no_turn);
        Done      + RunClosed     => Closed;

        Cancelled + RunOpened     => refused(unclosed_run);
        Cancelled + BeginTurn     => refused(unclosed_run);
        Cancelled + TurnPaused    => refused(no_turn);
        Cancelled + TurnDone      => refused(no_turn);
        Cancelled + TurnCancelled => refused(no_turn);
        Cancelled + TurnFailed    => refused(no_turn);
        Cancelled + RunClosed     => Closed;

        Failed    + RunOpened     => refused(unclosed_run);
        Failed    + BeginTurn     => refused(unclosed_run);
        Failed    + TurnPaused    => refused(no_turn);
        Failed    + TurnDone      => refused(no_turn);
        Failed    + TurnCancelled => refused(no_turn);
        Failed    + TurnFailed    => refused(no_turn);
        Failed    + RunClosed     => Closed;
    }
}

/// The log's outcome record becomes the machine's turn-ending input.
pub(crate) fn input_of_outcome(outcome: &pb::turn_result::Outcome) -> Input {
    match outcome {
        pb::turn_result::Outcome::Pause(_) => Input::TurnPaused(TurnPaused),
        pb::turn_result::Outcome::Done(_) => Input::TurnDone(TurnDone),
        pb::turn_result::Outcome::Cancelled(_) => Input::TurnCancelled(TurnCancelled),
        pb::turn_result::Outcome::Failed(_) => Input::TurnFailed(TurnFailed),
    }
}

/// The run's state, read straight from the log's events (per m1):
/// no open run means Closed; an unmatched TurnStart means Running; else the
/// last turn's outcome decides (no turns at all means Opened).
pub(crate) fn state_of_events(events: &[Event]) -> anyhow::Result<State> {
    let Some(active) = active_run_of_events(events)? else {
        return Ok(State::Closed(Closed));
    };
    if active.unmatched_turn.is_some() {
        return Ok(State::Running(Running));
    }
    let Some(outcome) = active.turns.last().and_then(|turn| turn.outcome.as_ref()) else {
        return Ok(State::Opened(Opened));
    };
    Ok(match input_of_outcome(outcome) {
        Input::TurnPaused(TurnPaused) => State::Paused(Paused),
        Input::TurnDone(TurnDone) => State::Done(Done),
        Input::TurnCancelled(TurnCancelled) => State::Cancelled(Cancelled),
        Input::TurnFailed(TurnFailed) => State::Failed(Failed),
        Input::RunOpened(RunOpened) | Input::BeginTurn(BeginTurn) | Input::RunClosed(RunClosed) => {
            unreachable!("input_of_outcome only returns turn-ending inputs")
        }
    })
}

/// The one reader of the open run from the log's events: `None` when no run
/// is open (Closed), the latest `ActiveRun` otherwise. Both `state_of_events`
/// and `close_command` go through it, so there is one owner.
pub(crate) fn active_run_of_events(
    events: &[Event],
) -> anyhow::Result<Option<crate::turn::run_lifecycle::ActiveRun>> {
    crate::turn::run_lifecycle::latest_active_run(events)
}

/// A close was asked for a run that is not the open one (per k1), raised
/// through `coded_error::into_anyhow` like the machine's refusal codes.
#[derive(Debug, coded_error::CodedError)]
#[coded(namespace = "gait.run_lifecycle")]
pub(crate) enum NotTheOpenRun {
    #[coded(code = "not_the_open_run", class = Logical)]
    NotTheOpenRun { asked_for: u32, open: u32 },
}

impl std::fmt::Display for NotTheOpenRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotTheOpenRun { asked_for, open } => write!(
                f,
                "run {asked_for} is not the open run (the open run is {open})"
            ),
        }
    }
}

impl std::error::Error for NotTheOpenRun {}

/// `transition`, but a refusal becomes an error carrying the refusal's
/// stable code, for callers that treat a refusal as a bug or a misue.
pub(crate) fn transition_or_err(state: State, input: Input) -> anyhow::Result<State> {
    match RunLifecycle::transition(state, input) {
        state_graph::Step::Moved(next) => Ok(next),
        state_graph::Step::Refused(_, refusal) => Err(coded_error::into_anyhow(refusal)),
    }
}

/// Replays a log event by event through `transition`. A refusal while
/// replaying a recorded log is a bug, so it is an error here. Test-only: the
/// production readers use `state_of_events`, the single source of truth.
#[cfg(test)]
pub(crate) fn walk(events: &[Event]) -> anyhow::Result<State> {
    let mut state = State::Closed(Closed);
    for event in events {
        let input = match crate::turn::event_kind(event) {
            Some(payload::Kind::RunStart(_)) => Input::RunOpened(RunOpened),
            Some(payload::Kind::TurnStart(_)) => Input::BeginTurn(BeginTurn),
            Some(payload::Kind::TurnResult(result)) => input_of_outcome(
                result
                    .outcome
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("TurnResult {} has no outcome", event.id))?,
            ),
            Some(payload::Kind::RunComplete(_))
            | Some(payload::Kind::RunCancelled(_))
            | Some(payload::Kind::RunFailed(_)) => Input::RunClosed(RunClosed),
            _ => continue,
        };
        state = match RunLifecycle::transition(state, input) {
            state_graph::Step::Moved(next) => next,
            state_graph::Step::Refused(_, refusal) => {
                anyhow::bail!("event {} was refused: {refusal}", event.id)
            }
        };
    }
    Ok(state)
}

/// The one thing a state move can oblige the caller to do: a run ending
/// (Done/Cancelled/Failed + RunClosed => Closed) must be closed with the
/// run-closing block — the ONE owner below, `close_run`, shared by the normal
/// path and the recovery path.
///
/// A `CloseRun` is a token, not a value: it is not `Clone` or `Copy` (one token
/// closes one run), its fields are private, and it can only be minted by
/// [`close_command`], which reads the run's state from the log and runs the
/// machine's own RunClosed transition first. Carrying one therefore proves the
/// close is for the open run, its log state was an ending, and a RunClosed
/// transition happened.
#[derive(Debug)]
pub(crate) struct CloseRun {
    run: u32,
    ending: Ending,
    start_seq: u64,
    baseline_checkpoint: Option<String>,
}

impl CloseRun {
    /// The run the token closes.
    #[cfg(test)]
    pub(crate) fn run(&self) -> u32 {
        self.run
    }

    /// The narrowed ending the token was minted from.
    #[cfg(test)]
    pub(crate) fn ending(&self) -> &Ending {
        &self.ending
    }
}

/// The ending a close token carries, narrowed from the log's final turn
/// outcome: a Pause cannot be an ending, so `close_run`'s match needs no
/// Pause arm.
#[derive(Debug)]
pub(crate) enum Ending {
    #[allow(dead_code)] // carried for the token's payload parity with Failed
    Done(pb::TurnDone),
    #[allow(dead_code)] // carried for the token's payload parity with Failed
    Cancelled(pb::TurnCancelled),
    Failed(pb::TurnFailed),
}

/// The one door to a close token. Reads the run's state from the LOG (the
/// single source of truth — nothing else may mint a token), checks the run
/// index against the open run, checks the state is an ending (Done,
/// Cancelled, Failed), then runs the machine's own RunClosed transition and
/// mints the token from what the log held.
///
/// Order of checks: no open run gives the machine's refusal
/// `no_run_to_close` (e.g. a Paused run, or an already-closed one); a run
/// mismatch gives `not_the_open_run`; then the state check.
pub(crate) fn close_command(events: &[Event], run: u32) -> anyhow::Result<CloseRun> {
    let Some(active) = active_run_of_events(events)? else {
        // No open run: the machine's own refusal (Closed + RunClosed).
        match transition_or_err(State::Closed(Closed), Input::RunClosed(RunClosed)) {
            Err(err) => return Err(err),
            Ok(_) => unreachable!("Closed + RunClosed is refused"),
        }
    };
    if active.index != run {
        return Err(coded_error::into_anyhow(NotTheOpenRun::NotTheOpenRun {
            asked_for: run,
            open: active.index,
        }));
    }
    let state = state_of_events(events)?;
    match &state {
        State::Done(Done) | State::Cancelled(Cancelled) | State::Failed(Failed) => {}
        other => {
            // Not an ending: the machine's own refusal for that state +
            // RunClosed (Paused + RunClosed gives no_run_to_close).
            let refused = match RunLifecycle::transition(state.clone(), Input::RunClosed(RunClosed))
            {
                state_graph::Step::Moved(_) => {
                    unreachable!("{} + RunClosed is never a move", other.name())
                }
                state_graph::Step::Refused(_, refusal) => refusal,
            };
            return Err(coded_error::into_anyhow(refused));
        }
    };
    // The narrowed ending, built from the log's final turn outcome.
    let outcome = active
        .turns
        .last()
        .and_then(|turn| turn.outcome.as_ref())
        .ok_or_else(|| {
            anyhow::anyhow!("run {} is in an ending state but has no turn outcome", run)
        })?;
    let ending = match outcome {
        pb::turn_result::Outcome::Done(done) => Ending::Done(done.clone()),
        pb::turn_result::Outcome::Cancelled(cancelled) => Ending::Cancelled(cancelled.clone()),
        pb::turn_result::Outcome::Failed(failed) => Ending::Failed(failed.clone()),
        pb::turn_result::Outcome::Pause(_) => {
            anyhow::bail!(
                "run {} is in an ending state but its final turn outcome is a Pause",
                run
            )
        }
    };
    // The machine's own RunClosed transition decides the move.
    let closed = transition_or_err(state.clone(), Input::RunClosed(RunClosed))?;
    debug_assert_eq!(closed.name(), "Closed");
    Ok(CloseRun {
        run: active.index,
        ending,
        start_seq: active.start_seq,
        baseline_checkpoint: active.baseline_checkpoint.clone(),
    })
}

/// Everything `close_run` needs: it holds none of it itself (the machine has no
/// data — see m1). The event appends, git, and telemetry stay outside the
/// machine, but the run-closing block is owned here so the two call sites that
/// used to duplicate it cannot drift apart.
pub(crate) struct CloseRunCtx<'a> {
    pub log: &'a crate::turn::SessionLog,
    pub git: &'a crate::turn::SessionGit,
    pub codebase: &'a std::path::Path,
}

/// The run-closing block, in one place: RunFinal checkpoint, RunEndState with
/// dirty files, the summary for Done, then RunComplete / RunCancelled /
/// RunFailed. Perform it for the CloseRun command: the normal path (spine
/// `settle_turn`) and the recovery path (`repair_incomplete_tail`) both reach
/// it through RunClosed (see `close_command`).
pub(crate) fn close_run(ctx: &CloseRunCtx<'_>, command: CloseRun) -> anyhow::Result<()> {
    // The token carries everything: the run, the narrowed ending (built from
    // the log's final turn outcome — a Pause cannot be an ending), the
    // RunStart's seq and the baseline checkpoint. `close_command` read all of
    // it from the log; nothing here can disagree with it.
    let (run, baseline_checkpoint, start_seq) = {
        let CloseRun {
            run,
            baseline_checkpoint,
            start_seq,
            ..
        } = &command;
        (*run, baseline_checkpoint.clone(), *start_seq)
    };
    // The token is tied to ITS log: before the first side effect, re-read the
    // log and confirm the run the token closes is still the one open there —
    // a token minted from a stale or hand-built snapshot must not close.
    let events = ctx.log.events();
    let open = crate::turn::run_lifecycle::latest_active_run(&events)?;
    if open.as_ref().map(|active| active.index) != Some(run)
        || open
            .as_ref()
            .map(|active| active.start_seq)
            .filter(|start| *start == start_seq)
            .is_none()
    {
        return Err(coded_error::into_anyhow(NotTheOpenRun::NotTheOpenRun {
            asked_for: run,
            open: open.map(|active| active.index).unwrap_or(u32::MAX),
        }));
    }
    // Derived, not carried: the window's end is the open run's final
    // TurnResult seq in the log, not whatever the caller said.
    let end_seq = crate::turn::run_machine::final_turn_seq(&events, run).ok_or_else(|| {
        anyhow::anyhow!("run {run} is open in the log but has no final TurnResult event")
    })?;
    let checkpoint = ctx
        .git
        .checkpoint(
            ctx.codebase,
            crate::git::checkpoint::CheckpointBoundary::RunFinal { run },
        )
        .ok()
        .filter(|sha| !sha.is_empty());
    let dirty_files = crate::git::codebase::CodebaseRepo::dirty_files(
        &crate::git::codebase::GitCodebaseRepo,
        ctx.codebase,
    );
    let final_state = pb::RunEndState {
        codebase: Some(pb::CodebaseState {
            hash: crate::git::codebase::CodebaseRepo::head_hash(
                &crate::git::codebase::GitCodebaseRepo,
                ctx.codebase,
            )
            .unwrap_or_default(),
            dirty: !dirty_files.is_empty(),
            dirty_files,
        }),
        checkpoint: checkpoint.clone(),
    };
    let scope = crate::proto::envelope::EventScope::Run { run };
    match command.ending {
        Ending::Done(_) => {
            let changes = match (baseline_checkpoint.as_deref(), checkpoint.as_deref()) {
                (Some(baseline), Some(final_checkpoint)) => ctx
                    .git
                    .diff_between(baseline, final_checkpoint)
                    .ok()
                    .flatten(),
                _ => None,
            };
            let summary = crate::turn::run_summary::build(
                &ctx.log.events(),
                run,
                start_seq,
                end_seq,
                changes,
            );
            ctx.log.append_body(
                crate::proto::events::run_complete(pb::RunComplete {
                    final_state: Some(final_state),
                    summary: Some(summary),
                }),
                scope,
            )?;
        }
        Ending::Cancelled(_) => {
            ctx.log.append_body(
                crate::proto::events::run_cancelled(pb::RunCancelled {
                    final_state: Some(final_state),
                }),
                scope,
            )?;
        }
        Ending::Failed(failed) => {
            ctx.log.append_body(
                crate::proto::events::run_failed(run_failed_event(final_state, &failed)),
                scope,
            )?;
        }
    }
    Ok(())
}

/// The seq of a run's final TurnResult event, or `None` when the run has none.
fn final_turn_seq(events: &[Event], run: u32) -> Option<u64> {
    events
        .iter()
        .rev()
        .find(|event| {
            event.run == Some(run)
                && matches!(
                    crate::turn::event_kind(event),
                    Some(crate::proto::gait::log::v1::payload::Kind::TurnResult(_))
                )
        })
        .map(|event| event.seq)
}

/// The run-level failure event, carrying the reason of the final turn's
/// failure so the exit path can decode it back into a coded error. Only
/// `close_run` needs it (so it stays private to this module — the close guard
/// allows closing builds exactly here and in the events module).
fn run_failed_event(final_state: pb::RunEndState, failed: &pb::TurnFailed) -> pb::RunFailed {
    pb::RunFailed {
        final_state: Some(final_state),
        error_code: failed.error_code.clone(),
        error_class: failed.error_class.clone(),
        message: Some(failed.message.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BeginTurn, Cancelled, Closed, Done, Failed, Input, Opened, Paused, Refusal, RunClosed,
        RunLifecycle, RunOpened, Running, State, TurnCancelled, TurnDone, TurnFailed, TurnPaused,
    };
    use coded_error::CodedError;
    use state_graph::{Machine, Step};

    use super::run_failed_event;
    use crate::proto::gait::log::v1 as pb;

    #[test]
    fn run_failed_copies_the_turn_failure_reason() {
        let failed = pb::TurnFailed {
            reason: "error".into(),
            message: "request failed".into(),
            error_code: Some("gait.provider.timeout".into()),
            error_class: Some("transient".into()),
        };
        let event = run_failed_event(pb::RunEndState::default(), &failed);
        assert_eq!(event.error_code.as_deref(), Some("gait.provider.timeout"));
        assert_eq!(event.error_class.as_deref(), Some("transient"));
        assert_eq!(event.message.as_deref(), Some("request failed"));
    }

    #[test]
    fn run_failed_reason_parses_back_into_a_coded_error() {
        let failed = pb::TurnFailed {
            reason: "error".into(),
            message: "request failed".into(),
            error_code: Some("gait.provider.timeout".into()),
            error_class: Some("transient".into()),
        };
        let event = run_failed_event(pb::RunEndState::default(), &failed);
        let error = coded_error::from_remote(
            event.error_code.as_deref(),
            event
                .error_class
                .as_deref()
                .and_then(|class| class.parse().ok()),
            event.message.clone().unwrap_or_default(),
        );
        assert_eq!(
            coded_error::facts_anyhow(&error).code,
            "gait.provider.timeout"
        );
    }

    #[test]
    fn a_turn_failure_without_a_code_leaves_error_code_and_class_unset() {
        let failed = pb::TurnFailed {
            reason: "coordinator_recovery".into(),
            message: "recovered".into(),
            error_code: None,
            error_class: None,
        };
        let event = run_failed_event(pb::RunEndState::default(), &failed);
        assert_eq!(event.error_code, None);
        assert_eq!(event.error_class, None);
        assert_eq!(event.message.as_deref(), Some("recovered"));
    }

    fn all_inputs() -> Vec<Input> {
        vec![
            Input::RunOpened(RunOpened),
            Input::BeginTurn(BeginTurn),
            Input::TurnPaused(TurnPaused),
            Input::TurnDone(TurnDone),
            Input::TurnCancelled(TurnCancelled),
            Input::TurnFailed(TurnFailed),
            Input::RunClosed(RunClosed),
        ]
    }

    // ── the move rows, written out by name ──────────────────────────────

    #[test]
    fn closed_run_opened_is_opened() {
        assert_eq!(
            RunLifecycle::transition(State::Closed(Closed), Input::RunOpened(RunOpened)),
            Step::Moved(State::Opened(Opened))
        );
    }

    #[test]
    fn opened_begin_turn_is_running() {
        assert_eq!(
            RunLifecycle::transition(State::Opened(Opened), Input::BeginTurn(BeginTurn)),
            Step::Moved(State::Running(Running))
        );
    }

    #[test]
    fn paused_begin_turn_is_running() {
        assert_eq!(
            RunLifecycle::transition(State::Paused(Paused), Input::BeginTurn(BeginTurn)),
            Step::Moved(State::Running(Running))
        );
    }

    #[test]
    fn running_turn_paused_is_paused() {
        assert_eq!(
            RunLifecycle::transition(State::Running(Running), Input::TurnPaused(TurnPaused)),
            Step::Moved(State::Paused(Paused))
        );
    }

    #[test]
    fn running_turn_done_is_done() {
        assert_eq!(
            RunLifecycle::transition(State::Running(Running), Input::TurnDone(TurnDone)),
            Step::Moved(State::Done(Done))
        );
    }

    #[test]
    fn running_turn_cancelled_is_cancelled() {
        assert_eq!(
            RunLifecycle::transition(State::Running(Running), Input::TurnCancelled(TurnCancelled)),
            Step::Moved(State::Cancelled(Cancelled))
        );
    }

    #[test]
    fn running_turn_failed_is_failed() {
        assert_eq!(
            RunLifecycle::transition(State::Running(Running), Input::TurnFailed(TurnFailed)),
            Step::Moved(State::Failed(Failed))
        );
    }

    #[test]
    fn done_run_closed_is_closed() {
        assert_eq!(
            RunLifecycle::transition(State::Done(Done), Input::RunClosed(RunClosed)),
            Step::Moved(State::Closed(Closed))
        );
    }

    #[test]
    fn refusal_codes_name_the_reason() {
        assert_eq!(Refusal::TurnOpen.code(), "gait.run_lifecycle.turn_open");
        assert_eq!(Refusal::NoTurn.code(), "gait.run_lifecycle.no_turn");
        assert_eq!(
            Refusal::UnclosedRun.code(),
            "gait.run_lifecycle.unclosed_run"
        );
        assert_eq!(Refusal::NoRun.code(), "gait.run_lifecycle.no_run");
        assert_eq!(Refusal::RunOpen.code(), "gait.run_lifecycle.run_open");
        assert_eq!(
            Refusal::NoRunToClose.code(),
            "gait.run_lifecycle.no_run_to_close"
        );
    }

    // ── every (state, input) pair, from ONE table ───────────────────────

    type Expected = Step<State, Refusal>;

    fn table() -> Vec<(&'static str, Input, Expected)> {
        let mv = |s: State| Expected::Moved(s);
        let rj = |s: State, r: Refusal| Expected::Refused(s, r);
        // A turn ending while not in Running hands the same state back.
        let no_turn_row = |s: State| {
            vec![
                (
                    Input::TurnPaused(TurnPaused),
                    rj(s.clone(), Refusal::NoTurn),
                ),
                (Input::TurnDone(TurnDone), rj(s.clone(), Refusal::NoTurn)),
                (
                    Input::TurnCancelled(TurnCancelled),
                    rj(s.clone(), Refusal::NoTurn),
                ),
                (
                    Input::TurnFailed(TurnFailed),
                    rj(s.clone(), Refusal::NoTurn),
                ),
            ]
            .into_iter()
            .map(move |(i, e)| (s.name(), i, e))
        };
        let no_run_row = |s: State| {
            vec![
                (Input::TurnPaused(TurnPaused), rj(s.clone(), Refusal::NoRun)),
                (Input::TurnDone(TurnDone), rj(s.clone(), Refusal::NoRun)),
                (
                    Input::TurnCancelled(TurnCancelled),
                    rj(s.clone(), Refusal::NoRun),
                ),
                (Input::TurnFailed(TurnFailed), rj(s.clone(), Refusal::NoRun)),
            ]
            .into_iter()
            .map(move |(i, e)| (s.name(), i, e))
        };

        let mut rows: Vec<(&'static str, Input, Expected)> = Vec::new();
        let mut push = |name: &'static str, i: Input, e: Expected| rows.push((name, i, e));

        // Closed
        push(
            "Closed",
            Input::RunOpened(RunOpened),
            mv(State::Opened(Opened)),
        );
        push(
            "Closed",
            Input::BeginTurn(BeginTurn),
            rj(State::Closed(Closed), Refusal::NoRun),
        );
        for (_, i, e) in no_run_row(State::Closed(Closed)) {
            push("Closed", i, e);
        }
        push(
            "Closed",
            Input::RunClosed(RunClosed),
            rj(State::Closed(Closed), Refusal::NoRunToClose),
        );

        // Opened
        push(
            "Opened",
            Input::RunOpened(RunOpened),
            rj(State::Opened(Opened), Refusal::RunOpen),
        );
        push(
            "Opened",
            Input::BeginTurn(BeginTurn),
            mv(State::Running(Running)),
        );
        for (_, i, e) in no_run_row(State::Opened(Opened)) {
            push("Opened", i, e);
        }
        push(
            "Opened",
            Input::RunClosed(RunClosed),
            rj(State::Opened(Opened), Refusal::NoRunToClose),
        );

        // Running
        push(
            "Running",
            Input::RunOpened(RunOpened),
            rj(State::Running(Running), Refusal::RunOpen),
        );
        push(
            "Running",
            Input::BeginTurn(BeginTurn),
            rj(State::Running(Running), Refusal::TurnOpen),
        );
        push(
            "Running",
            Input::TurnPaused(TurnPaused),
            mv(State::Paused(Paused)),
        );
        push("Running", Input::TurnDone(TurnDone), mv(State::Done(Done)));
        push(
            "Running",
            Input::TurnCancelled(TurnCancelled),
            mv(State::Cancelled(Cancelled)),
        );
        push(
            "Running",
            Input::TurnFailed(TurnFailed),
            mv(State::Failed(Failed)),
        );
        push(
            "Running",
            Input::RunClosed(RunClosed),
            rj(State::Running(Running), Refusal::NoRunToClose),
        );

        // Paused
        push(
            "Paused",
            Input::RunOpened(RunOpened),
            rj(State::Paused(Paused), Refusal::RunOpen),
        );
        push(
            "Paused",
            Input::BeginTurn(BeginTurn),
            mv(State::Running(Running)),
        );
        for (_, i, e) in no_run_row(State::Paused(Paused)) {
            push("Paused", i, e);
        }
        push(
            "Paused",
            Input::RunClosed(RunClosed),
            rj(State::Paused(Paused), Refusal::NoRunToClose),
        );

        // Done / Cancelled / Failed: identical rows.
        for (name, state) in [
            ("Done", State::Done(Done)),
            ("Cancelled", State::Cancelled(Cancelled)),
            ("Failed", State::Failed(Failed)),
        ] {
            push(
                name,
                Input::RunOpened(RunOpened),
                rj(state.clone(), Refusal::UnclosedRun),
            );
            push(
                name,
                Input::BeginTurn(BeginTurn),
                rj(state.clone(), Refusal::UnclosedRun),
            );
            for (_, i, e) in no_turn_row(state.clone()) {
                push(name, i, e);
            }
            push(name, Input::RunClosed(RunClosed), mv(State::Closed(Closed)));
        }

        rows
    }

    #[test]
    fn every_state_input_pair_matches_the_table() {
        let rows = table();
        assert_eq!(rows.len(), 7 * 7, "one row per (state, input) pair");
        for (name, input, expected) in rows {
            let state = match name {
                "Closed" => State::Closed(Closed),
                "Opened" => State::Opened(Opened),
                "Running" => State::Running(Running),
                "Paused" => State::Paused(Paused),
                "Done" => State::Done(Done),
                "Cancelled" => State::Cancelled(Cancelled),
                "Failed" => State::Failed(Failed),
                other => unreachable!("unknown state name {other}"),
            };
            assert_eq!(
                RunLifecycle::transition(state, input.clone()),
                expected,
                "{name} + {}",
                input.name()
            );
        }
    }

    // ── diagram ─────────────────────────────────────────────────────────

    #[test]
    fn diagram_is_current() {
        state_graph_diagram::assert_diagram_current::<RunLifecycle>(
            "src/turn/run_machine.diag.json",
        );
    }

    // ── property: random input sequences from every state ───────────────

    /// The only moves the design allows.
    const ALLOWED_MOVES: &[(&str, &str, &str)] = &[
        ("Closed", "RunOpened", "Opened"),
        ("Opened", "BeginTurn", "Running"),
        ("Paused", "BeginTurn", "Running"),
        ("Running", "TurnPaused", "Paused"),
        ("Running", "TurnDone", "Done"),
        ("Running", "TurnCancelled", "Cancelled"),
        ("Running", "TurnFailed", "Failed"),
        ("Done", "RunClosed", "Closed"),
        ("Cancelled", "RunClosed", "Closed"),
        ("Failed", "RunClosed", "Closed"),
    ];

    #[test]
    fn random_sequences_never_panic_and_only_take_allowed_moves() {
        use rand::{rngs::StdRng, Rng, SeedableRng};

        let mut rng = StdRng::seed_from_u64(0x5EED_C0DE);
        let starts = [
            State::Closed(Closed),
            State::Opened(Opened),
            State::Running(Running),
            State::Paused(Paused),
            State::Done(Done),
            State::Cancelled(Cancelled),
            State::Failed(Failed),
        ];
        let inputs = all_inputs();

        for start in &starts {
            for _seq in 0..200 {
                let mut state = start.clone();
                for _step in 0..16 {
                    let input = inputs[rng.gen_range(0..inputs.len())].clone();
                    let before = state.name().to_string();
                    match RunLifecycle::transition(state, input.clone()) {
                        Step::Moved(next) => {
                            let after = next.name().to_string();
                            assert!(
                                ALLOWED_MOVES.iter().any(|(s, i, t)| {
                                    *s == before && *i == input.name() && *t == after
                                }),
                                "move not in the table: {before} + {} => {after}",
                                input.name()
                            );
                            if after == "Closed" {
                                assert_eq!(
                                    input.name(),
                                    "RunClosed",
                                    "Closed is re-entered only through RunClosed"
                                );
                            }
                            state = next;
                        }
                        Step::Refused(same, _) => {
                            assert_eq!(same.name(), before, "a refusal keeps the state");
                            state = same;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod replay_tests {
    use super::{
        input_of_outcome, state_of_events, walk, Cancelled, Closed, Done, Failed, Opened, Paused,
        Running, State,
    };
    use crate::proto::gait::log::v1 as pb;
    use crate::proto::gait::log::v1::{payload, Event};
    use crate::turn::run_lifecycle::fold_run_result;
    use std::path::PathBuf;

    fn logs_dir() -> PathBuf {
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("crates/gait-state/tests/fixtures/logs")
    }

    fn read_log(path: &PathBuf) -> Vec<Event> {
        let text = std::fs::read_to_string(path).unwrap();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("fixture line parses"))
            .collect()
    }

    fn latest_run_index(events: &[Event]) -> Option<u32> {
        events
            .iter()
            .rev()
            .find_map(|event| match crate::turn::event_kind(event) {
                Some(payload::Kind::RunStart(start)) => Some(start.index),
                _ => None,
            })
    }

    #[test]
    fn replaying_every_recorded_log_agrees_with_the_machine() {
        let mut seen = 0;
        for entry in std::fs::read_dir(logs_dir()).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            seen += 1;
            let events = read_log(&path);
            for n in 0..=events.len() {
                let prefix = &events[..n];
                let from_walk = walk(prefix)
                    .unwrap_or_else(|e| panic!("{} prefix {n}: walk failed: {e}", path.display()));
                let from_state = state_of_events(prefix).unwrap_or_else(|e| {
                    panic!("{} prefix {n}: state_of_events failed: {e}", path.display())
                });
                assert_eq!(
                    from_walk,
                    from_state,
                    "{} prefix {n}: walk and state_of_events disagree",
                    path.display()
                );

                // A zero-turn Opened or Running run has no RunResult
                // (validate_run_result requires at least one turn); every
                // other state — including Closed — must agree with
                // fold_run_result.
                if matches!(from_state, State::Opened(_) | State::Running(_))
                    || latest_run_index(prefix).is_none()
                {
                    continue;
                }
                let run = latest_run_index(prefix).unwrap();
                let folded = fold_run_result(prefix, run)
                    .unwrap_or_else(|e| panic!("{} prefix {n}: fold failed: {e}", path.display()));
                // A closing event for this run means Closed; without one the
                // fold carries the ending itself — Paused, or the unclosed
                // Done/Cancelled/Failed tail, which fold_run_result derives
                // from the machine (`state_of_events`), so each must agree
                // with the machine's state.
                let closed = prefix.iter().any(|event| {
                    event.run == Some(run)
                        && matches!(
                            crate::turn::event_kind(event),
                            Some(payload::Kind::RunComplete(_))
                                | Some(payload::Kind::RunCancelled(_))
                                | Some(payload::Kind::RunFailed(_))
                        )
                });
                // A closed run must be closed by the kind matching the final
                // turn's outcome, and the fold must carry that kind back.
                if closed {
                    let final_outcome = prefix
                        .iter()
                        .filter(|event| event.run == Some(run))
                        .filter_map(|event| match crate::turn::event_kind(event) {
                            Some(payload::Kind::TurnResult(result)) => result.outcome.clone(),
                            _ => None,
                        })
                        .next_back()
                        .expect("a closed run has a final turn outcome");
                    let closing_kind = prefix
                        .iter()
                        .rev()
                        .find_map(|event| {
                            if event.run != Some(run) {
                                return None;
                            }
                            match crate::turn::event_kind(event) {
                                Some(payload::Kind::RunComplete(_)) => Some("Complete"),
                                Some(payload::Kind::RunCancelled(_)) => Some("Cancelled"),
                                Some(payload::Kind::RunFailed(_)) => Some("Failed"),
                                _ => None,
                            }
                        })
                        .expect("a closed run has a closing event");
                    let outcome_kind = match final_outcome {
                        pb::turn_result::Outcome::Done(_) => "Complete",
                        pb::turn_result::Outcome::Cancelled(_) => "Cancelled",
                        pb::turn_result::Outcome::Failed(_) => "Failed",
                        pb::turn_result::Outcome::Pause(_) => {
                            panic!(
                                "{} prefix {n}: a closed run's final turn is a Pause",
                                path.display()
                            )
                        }
                    };
                    assert_eq!(
                        closing_kind, outcome_kind,
                        "{} prefix {n}: the closing event's kind does not match the final turn's outcome",
                        path.display()
                    );
                }
                let folded_state = match folded.state.as_ref().expect("folded run has a state") {
                    _ if closed => State::Closed(Closed),
                    pb::run_result::State::Paused(_) => State::Paused(Paused),
                    pb::run_result::State::Complete(_) => State::Done(Done),
                    pb::run_result::State::Cancelled(_) => State::Cancelled(Cancelled),
                    pb::run_result::State::Failed(_) => State::Failed(Failed),
                };
                assert_eq!(
                    from_state,
                    folded_state,
                    "{} prefix {n}: machine and fold_run_result disagree",
                    path.display()
                );
            }
        }
        assert!(seen >= 8, "the recorded logs are present");
    }

    #[test]
    fn an_unmatched_turn_start_recovers_to_failed_then_closed() {
        use crate::proto::envelope::{mint, EventScope};

        let mut events: Vec<Event> = Vec::new();
        let push = |events: &mut Vec<Event>, body: pb::event::Body, scope: EventScope| {
            events.push(mint(body, events.last(), scope));
        };
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-a".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Run { run: 0 },
        );
        assert_eq!(walk(&events).unwrap(), State::Opened(Opened));
        push(
            &mut events,
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "t0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
        );
        assert_eq!(walk(&events).unwrap(), State::Running(Running));

        // No TurnResult: the crash tail the 8 real logs never hold. Recovery
        // closes the turn as failed, then the run.
        push(
            &mut events,
            crate::proto::events::turn_result(pb::TurnResult {
                turn_id: "t0".into(),
                index: 0,
                outcome: Some(pb::turn_result::Outcome::Failed(pb::TurnFailed {
                    reason: "coordinator_recovery".into(),
                    message: "recovered".into(),
                    ..Default::default()
                })),
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
        );
        assert_eq!(walk(&events).unwrap(), State::Failed(Failed));
        push(
            &mut events,
            crate::proto::events::run_failed(Default::default()),
            EventScope::Run { run: 0 },
        );
        assert_eq!(walk(&events).unwrap(), State::Closed(Closed));

        // And an unclosed Done tail stays Done until RunComplete arrives.
        let mut events = Vec::new();
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-b".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Run { run: 0 },
        );
        push(
            &mut events,
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "t0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
        );
        push(
            &mut events,
            crate::proto::events::turn_result(pb::TurnResult {
                turn_id: "t0".into(),
                index: 0,
                steps: vec![pb::StepResult::default()],
                outcome: Some(pb::turn_result::Outcome::Done(pb::TurnDone::default())),
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
        );
        assert_eq!(walk(&events).unwrap(), State::Done(Done));
    }

    #[test]
    fn input_of_outcome_maps_every_outcome() {
        use super::{Input, TurnCancelled, TurnDone, TurnFailed, TurnPaused};
        let cases = [
            (
                pb::turn_result::Outcome::Pause(pb::TurnPause::default()),
                Input::TurnPaused(TurnPaused),
            ),
            (
                pb::turn_result::Outcome::Done(pb::TurnDone::default()),
                Input::TurnDone(TurnDone),
            ),
            (
                pb::turn_result::Outcome::Cancelled(pb::TurnCancelled::default()),
                Input::TurnCancelled(TurnCancelled),
            ),
            (
                pb::turn_result::Outcome::Failed(pb::TurnFailed::default()),
                Input::TurnFailed(TurnFailed),
            ),
        ];
        for (outcome, expected) in cases {
            assert_eq!(input_of_outcome(&outcome), expected);
        }
    }
}

#[cfg(test)]
mod close_tests {
    use super::{close_command, CloseRunCtx, Ending};
    use crate::proto::envelope::EventScope;
    use crate::proto::gait::log::v1 as pb;
    use crate::proto::gait::log::v1::Event;
    use static_assertions::assert_not_impl_any;
    use std::path::Path;

    /// Guard, not a behaviour test: it passes on its first run. If someone
    /// later adds `Clone`, `Copy` or `Default` to `CloseRun` — or a public
    /// constructor outside this module — this fails to compile.
    #[test]
    fn close_run_token_is_not_clone_or_default() {
        assert_not_impl_any!(super::CloseRun: Clone, Copy, Default);
    }

    fn outcome_of(ending: &str) -> pb::turn_result::Outcome {
        match ending {
            "Done" => pb::turn_result::Outcome::Done(pb::TurnDone::default()),
            "Cancelled" => pb::turn_result::Outcome::Cancelled(pb::TurnCancelled::default()),
            _ => pb::turn_result::Outcome::Failed(pb::TurnFailed {
                reason: "error".into(),
                message: "boom".into(),
                ..Default::default()
            }),
        }
    }

    /// A one-run log whose state, read by `state_of_events`, is the named
    /// ending (or "Paused"). Reuses the shared test helper in run_lifecycle.
    fn log_in_ending(ending: &str) -> crate::turn::SessionLog {
        crate::turn::run_lifecycle::tests::log_in_state(ending)
    }

    #[test]
    fn close_command_mints_a_token_for_each_ending_and_refuses_the_rest() {
        // Each ending state mints a token whose narrowed ending matches.
        for ending in ["Done", "Cancelled", "Failed"] {
            let log = log_in_ending(ending);
            let token = close_command(&log.events(), 0)
                .unwrap_or_else(|e| panic!("{ending}: close_command failed: {e}"));
            assert_eq!(token.run(), 0);
            match (ending, token.ending()) {
                ("Done", Ending::Done(_))
                | ("Cancelled", Ending::Cancelled(_))
                | ("Failed", Ending::Failed(_)) => {}
                other => panic!("{ending}: wrong narrowed ending {other:?}"),
            }
            assert_eq!(
                log.events().len(),
                3,
                "close_command appends nothing (the caller closes)"
            );
        }

        // Every non-ending state is refused with the machine's own refusal.
        // (Paused and Closed refusals are pinned by `a_paused_run_cannot_be_closed`
        // and `a_second_close_of_a_closed_run_is_refused`.)
        for state in ["Opened", "Running"] {
            let log = crate::turn::run_lifecycle::tests::log_in_state(state);
            let before = log.events().len();
            let err = close_command(&log.events(), 0).expect_err("a non-ending state is refused");
            assert_eq!(
                coded_error::facts_anyhow(&err).code,
                "gait.run_lifecycle.no_run_to_close",
                "{state} is refused with the machine's own refusal: {err}"
            );
            assert_eq!(
                log.events().len(),
                before,
                "a refused close appends nothing"
            );
        }
    }

    /// The checks in `close_command` run in the brief's order: no open run
    /// (the machine's `no_run_to_close` refusal), then run mismatch
    /// (`not_the_open_run`), then the ending-state check. An open Paused run
    /// asked for the wrong index must hit the mismatch first, not the
    /// state check.
    #[test]
    fn the_run_mismatch_is_checked_before_the_state() {
        let log = log_in_ending("Paused");
        let before = log.events().len();
        let err = close_command(&log.events(), 1).expect_err("run 0 is not the open run");
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.run_lifecycle.not_the_open_run",
            "the run mismatch wins over the Paused state check: {err}"
        );
        assert_eq!(
            log.events().len(),
            before,
            "a refused close appends nothing"
        );
    }

    #[test]
    fn a_paused_run_cannot_be_closed() {
        let log = log_in_ending("Paused");
        let before = log.events().len();
        let err = close_command(&log.events(), 0).expect_err("a Paused run is resumed, not closed");
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.run_lifecycle.no_run_to_close",
            "Paused + RunClosed is the machine's no_run_to_close refusal: {err}"
        );
        assert_eq!(
            log.events().len(),
            before,
            "a refused close appends nothing"
        );
    }

    #[test]
    fn a_second_close_of_a_closed_run_is_refused() {
        let codebase = tempfile::TempDir::new().unwrap();
        let git = crate::turn::SessionGit::null();
        let path: &Path = codebase.path();

        let log = log_in_ending("Done");
        let token = close_command(&log.events(), 0).unwrap();
        super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
            },
            token,
        )
        .unwrap();

        let before = log.events().len();
        let err =
            close_command(&log.events(), 0).expect_err("a closed run has no open run to close");
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.run_lifecycle.no_run_to_close",
            "a second close is the machine's no_run_to_close refusal: {err}"
        );
        assert_eq!(
            log.events().len(),
            before,
            "a refused close appends nothing"
        );
    }

    #[test]
    fn a_token_for_another_run_is_refused() {
        let codebase = tempfile::TempDir::new().unwrap();
        let git = crate::turn::SessionGit::null();
        let path: &Path = codebase.path();

        // Run 0: closed (Done then RunComplete). Run 1: open, Done.
        let log = log_in_ending("Done");
        let token = close_command(&log.events(), 0).unwrap();
        super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
            },
            token,
        )
        .unwrap();
        // Open run 1.
        let _start = log
            .append_body(
                crate::proto::events::run_start(pb::RunStart {
                    run_id: "run-b".into(),
                    index: 1,
                    ..Default::default()
                }),
                EventScope::Run { run: 1 },
            )
            .unwrap();
        log.append_body(
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "t0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 1, turn: 0 },
        )
        .unwrap();
        log.append_body(
            crate::proto::events::turn_result(pb::TurnResult {
                turn_id: "t0".into(),
                index: 0,
                steps: vec![pb::StepResult::default()],
                outcome: Some(outcome_of("Done")),
                ..Default::default()
            }),
            EventScope::Turn { run: 1, turn: 0 },
        )
        .unwrap();

        // Ask for run 0 while run 1 is open.
        let before = log.events().len();
        let err = close_command(&log.events(), 0).expect_err("run 0 is not the open run");
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.run_lifecycle.not_the_open_run",
            "a run mismatch is not_the_open_run: {err}"
        );
        assert_eq!(
            log.events().len(),
            before,
            "a refused close appends nothing"
        );
        // The open run itself can still be closed, for the right index; the
        // token carries the RunStart's seq as the summary window's start.
        let token = close_command(&log.events(), 1).unwrap();
        assert_eq!(token.run(), 1);
        super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
            },
            token,
        )
        .unwrap();
    }

    /// Two tokens minted from the same events snapshot both claim the same
    /// open run, but only the first close wins: `close_run` re-reads the log
    /// before its first side effect, and after the first close the log holds
    /// no open run — so the second token is refused with `not_the_open_run`
    /// and nothing is appended.
    #[test]
    fn two_tokens_from_one_snapshot_close_the_run_once() {
        let codebase = tempfile::TempDir::new().unwrap();
        let git = crate::turn::SessionGit::null();
        let path: &Path = codebase.path();

        let log = log_in_ending("Done");
        let snapshot = log.events();
        let first = close_command(&snapshot, 0).unwrap();
        let second = close_command(&snapshot, 0).unwrap();

        super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
            },
            first,
        )
        .unwrap();
        let closed_len = log.events().len();
        assert!(
            closed_len > snapshot.len(),
            "the first close appended the run-closing event"
        );

        let err = super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
            },
            second,
        )
        .expect_err("the second token is refused: its run is no longer open");
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.run_lifecycle.not_the_open_run",
            "a stale token is not_the_open_run: {err}"
        );
        assert_eq!(
            log.events().len(),
            closed_len,
            "the refused close appends nothing"
        );
    }

    /// A token minted from a snapshot a caller built by hand — never a real
    /// log — cannot close: `close_run` reads the ctx's log, and when that log
    /// holds no open run at all, the token is refused with `not_the_open_run`
    /// before any append.
    #[test]
    fn a_token_for_a_hand_built_snapshot_is_refused() {
        use crate::proto::events;

        let codebase = tempfile::TempDir::new().unwrap();
        let git = crate::turn::SessionGit::null();
        let path: &Path = codebase.path();

        // A hand-built snapshot: one open run 0, Done — never a real log.
        let mut events = Vec::new();
        let mut prev = None;
        let push = |body: crate::proto::gait::log::v1::event::Body,
                    scope: EventScope,
                    events: &mut Vec<Event>,
                    prev: &mut Option<Event>| {
            let evt = crate::proto::envelope::mint(body, prev.as_ref(), scope);
            *prev = Some(evt.clone());
            events.push(evt);
        };
        push(
            events::run_start(pb::RunStart {
                run_id: "run-a".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Run { run: 0 },
            &mut events,
            &mut prev,
        );
        push(
            events::turn_start(pb::TurnStart {
                turn_id: "t0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
            &mut events,
            &mut prev,
        );
        push(
            events::turn_result(pb::TurnResult {
                turn_id: "t0".into(),
                index: 0,
                steps: vec![pb::StepResult::default()],
                outcome: Some(outcome_of("Done")),
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
            &mut events,
            &mut prev,
        );
        let token = close_command(&events, 0).expect("the hand-built snapshot is a valid ending");

        // But the ctx's log is empty: nothing is open there, so the close is
        // refused before its first side effect.
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        let err = super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
            },
            token,
        )
        .expect_err("a token from a hand-built snapshot is refused");
        assert_eq!(
            coded_error::facts_anyhow(&err).code,
            "gait.run_lifecycle.not_the_open_run",
            "no open run in the log is not_the_open_run: {err}"
        );
        assert!(log.events().is_empty(), "the refused close appends nothing");
    }

    #[test]
    fn the_normal_close_and_the_recovery_close_write_the_same_closing_event() {
        use crate::turn::run_lifecycle::{repair_incomplete_tail, ActiveRun};
        use crate::turn::SessionGit;

        for ending in ["Done", "Cancelled", "Failed"] {
            let codebase = tempfile::TempDir::new().unwrap();
            let git = SessionGit::null();
            let path: &Path = codebase.path();

            // Normal path: the spine appended the final TurnResult, then mints
            // the token from the log (`close_command`) and closes.
            let log = log_in_ending(ending);
            let token = close_command(&log.events(), 0).unwrap();
            super::close_run(
                &CloseRunCtx {
                    log: &log,
                    git: &git,
                    codebase: path,
                },
                token,
            )
            .unwrap();

            // Recovery path: the same final turn found unclosed after a
            // restart; `repair_incomplete_tail` mints the token itself from
            // the log and closes. Same final turn, same closing block — only
            // the route differs.
            let (log2, _start_seq) = {
                let log2 = log_in_ending(ending);
                let events = log2.events();
                let start_seq = events
                    .iter()
                    .find_map(|event| match crate::turn::event_kind(event) {
                        Some(crate::proto::gait::log::v1::payload::Kind::RunStart(_)) => {
                            Some(event.seq)
                        }
                        _ => None,
                    })
                    .unwrap();
                let last_turn = events
                    .iter()
                    .rev()
                    .find_map(|event| match crate::turn::event_kind(event) {
                        Some(crate::proto::gait::log::v1::payload::Kind::TurnResult(result)) => {
                            Some(result.clone())
                        }
                        _ => None,
                    })
                    .unwrap();
                let active = ActiveRun {
                    run_id: "run-a".into(),
                    index: 0,
                    baseline_checkpoint: None,
                    turns: vec![last_turn],
                    unmatched_turn: None,
                    start_seq,
                };
                repair_incomplete_tail(
                    &log2,
                    &git,
                    path,
                    &active,
                    &crate::turn::run_lifecycle::FailureCause::recovery(),
                )
                .unwrap();
                (log2, start_seq)
            };

            let normal = log.events().pop().expect("normal log has a closing event");
            let recovered = log2
                .events()
                .pop()
                .expect("recovery log has a closing event");
            assert_eq!(
                normal.body, recovered.body,
                "{ending}: the closing event's payload must be identical"
            );
        }
    }
}

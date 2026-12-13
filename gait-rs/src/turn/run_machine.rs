//! The RunLifecycle state machine: one pure table that decides what may
//! happen next in a run. See the lane design (m1); the run-lifecycle callers
//! route every decision through `transition`.

use state_graph::{machine, Machine};

use crate::proto::gait::log::v1 as pb;
use crate::proto::gait::log::v1::Event;
#[cfg(test)]
use crate::proto::gait::log::v1::payload;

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
    let Some(active) = crate::turn::run_lifecycle::latest_active_run(events)? else {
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
            Some(payload::Kind::TurnResult(result)) => input_of_outcome(result.outcome.as_ref().ok_or_else(|| {
                anyhow::anyhow!("TurnResult {} has no outcome", event.id)
            })?),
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
/// closes one run), its field is private, and it can only be minted by
/// [`close_command`], which runs the machine's own RunClosed transition first.
/// Carrying one therefore proves a RunClosed transition happened — but NOT
/// that the state was read from the log.
#[derive(Debug)]
pub(crate) struct CloseRun {
    ending: State,
}

impl CloseRun {
    /// The ending state the token was minted from.
    pub(crate) fn ending(&self) -> &State {
        &self.ending
    }
}

/// `actions(old, new)`, pure. Keyed on the state LEFT (`ending`): a recovered
/// unclosed tail never re-enters Done/Cancelled/Failed, so both the normal and
/// the recovery path reach this through RunClosed.
fn actions(old: State, new: State) -> Option<CloseRun> {
    match (&old, &new) {
        (State::Done(_) | State::Cancelled(_) | State::Failed(_), State::Closed(_)) => {
            Some(CloseRun { ending: old })
        }
        _ => None,
    }
}

/// The one door to a close token: run the machine's own RunClosed transition
/// from `ending` (a non-ending state is refused with the machine's refusal),
/// then mint the token from `actions(old, new)`.
pub(crate) fn close_command(ending: State) -> anyhow::Result<CloseRun> {
    let closed = transition_or_err(ending.clone(), Input::RunClosed(RunClosed))?;
    Ok(actions(ending, closed).expect("an ending + RunClosed always yields a CloseRun command"))
}

/// Everything `close_run` needs: it holds none of it itself (the machine has no
/// data — see m1). The event appends, git, and telemetry stay outside the
/// machine, but the run-closing block is owned here so the two call sites that
/// used to duplicate it cannot drift apart.
pub(crate) struct CloseRunCtx<'a> {
    pub log: &'a crate::turn::SessionLog,
    pub git: &'a crate::turn::SessionGit,
    pub codebase: &'a std::path::Path,
    pub run: u32,
    pub baseline_checkpoint: Option<String>,
    /// The RunStart's seq (the summary's window start).
    pub start_seq: u64,
    /// The seq of the run's final TurnResult event (the window's end).
    pub end_seq: u64,
    /// The final turn's outcome — Done/Cancelled/Failed, never Pause.
    pub outcome: &'a pb::turn_result::Outcome,
}

/// The run-closing block, in one place: RunFinal checkpoint, RunEndState with
/// dirty files, the summary for Done, then RunComplete / RunCancelled /
/// RunFailed. Perform it for the CloseRun command: the normal path (spine
/// `settle_turn`) and the recovery path (`repair_incomplete_tail`) both reach
/// it through RunClosed (see `close_command`).
pub(crate) fn close_run(ctx: &CloseRunCtx<'_>, command: CloseRun) -> anyhow::Result<()> {
    // First, before any side effect: the token's ending must match the
    // outcome the log records (Done/Cancelled/Failed, never Pause).
    let ending = command.ending();
    let outcome_matches = match (&ctx.outcome, ending) {
        (pb::turn_result::Outcome::Done(_), State::Done(_))
        | (pb::turn_result::Outcome::Cancelled(_), State::Cancelled(_))
        | (pb::turn_result::Outcome::Failed(_), State::Failed(_)) => true,
        _ => false,
    };
    if !outcome_matches {
        anyhow::bail!(
            "the close token's ending ({}) does not match the run's outcome ({:?})",
            ending.name(),
            ctx.outcome
        );
    }
    let checkpoint = ctx
        .git
        .checkpoint(
            ctx.codebase,
            crate::git::checkpoint::CheckpointBoundary::RunFinal { run: ctx.run },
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
    let scope = crate::proto::envelope::EventScope::Run { run: ctx.run };
    match ctx.outcome {
        pb::turn_result::Outcome::Done(_) => {
            let changes = match (ctx.baseline_checkpoint.as_deref(), checkpoint.as_deref()) {
                (Some(baseline), Some(final_checkpoint)) => {
                    ctx.git.diff_between(baseline, final_checkpoint).ok().flatten()
                }
                _ => None,
            };
            let summary = crate::turn::run_summary::build(
                &ctx.log.events(),
                ctx.run,
                ctx.start_seq,
                ctx.end_seq,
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
        pb::turn_result::Outcome::Cancelled(_) => {
            ctx.log.append_body(
                crate::proto::events::run_cancelled(pb::RunCancelled {
                    final_state: Some(final_state),
                }),
                scope,
            )?;
        }
        pb::turn_result::Outcome::Failed(failed) => {
            ctx.log.append_body(
                crate::proto::events::run_failed(run_failed_event(final_state, failed)),
                scope,
            )?;
        }
        pb::turn_result::Outcome::Pause(_) => {
            anyhow::bail!("a paused run is resumed, not closed")
        }
    }
    Ok(())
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
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("crates/gait-state/tests/fixtures/logs")
    }

    fn read_log(path: &PathBuf) -> Vec<Event> {
        let text = std::fs::read_to_string(path).unwrap();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("fixture line parses"))
            .collect()
    }

    fn latest_run_index(events: &[Event]) -> Option<u32> {
        events.iter().rev().find_map(|event| {
            match crate::turn::event_kind(event) {
                Some(payload::Kind::RunStart(start)) => Some(start.index),
                _ => None,
            }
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
            let hand_built = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("built-"));
            if hand_built {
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
                    from_walk, from_state,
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
                            Some(payload::Kind::TurnResult(result)) => {
                                result.outcome.clone()
                            }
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
                            panic!("{} prefix {n}: a closed run's final turn is a Pause", path.display())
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
                    from_state, folded_state,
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
    use super::{actions, close_command, State, Closed, Cancelled, Done, Failed, Opened, Paused, Running};
    use crate::proto::gait::log::v1 as pb;
    use crate::proto::envelope::EventScope;
    use std::path::Path;

    fn all_states() -> Vec<State> {
        vec![
            State::Closed(Closed),
            State::Opened(Opened),
            State::Running(Running),
            State::Paused(Paused),
            State::Done(Done),
            State::Cancelled(Cancelled),
            State::Failed(Failed),
        ]
    }

    #[test]
    fn actions_close_run_stories() {
        for old in all_states() {
            for new in all_states() {
                let expected = match (&old, &new) {
                    (
                        State::Done(_) | State::Cancelled(_) | State::Failed(_),
                        State::Closed(_),
                    ) => true,
                    _ => false,
                };
                let command = actions(old.clone(), new.clone());
                assert_eq!(
                    command.is_some(),
                    expected,
                    "{} -> {}",
                    old.name(),
                    new.name()
                );
                if let Some(command) = command {
                    assert_eq!(command.ending(), &old, "{} -> {}", old.name(), new.name());
                }
            }
        }
        // The named stories, spelled out.
        assert_eq!(
            actions(State::Done(Done), State::Closed(Closed))
                .unwrap()
                .ending()
                .name(),
            "Done"
        );
        assert_eq!(
            actions(State::Cancelled(Cancelled), State::Closed(Closed))
                .unwrap()
                .ending()
                .name(),
            "Cancelled"
        );
        assert_eq!(
            actions(State::Failed(Failed), State::Closed(Closed))
                .unwrap()
                .ending()
                .name(),
            "Failed"
        );
        assert!(actions(State::Running(Running), State::Paused(Paused)).is_none());

        // The one door mints the same tokens, and refuses every non-ending.
        for state in all_states() {
            let command = close_command(state.clone());
            match &state {
                State::Done(_) | State::Cancelled(_) | State::Failed(_) => {
                    assert_eq!(command.unwrap().ending().name(), state.name());
                }
                _ => {
                    let err = command.expect_err("a non-ending state is refused");
                    assert_eq!(
                        coded_error::facts_anyhow(&err).code,
                        "gait.run_lifecycle.no_run_to_close",
                        "{} is refused with the machine's refusal: {err}",
                        state.name()
                    );
                }
            }
        }
    }

    fn base_log(outcome: pb::turn_result::Outcome) -> (crate::turn::SessionLog, u64) {
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        let start = log
            .append_body(
                crate::proto::events::run_start(pb::RunStart {
                    run_id: "run-a".into(),
                    index: 0,
                    ..Default::default()
                }),
                EventScope::Run { run: 0 },
            )
            .unwrap();
        log.append_body(
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "t0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
        )
        .unwrap();
        log.append_body(
            crate::proto::events::turn_result(pb::TurnResult {
                turn_id: "t0".into(),
                index: 0,
                steps: vec![pb::StepResult::default()],
                outcome: Some(outcome),
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 0 },
        )
        .unwrap();
        (log, start.seq)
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

    #[test]
    fn a_token_for_one_ending_cannot_close_another() {
        use super::{close_command, CloseRunCtx};
        use crate::turn::SessionGit;

        let codebase = tempfile::TempDir::new().unwrap();
        let git = SessionGit::null();
        let path: &Path = codebase.path();

        // The tail is a Cancelled run, but the token says Done.
        let outcome = outcome_of("Cancelled");
        let (log, start_seq) = base_log(outcome.clone());
        let end_seq = log.last_event().unwrap().seq;
        let before = log.events().len();
        let token = close_command(State::Done(Done)).unwrap();
        let err = super::close_run(
            &CloseRunCtx {
                log: &log,
                git: &git,
                codebase: path,
                run: 0,
                baseline_checkpoint: None,
                start_seq,
                end_seq,
                outcome: &outcome,
            },
            token,
        )
        .expect_err("a Done token must not close a Cancelled run");
        assert!(
            err.to_string().contains("Done") && err.to_string().contains("Cancelled"),
            "the refusal names both endings: {err}"
        );
        assert_eq!(
            log.events().len(),
            before,
            "a refused close appends nothing and takes no checkpoint"
        );
    }

    #[test]
    fn close_command_refuses_a_state_that_is_not_an_ending() {
        let err = super::close_command(State::Running(Running))
            .expect_err("Running is not an ending state");
        assert!(
            err.to_string().contains("gait.run_lifecycle.no_run_to_close"),
            "the error carries the machine's own refusal: {err}"
        );
    }

    #[test]
    fn the_normal_close_and_the_recovery_close_write_the_same_closing_event() {
        use crate::turn::run_lifecycle::{repair_incomplete_tail, ActiveRun};
        use crate::turn::SessionGit;

        for ending in ["Done", "Cancelled", "Failed"] {
            let codebase = tempfile::TempDir::new().unwrap();
            let git = SessionGit::null();
            let path: &Path = codebase.path();

            // Normal path: the spine appended the final TurnResult, then closes
            // the run through `close_run` (the `actions` CloseRun command).
            let outcome = outcome_of(ending);
            let (log, start_seq) = base_log(outcome.clone());
            let end_seq = log.last_event().unwrap().seq;
            // Both paths take the token through the machine's own
            // RunClosed transition (`close_command`).
            let token = super::close_command(match ending {
                "Done" => State::Done(Done),
                "Cancelled" => State::Cancelled(Cancelled),
                _ => State::Failed(Failed),
            })
            .unwrap();
            super::close_run(
                &super::CloseRunCtx {
                    log: &log,
                    git: &git,
                    codebase: path,
                    run: 0,
                    baseline_checkpoint: None,
                    start_seq,
                    end_seq,
                    outcome: &outcome,
                },
                token,
            )
            .unwrap();

            // Recovery path: the same final turn found unclosed after a
            // restart; `repair_incomplete_tail` closes it. Same final turn,
            // same closing block — only the route differs.
            let outcome = outcome_of(ending);
            let (log2, start_seq) = base_log(outcome.clone());
            let events = log2.events();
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
            let token = super::close_command(match ending {
                "Done" => State::Done(Done),
                "Cancelled" => State::Cancelled(Cancelled),
                _ => State::Failed(Failed),
            })
            .unwrap();
            repair_incomplete_tail(
                &log2,
                &git,
                path,
                &active,
                &crate::turn::run_lifecycle::FailureCause::recovery(),
                token,
            )
            .unwrap();

            let normal = log.events().pop().expect("normal log has a closing event");
            let recovered = log2.events().pop().expect("recovery log has a closing event");
            assert_eq!(
                normal.body, recovered.body,
                "{ending}: the closing event's payload must be identical"
            );
        }
    }
}

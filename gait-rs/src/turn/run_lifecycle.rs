use std::collections::HashSet;

use crate::proto::gait::log::v1 as pb;
use crate::proto::gait::log::v1::{payload, Event};

#[derive(Debug, Clone)]
pub(crate) struct ActiveRun {
    pub run_id: String,
    pub index: u32,
    pub baseline_checkpoint: Option<String>,
    pub turns: Vec<pb::TurnResult>,
    pub unmatched_turn: Option<pb::TurnStart>,
    pub start_seq: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct StartedTurn {
    pub run: ActiveRun,
    pub turn_id: String,
    pub turn_index: u32,
    pub started_ms: u64,
}

pub(crate) fn begin_turn(
    log: &crate::turn::SessionLog,
    git: &crate::turn::SessionGit,
    codebase: &std::path::Path,
    trigger: Vec<crate::port::input::InputEnvelope>,
    on_durable: Option<crate::port::input::OnDurable>,
) -> anyhow::Result<StartedTurn> {
    use crate::proto::envelope::EventScope;
    use crate::turn::run_machine::{
        close_command, state_of_events, transition_or_err, BeginTurn, Input, RunClosed, RunOpened,
        State, TurnFailed,
    };

    let mut events = log.events();
    let mut state = state_of_events(&events)?;
    // A crash (an unmatched TurnStart) or an unclosed lifecycle tail is
    // repaired first: the machine closes the turn as failed, then the run.
    if matches!(state, State::Running(_)) {
        state = transition_or_err(state, Input::TurnFailed(TurnFailed))?;
    }
    if matches!(
        state,
        State::Done(_) | State::Cancelled(_) | State::Failed(_)
    ) {
        let active = latest_active_run(&events)?.ok_or_else(|| {
            anyhow::anyhow!("repairable state {state:?} but the log holds no open run")
        })?;
        // The token proves the RunClosed transition below happened: the
        // machine mints it from the ending state itself.
        let command = close_command(state.clone())?;
        state = transition_or_err(state, Input::RunClosed(RunClosed))?;
        repair_incomplete_tail(
            log,
            git,
            codebase,
            &active,
            &FailureCause::recovery(),
            command,
        )?;
        events = log.events();
    }
    let run = match state {
        State::Closed(_) => {
            state = transition_or_err(state, Input::RunOpened(RunOpened))?;
            let index = events
                .iter()
                .filter_map(|event| match crate::turn::event_kind(event) {
                    Some(payload::Kind::RunStart(start)) => Some(start.index),
                    _ => None,
                })
                .max()
                .map_or(0, |index| index + 1);
            let baseline = git
                .checkpoint(
                    codebase,
                    crate::git::checkpoint::CheckpointBoundary::RunBaseline { run: index },
                )
                .ok()
                .filter(|sha| !sha.is_empty());
            let run_id = uuid::Uuid::new_v4().to_string();
            let start = log.append_body(
                crate::proto::events::run_start(pb::RunStart {
                    run_id: run_id.clone(),
                    index,
                    baseline_checkpoint: baseline.clone(),
                }),
                EventScope::Run { run: index },
            )?;
            ActiveRun {
                run_id,
                index,
                baseline_checkpoint: baseline,
                turns: Vec::new(),
                unmatched_turn: None,
                start_seq: start.seq,
            }
        }
        State::Opened(_) | State::Paused(_) => {
            latest_active_run(&events)?.ok_or_else(|| {
                anyhow::anyhow!("resumable state {state:?} but the log holds no open run")
            })?
        }
        other => anyhow::bail!("run cannot begin a turn from state {other:?}"),
    };
    state = transition_or_err(state, Input::BeginTurn(BeginTurn))?;
    debug_assert_eq!(state.name(), "Running");
    let turn_index = run.next_turn_index();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let turn_start = log.append_body(
        crate::proto::events::turn_start(pb::TurnStart {
            turn_id: turn_id.clone(),
            index: turn_index,
            trigger_event_id: None,
        }),
        EventScope::Turn {
            run: run.index,
            turn: turn_index,
        },
    )?;
    log.append_input_batch(
        EventScope::Turn {
            run: run.index,
            turn: turn_index,
        },
        trigger,
        on_durable,
    )?;
    Ok(StartedTurn {
        run,
        turn_id,
        turn_index,
        started_ms: turn_start.ts,
    })
}

/// Why a turn that never finished is recorded as failed.
pub(crate) struct FailureCause {
    reason: String,
    message: String,
    error_code: Option<String>,
    error_class: Option<String>,
}

impl FailureCause {
    pub(crate) fn recovery() -> Self {
        Self {
            reason: "coordinator_recovery".into(),
            message: "recovered an unmatched TurnStart after coordinator restart".into(),
            error_code: None,
            error_class: None,
        }
    }

    /// A turn that failed after it was started but before its brain ran: the
    /// error's stable code and class are recorded, never its text.
    pub(crate) fn early_failure(error: &anyhow::Error) -> Self {
        let facts = coded_error::facts_anyhow(error);
        Self {
            reason: "error".into(),
            message: "the turn ended with an error before it produced a result".into(),
            error_code: Some(facts.code.to_owned()),
            error_class: Some(facts.class.as_str().to_owned()),
        }
    }
}

/// Closes a turn that was started but never produced a result: writes its
/// `Failed` `TurnResult` and ends the run. Returns the turn's start time (ms)
/// when it closed one; does nothing, and returns `None`, when the tail holds no
/// unmatched `TurnStart` (the turn already finished and wrote its own result).
pub(crate) fn fail_open_turn(
    log: &crate::turn::SessionLog,
    git: &crate::turn::SessionGit,
    codebase: &std::path::Path,
    cause: &FailureCause,
) -> anyhow::Result<Option<u64>> {
    let events = log.events();
    use crate::turn::run_machine::{state_of_events, transition_or_err, Input, RunClosed, State, TurnFailed};
    use crate::turn::run_machine::close_command;
    let state = state_of_events(&events)?;
    let State::Running(_) = state else {
        return Ok(None);
    };
    let active = latest_active_run(&events)?.ok_or_else(|| {
        anyhow::anyhow!("running state but the log holds no open run")
    })?;
    let Some(unmatched) = &active.unmatched_turn else {
        return Ok(None);
    };
    let started_ms = turn_start_ms(&events, active.index, unmatched.index).unwrap_or_else(wall_ms);
    // The machine's own TurnFailed transition decides the ending — the token
    // carries that state, not a hard-coded Failed.
    let failed = transition_or_err(state, Input::TurnFailed(TurnFailed))?;
    let command = close_command(failed.clone())?;
    debug_assert_eq!(failed.name(), "Failed", "Running + TurnFailed => Failed");
    repair_incomplete_tail(log, git, codebase, &active, cause, command)?;
    transition_or_err(State::Failed(crate::turn::run_machine::Failed), Input::RunClosed(RunClosed))?;
    Ok(Some(started_ms))
}

/// When the turn `(run, turn)` started: its `TurnStart` event's timestamp.
fn turn_start_ms(events: &[Event], run: u32, turn: u32) -> Option<u64> {
    events
        .iter()
        .find(|event| {
            event.run == Some(run)
                && event.turn == Some(turn)
                && matches!(
                    crate::turn::event_kind(event),
                    Some(payload::Kind::TurnStart(_))
                )
        })
        .map(|event| event.ts)
}

pub(crate) fn repair_incomplete_tail(
    log: &crate::turn::SessionLog,
    git: &crate::turn::SessionGit,
    codebase: &std::path::Path,
    active: &ActiveRun,
    cause: &FailureCause,
    command: crate::turn::run_machine::CloseRun,
) -> anyhow::Result<()> {
    use crate::proto::envelope::EventScope;
    use pb::turn_result::Outcome;

    let mut end_seq = log.last_event().map_or(active.start_seq, |event| event.seq);
    let final_outcome = if let Some(unmatched) = &active.unmatched_turn {
        let now = wall_ms();
        // The turn's real start, so its result and its telemetry agree on it.
        let started_ms = turn_start_ms(&log.events(), active.index, unmatched.index).unwrap_or(now);
        let result = pb::TurnResult {
            turn_id: unmatched.turn_id.clone(),
            index: unmatched.index,
            usage: Some(Default::default()),
            timing: Some(pb::ExecutionTiming {
                started_ms,
                ended_ms: Some(now),
                active_duration: Some(Default::default()),
            }),
            outcome: Some(Outcome::Failed(pb::TurnFailed {
                reason: cause.reason.clone(),
                message: cause.message.clone(),
                error_code: cause.error_code.clone(),
                error_class: cause.error_class.clone(),
            })),
            ..Default::default()
        };
        end_seq = log
            .append_body(
                crate::proto::events::turn_result(result.clone()),
                EventScope::Turn {
                    run: active.index,
                    turn: unmatched.index,
                },
            )?
            .seq;
        result.outcome.unwrap()
    } else {
        active
            .turns
            .last()
            .and_then(|turn| turn.outcome.clone())
            .ok_or_else(|| anyhow::anyhow!("run {} has no recoverable tail", active.run_id))?
    };

    // The recovery path reaches the ONE owner of the run-closing block with
    // the same RunClosed-minted token the normal path uses. Every close passed
    // RunClosed and the token's ending must match the outcome; it does not
    // prove the state was read from the log.
    crate::turn::run_machine::close_run(
        &crate::turn::run_machine::CloseRunCtx {
            log,
            git,
            codebase,
            run: active.index,
            baseline_checkpoint: active.baseline_checkpoint.clone(),
            start_seq: active.start_seq,
            end_seq,
            outcome: &final_outcome,
        },
        command,
    )
}

fn wall_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

impl ActiveRun {
    pub fn next_turn_index(&self) -> u32 {
        self.turns.len() as u32
    }
}

pub(crate) fn latest_active_run(events: &[Event]) -> anyhow::Result<Option<ActiveRun>> {
    let Some((start_event, start)) = events.iter().rev().find_map(|event| {
        let payload::Kind::RunStart(start) = crate::turn::event_kind(event)? else {
            return None;
        };
        Some((event, start))
    }) else {
        return Ok(None);
    };

    let run = start_event
        .run
        .ok_or_else(|| anyhow::anyhow!("RunStart {} has no run coordinate", start_event.id))?;
    if run != start.index {
        anyhow::bail!(
            "RunStart {} coordinate {} does not match index {}",
            start_event.id,
            run,
            start.index
        );
    }
    if start.run_id.is_empty() {
        anyhow::bail!("RunStart {} has an empty run_id", start_event.id);
    }

    let terminal = events.iter().any(|event| {
        event.run == Some(run)
            && matches!(
                crate::turn::event_kind(event),
                Some(payload::Kind::RunComplete(_))
                    | Some(payload::Kind::RunCancelled(_))
                    | Some(payload::Kind::RunFailed(_))
            )
    });
    if terminal {
        return Ok(None);
    }

    let mut turns = Vec::new();
    let mut starts = Vec::new();
    for event in events.iter().filter(|event| event.run == Some(run)) {
        match crate::turn::event_kind(event) {
            Some(payload::Kind::TurnStart(turn)) => starts.push(turn),
            Some(payload::Kind::TurnResult(turn)) => turns.push(turn),
            _ => {}
        }
    }
    turns.sort_by_key(|turn| turn.index);
    starts.sort_by_key(|turn| turn.index);
    for (expected, turn) in turns.iter().enumerate() {
        if turn.index != expected as u32 || turn.turn_id.is_empty() {
            anyhow::bail!("run {} has invalid durable turn sequence", start.run_id);
        }
    }
    for (expected, turn) in starts.iter().enumerate() {
        if turn.index != expected as u32 || turn.turn_id.is_empty() {
            anyhow::bail!("run {} has invalid TurnStart sequence", start.run_id);
        }
        if let Some(result) = turns.get(expected) {
            if result.turn_id != turn.turn_id {
                anyhow::bail!("TurnStart/TurnResult id mismatch at turn {expected}");
            }
        }
    }
    if starts.len() > turns.len() + 1 {
        anyhow::bail!(
            "run {} has multiple unmatched TurnStart events",
            start.run_id
        );
    }

    Ok(Some(ActiveRun {
        run_id: start.run_id,
        index: start.index,
        baseline_checkpoint: start.baseline_checkpoint,
        unmatched_turn: (starts.len() == turns.len() + 1).then(|| starts.last().unwrap().clone()),
        turns,
        start_seq: start_event.seq,
    }))
}

pub(crate) fn fold_run_result(events: &[Event], run: u32) -> anyhow::Result<pb::RunResult> {
    let (start_event, start) = events
        .iter()
        .find_map(|event| {
            if event.run != Some(run) {
                return None;
            }
            let payload::Kind::RunStart(start) = crate::turn::event_kind(event)? else {
                return None;
            };
            Some((event, start))
        })
        .ok_or_else(|| anyhow::anyhow!("run {run} has no RunStart"))?;

    let mut turns: Vec<pb::TurnResult> = events
        .iter()
        .filter(|event| event.run == Some(run))
        .filter_map(|event| match crate::turn::event_kind(event) {
            Some(payload::Kind::TurnResult(result)) => Some(result),
            _ => None,
        })
        .collect();
    turns.sort_by_key(|turn| turn.index);

    let terminal = events
        .iter()
        .filter(|event| event.run == Some(run))
        .find_map(|event| match crate::turn::event_kind(event) {
            Some(payload::Kind::RunComplete(result)) => {
                Some((event, pb::run_result::State::Complete(result)))
            }
            Some(payload::Kind::RunCancelled(result)) => {
                Some((event, pb::run_result::State::Cancelled(result)))
            }
            Some(payload::Kind::RunFailed(result)) => {
                Some((event, pb::run_result::State::Failed(result)))
            }
            _ => None,
        });
    let state = match &terminal {
        Some((_, state)) => state.clone(),
        None => {
            // The machine is the one place that says what state a run is in.
            // Reads the named run only: the state comes from just that run's
            // events, so other runs in the log are ignored. An unclosed
            // Done/Cancelled/Failed tail maps to its ending, a Paused run to
            // Paused (a Closed run has its closing event, so it never reaches
            // this arm). settle_turn is the only caller today.
            use crate::turn::run_machine::{state_of_events, State};
            let run_events: Vec<Event> = events
                .iter()
                .filter(|event| event.run == Some(run))
                .cloned()
                .collect();
            match state_of_events(&run_events)? {
                State::Paused(_) => pb::run_result::State::Paused(pb::RunPaused {}),
                State::Done(_) => pb::run_result::State::Complete(pb::RunComplete::default()),
                State::Cancelled(_) => {
                    pb::run_result::State::Cancelled(pb::RunCancelled::default())
                }
                State::Failed(_) => pb::run_result::State::Failed(pb::RunFailed::default()),
                other => anyhow::bail!("run {run} has no RunResult in state {other:?}"),
            }
        }
    };

    let usage = sum_run_usage(&turns);
    let active_duration = if turns.iter().all(|turn| turn.timing.is_some()) {
        sum_active_duration(turns.iter().map(|turn| turn.timing.as_ref().unwrap()))
    } else {
        None
    };
    let timing = Some(pb::ExecutionTiming {
        started_ms: start_event.ts,
        ended_ms: terminal.as_ref().map(|(event, _)| event.ts),
        active_duration,
    });
    let result = pb::RunResult {
        run_id: start.run_id,
        turns,
        usage,
        timing,
        state: Some(state),
    };
    validate_run_result(&result)?;
    Ok(result)
}

fn sum_run_usage(turns: &[pb::TurnResult]) -> Option<pb::RunTokenUsage> {
    let mut total = pb::RunTokenUsage::default();
    for turn in turns {
        let usage = turn.usage.as_ref()?;
        total.input += usage.input;
        total.output += usage.output;
        total.cache_read += usage.cache_read;
        total.cache_write += usage.cache_write;
    }
    Some(total)
}

fn sum_active_duration<'a>(
    timings: impl Iterator<Item = &'a pb::ExecutionTiming>,
) -> Option<pbjson_types::Duration> {
    let mut seconds = 0i64;
    let mut nanos = 0i64;
    for timing in timings {
        let duration = timing.active_duration.as_ref()?;
        seconds += duration.seconds;
        nanos += i64::from(duration.nanos);
    }
    seconds += nanos / 1_000_000_000;
    nanos %= 1_000_000_000;
    Some(pbjson_types::Duration {
        seconds,
        nanos: nanos as i32,
    })
}

pub(crate) fn validate_run_result(result: &pb::RunResult) -> anyhow::Result<()> {
    if result.run_id.is_empty() || result.turns.is_empty() {
        anyhow::bail!("RunResult requires a run_id and at least one turn");
    }
    let mut ids = HashSet::new();
    for (expected, turn) in result.turns.iter().enumerate() {
        if turn.index != expected as u32 || turn.turn_id.is_empty() || !ids.insert(&turn.turn_id) {
            anyhow::bail!("turn ids and indices must be non-empty, unique, and contiguous");
        }
        let outcome = turn
            .outcome
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("turn {} has no outcome", turn.index))?;
        if matches!(
            outcome,
            pb::turn_result::Outcome::Done(_) | pb::turn_result::Outcome::Pause(_)
        ) && turn.steps.is_empty()
        {
            anyhow::bail!("done and paused turns require at least one step");
        }
        for (step_index, step) in turn.steps.iter().enumerate() {
            if step.index != step_index as u32 {
                anyhow::bail!("step indices must be contiguous within a turn");
            }
        }
        if expected + 1 < result.turns.len()
            && !matches!(outcome, pb::turn_result::Outcome::Pause(_))
        {
            anyhow::bail!("every non-final turn must be paused");
        }
    }

    let final_outcome = result
        .turns
        .last()
        .and_then(|turn| turn.outcome.as_ref())
        .unwrap();
    let valid_state = matches!(
        (&result.state, final_outcome),
        (
            Some(pb::run_result::State::Paused(_)),
            pb::turn_result::Outcome::Pause(_)
        ) | (
            Some(pb::run_result::State::Complete(_)),
            pb::turn_result::Outcome::Done(_)
        ) | (
            Some(pb::run_result::State::Cancelled(_)),
            pb::turn_result::Outcome::Cancelled(_)
        ) | (
            Some(pb::run_result::State::Failed(_)),
            pb::turn_result::Outcome::Failed(_)
        )
    );
    if !valid_state {
        anyhow::bail!("run state does not match the final turn outcome");
    }

    let expected_usage = sum_run_usage(&result.turns);
    if result.usage != expected_usage {
        anyhow::bail!("run usage does not equal the sum of turn usage");
    }
    Ok(())
}

#[cfg(test)]
fn scope_is_valid(event: &Event) -> bool {
    let expected = match crate::turn::event_kind(event) {
        Some(payload::Kind::SessionStart(_))
        | Some(payload::Kind::Summary(_))
        | Some(payload::Kind::Registry(_))
        | Some(payload::Kind::Toggle(_))
        | Some(payload::Kind::Inference(_))
        | Some(payload::Kind::Mode(_))
        | Some(payload::Kind::MessageAccept(_)) => 0,
        Some(payload::Kind::RunStart(_))
        | Some(payload::Kind::RunComplete(_))
        | Some(payload::Kind::RunCancelled(_))
        | Some(payload::Kind::RunFailed(_)) => 1,
        Some(payload::Kind::TurnStart(_))
        | Some(payload::Kind::TurnResult(_))
        | Some(payload::Kind::UserText(_))
        | Some(payload::Kind::IncomingMessage(_))
        | Some(payload::Kind::ClarifyReply(_))
        | Some(payload::Kind::InformReply(_))
        | Some(payload::Kind::PermissionsReply(_))
        | Some(payload::Kind::SandboxUnlockReply(_)) => 2,
        Some(_) => 3,
        None => return false,
    };
    match expected {
        0 => event.run.is_none() && event.turn.is_none() && event.step.is_none(),
        1 => event.run.is_some() && event.turn.is_none() && event.step.is_none(),
        2 => event.run.is_some() && event.turn.is_some() && event.step.is_none(),
        _ => event.run.is_some() && event.turn.is_some() && event.step.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::envelope::{mint, EventScope};
    use tempfile::TempDir;

    fn push(events: &mut Vec<Event>, body: pb::event::Body, scope: EventScope) {
        events.push(mint(body, events.last(), scope));
    }

    fn turn(index: u32, outcome: pb::turn_result::Outcome, usage: u64) -> pb::TurnResult {
        pb::TurnResult {
            turn_id: format!("t{index}"),
            index,
            steps: vec![pb::StepResult {
                index: 0,
                ..Default::default()
            }],
            usage: Some(pb::TurnTokenUsage {
                output: usage,
                ..Default::default()
            }),
            timing: Some(pb::ExecutionTiming {
                active_duration: Some(pbjson_types::Duration {
                    seconds: 1,
                    nanos: 0,
                }),
                ..Default::default()
            }),
            outcome: Some(outcome),
            ..Default::default()
        }
    }

    #[test]
    fn paused_then_resumed_complete_folds_one_aggregate() {
        let mut events = Vec::new();
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-a".into(),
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
            crate::proto::events::turn_result(turn(
                0,
                pb::turn_result::Outcome::Pause(pb::TurnPause {
                    reason: pb::PauseReason::Clarify as i32,
                    request_event_id: "q1".into(),
                }),
                3,
            )),
            EventScope::Turn { run: 0, turn: 0 },
        );
        push(
            &mut events,
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "t1".into(),
                index: 1,
                ..Default::default()
            }),
            EventScope::Turn { run: 0, turn: 1 },
        );
        push(
            &mut events,
            crate::proto::events::turn_result(turn(
                1,
                pb::turn_result::Outcome::Done(Default::default()),
                5,
            )),
            EventScope::Turn { run: 0, turn: 1 },
        );
        push(
            &mut events,
            crate::proto::events::run_complete(Default::default()),
            EventScope::Run { run: 0 },
        );

        let result = fold_run_result(&events, 0).unwrap();
        assert_eq!(result.turns.len(), 2);
        assert_eq!(result.usage.unwrap().output, 8);
        assert_eq!(result.timing.unwrap().active_duration.unwrap().seconds, 2);
        assert!(matches!(
            result.state,
            Some(pb::run_result::State::Complete(_))
        ));
    }

    #[test]
    fn unmatched_turn_start_is_recoverable_tail_state() {
        let mut events = Vec::new();
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-a".into(),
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
        let active = latest_active_run(&events).unwrap().unwrap();
        assert_eq!(active.unmatched_turn.as_ref().unwrap().turn_id, "t0");
        assert_eq!(
            crate::turn::run_machine::state_of_events(&events).unwrap(),
            crate::turn::run_machine::State::Running(crate::turn::run_machine::Running)
        );
    }

    #[test]
    fn scope_validation_rejects_partial_or_over_scoped_lifecycle_events() {
        let run = mint(
            crate::proto::events::run_start(Default::default()),
            None,
            EventScope::Run { run: 0 },
        );
        let turn = mint(
            crate::proto::events::turn_start(Default::default()),
            None,
            EventScope::Turn { run: 0, turn: 0 },
        );
        let step = mint(
            crate::proto::events::tool_call("c".into(), "read".into(), &serde_json::json!({})),
            None,
            EventScope::Step {
                run: 0,
                turn: 0,
                step: 0,
            },
        );
        assert!(scope_is_valid(&run));
        assert!(scope_is_valid(&turn));
        assert!(scope_is_valid(&step));

        let bad_run = mint(
            crate::proto::events::run_start(Default::default()),
            None,
            EventScope::Turn { run: 0, turn: 0 },
        );
        let bad_step = mint(
            crate::proto::events::tool_call("c".into(), "read".into(), &serde_json::json!({})),
            None,
            EventScope::Turn { run: 0, turn: 0 },
        );
        assert!(!scope_is_valid(&bad_run));
        assert!(!scope_is_valid(&bad_step));
    }

    #[test]
    fn folding_an_older_unclosed_run_ignores_a_newer_one() {
        let mut events = Vec::new();
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-a".into(),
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
            crate::proto::events::turn_result(turn(
                0,
                pb::turn_result::Outcome::Done(Default::default()),
                1,
            )),
            EventScope::Turn { run: 0, turn: 0 },
        );
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-b".into(),
                index: 1,
                ..Default::default()
            }),
            EventScope::Run { run: 1 },
        );
        push(
            &mut events,
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "u0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 1, turn: 0 },
        );

        let result = fold_run_result(&events, 0).unwrap();
        assert!(matches!(
            result.state,
            Some(pb::run_result::State::Complete(_))
        ));
        assert_eq!(result.run_id, "run-a");
    }

    #[test]
    fn folding_a_newer_run_ignores_an_older_closed_one() {
        let mut events = Vec::new();
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-a".into(),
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
            crate::proto::events::turn_result(turn(
                0,
                pb::turn_result::Outcome::Done(Default::default()),
                1,
            )),
            EventScope::Turn { run: 0, turn: 0 },
        );
        push(
            &mut events,
            crate::proto::events::run_complete(Default::default()),
            EventScope::Run { run: 0 },
        );
        push(
            &mut events,
            crate::proto::events::run_start(pb::RunStart {
                run_id: "run-b".into(),
                index: 1,
                ..Default::default()
            }),
            EventScope::Run { run: 1 },
        );
        push(
            &mut events,
            crate::proto::events::turn_start(pb::TurnStart {
                turn_id: "u0".into(),
                index: 0,
                ..Default::default()
            }),
            EventScope::Turn { run: 1, turn: 0 },
        );
        push(
            &mut events,
            crate::proto::events::turn_result({
                let mut result = turn(
                    0,
                    pb::turn_result::Outcome::Pause(pb::TurnPause {
                    reason: pb::PauseReason::Clarify as i32,
                    request_event_id: "q".into(),
                    }),
                    1,
                );
                result.turn_id = "u0".into();
                result
            }),
            EventScope::Turn { run: 1, turn: 0 },
        );

        let result = fold_run_result(&events, 1).unwrap();
        assert!(matches!(
            result.state,
            Some(pb::run_result::State::Paused(_))
        ));
        assert_eq!(result.run_id, "run-b");
    }

    #[test]
    fn begin_turn_repairs_unmatched_start_then_opens_a_new_run() {
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        log.append_body(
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

        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();

        assert_eq!(started.run.index, 1);
        assert_eq!(started.turn_index, 0);
        let events = log.events();
        assert!(events.iter().any(|event| {
            event.run == Some(0)
                && matches!(
                    crate::turn::event_kind(event),
                    Some(payload::Kind::TurnResult(result))
                        if matches!(result.outcome, Some(pb::turn_result::Outcome::Failed(_)))
                )
        }));
        assert!(events.iter().any(|event| {
            event.run == Some(0)
                && matches!(
                    crate::turn::event_kind(event),
                    Some(payload::Kind::RunFailed(_))
                )
        }));
    }

    fn log_with_started_turn() -> crate::turn::SessionLog {
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        log.append_body(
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
        log
    }

    fn failed_results(log: &crate::turn::SessionLog) -> Vec<pb::TurnFailed> {
        log.events()
            .iter()
            .filter_map(|event| match crate::turn::event_kind(event) {
                Some(payload::Kind::TurnResult(result)) => match &result.outcome {
                    Some(pb::turn_result::Outcome::Failed(failed)) => Some(failed.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_turn_that_failed_before_its_brain_ran_is_closed_with_the_errors_code() {
        let log = log_with_started_turn();
        let codebase = TempDir::new().unwrap();
        let error = coded_error::into_anyhow(crate::turn::spine::error::SpineError::BrainDied(
            String::new(),
        ));
        let started = fail_open_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            &FailureCause::early_failure(&error),
        )
        .unwrap();
        let started = started.expect("it reports the start time of the turn it closed");
        let result_started =
            log.events()
                .iter()
                .find_map(|event| match crate::turn::event_kind(event) {
                    Some(payload::Kind::TurnResult(result)) => {
                        result.timing.as_ref().map(|t| t.started_ms)
                    }
                    _ => None,
                });
        assert_eq!(
            result_started,
            Some(started),
            "the result and the report agree on the start"
        );

        let failed = failed_results(&log);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].reason, "error");
        assert_eq!(
            failed[0].error_code.as_deref(),
            Some("gait.spine.brain_died")
        );
        assert!(failed[0].error_class.is_some());
        assert!(
            log.events().iter().any(|event| matches!(
                crate::turn::event_kind(event),
                Some(payload::Kind::RunFailed(_))
            )),
            "the run ends too"
        );
    }

    #[test]
    fn closing_a_turn_that_already_has_its_result_does_nothing() {
        let log = log_with_started_turn();
        let codebase = TempDir::new().unwrap();
        let cause = FailureCause::recovery();
        fail_open_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            &cause,
        )
        .unwrap();
        let before = log.events().len();
        let again = fail_open_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            &cause,
        )
        .unwrap();
        assert!(again.is_none());
        assert_eq!(log.events().len(), before, "no second result");
        assert_eq!(failed_results(&log).len(), 1);
    }

    #[test]
    fn begin_turn_repairs_missing_terminal_then_opens_a_new_run() {
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        log.append_body(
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
            crate::proto::events::turn_result(turn(
                0,
                pb::turn_result::Outcome::Done(Default::default()),
                1,
            )),
            EventScope::Turn { run: 0, turn: 0 },
        )
        .unwrap();

        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();

        assert_eq!(started.run.index, 1);
        assert!(log.events().iter().any(|event| {
            event.run == Some(0)
                && matches!(
                    crate::turn::event_kind(event),
                    Some(payload::Kind::RunComplete(_))
                )
        }));
    }

    #[test]
    fn begin_turn_resumes_paused_run_without_a_terminal() {
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        log.append_body(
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
            crate::proto::events::turn_result(turn(
                0,
                pb::turn_result::Outcome::Pause(pb::TurnPause {
                    reason: pb::PauseReason::Clarify as i32,
                    request_event_id: "question".into(),
                }),
                1,
            )),
            EventScope::Turn { run: 0, turn: 0 },
        )
        .unwrap();

        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();

        assert_eq!(started.run.index, 0);
        assert_eq!(started.turn_index, 1);
        assert!(!log.events().iter().any(|event| {
            event.run == Some(0)
                && matches!(
                    crate::turn::event_kind(event),
                    Some(payload::Kind::RunComplete(_))
                        | Some(payload::Kind::RunCancelled(_))
                        | Some(payload::Kind::RunFailed(_))
                )
        }));
    }

    // ── begin_turn from every start state, exact log events ────────────

    /// A log whose state, read by `state_of_events`, is the named one.
    fn log_in_state(state: &str) -> crate::turn::SessionLog {
        use crate::proto::events;
        let log = crate::turn::SessionLog::ephemeral(Vec::new());
        let push = |body: pb::event::Body, scope: EventScope| {
            log.append_body(body, scope).unwrap();
        };
        let run_scope = EventScope::Run { run: 0 };
        let turn_scope = |turn: u32| EventScope::Turn { run: 0, turn };
        match state {
            "Closed" => {}
            "Opened" => push(
                events::run_start(pb::RunStart {
                    run_id: "run-a".into(),
                    index: 0,
                    ..Default::default()
                }),
                run_scope,
            ),
            "Paused" | "Running" | "Done" | "Cancelled" | "Failed" => {
                push(
                    events::run_start(pb::RunStart {
                        run_id: "run-a".into(),
                        index: 0,
                        ..Default::default()
                    }),
                    run_scope,
                );
                push(
                    events::turn_start(pb::TurnStart {
                        turn_id: "t0".into(),
                        index: 0,
                        ..Default::default()
                    }),
                    turn_scope(0),
                );
                if state != "Running" {
                    let outcome = match state {
                        "Paused" => pb::turn_result::Outcome::Pause(pb::TurnPause {
                            reason: pb::PauseReason::Clarify as i32,
                            request_event_id: "q".into(),
                        }),
                        "Done" => pb::turn_result::Outcome::Done(Default::default()),
                        "Cancelled" => pb::turn_result::Outcome::Cancelled(Default::default()),
                        "Failed" => pb::turn_result::Outcome::Failed(pb::TurnFailed {
                            reason: "error".into(),
                            message: "boom".into(),
                            ..Default::default()
                        }),
                        other => unreachable!("{other}"),
                    };
                    push(
                        events::turn_result(turn(0, outcome, 1)),
                        turn_scope(0),
                    );
                }
            }
            other => unreachable!("unknown state {other}"),
        }
        log
    }

    /// The event kinds `begin_turn` must append, per the start state.
    fn expected_new_events(state: &str) -> Vec<&'static str> {
        match state {
            // A fresh run: RunOpened then BeginTurn.
            "Closed" => vec!["RunStart", "TurnStart"],
            // An open, turnless run resumes: BeginTurn only.
            "Opened" => vec!["TurnStart"],
            // A paused run resumes: BeginTurn only.
            "Paused" => vec!["TurnStart"],
            // A crash is repaired first (TurnFailed, RunFailed), then a new
            // run opens (RunOpened) and its first turn begins (BeginTurn).
            "Running" => vec!["TurnResult", "RunFailed", "RunStart", "TurnStart"],
            // An unclosed tail is closed with the matching kind, then a new
            // run opens.
            "Done" => vec!["RunComplete", "RunStart", "TurnStart"],
            "Cancelled" => vec!["RunCancelled", "RunStart", "TurnStart"],
            "Failed" => vec!["RunFailed", "RunStart", "TurnStart"],
            other => unreachable!("unknown state {other}"),
        }
    }

    fn kind_name(event: &Event) -> &'static str {
        match crate::turn::event_kind(event) {
            Some(payload::Kind::RunStart(_)) => "RunStart",
            Some(payload::Kind::TurnStart(_)) => "TurnStart",
            Some(payload::Kind::TurnResult(_)) => "TurnResult",
            Some(payload::Kind::RunComplete(_)) => "RunComplete",
            Some(payload::Kind::RunCancelled(_)) => "RunCancelled",
            Some(payload::Kind::RunFailed(_)) => "RunFailed",
            _ => panic!("unexpected event in a lifecycle log: {event:?}"),
        }
    }

    #[test]
    fn begin_turn_from_closed_opens_a_run_with_exactly_run_start_and_turn_start() {
        let log = log_in_state("Closed");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 0);
        assert_eq!(started.turn_index, 0);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Closed"));
    }

    #[test]
    fn begin_turn_from_opened_starts_a_turn_without_reopening_the_run() {
        let log = log_in_state("Opened");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 0);
        assert_eq!(started.turn_index, 0);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Opened"));
    }

    #[test]
    fn begin_turn_from_paused_resumes_with_exactly_a_turn_start() {
        let log = log_in_state("Paused");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 0);
        assert_eq!(started.turn_index, 1);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Paused"));
    }

    #[test]
    fn begin_turn_from_running_repairs_the_crash_then_opens_a_new_run() {
        let log = log_in_state("Running");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 1);
        assert_eq!(started.turn_index, 0);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Running"));
        // The repaired turn's result is a Failed outcome.
        assert!(log.events().iter().any(|event| {
            matches!(
                crate::turn::event_kind(event),
                Some(payload::Kind::TurnResult(result))
                    if matches!(result.outcome, Some(pb::turn_result::Outcome::Failed(_)))
            )
        }));
    }

    #[test]
    fn begin_turn_from_done_unclosed_closes_it_complete_then_opens_a_new_run() {
        let log = log_in_state("Done");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 1);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Done"));
    }

    #[test]
    fn begin_turn_from_cancelled_unclosed_closes_it_cancelled_then_opens_a_new_run() {
        let log = log_in_state("Cancelled");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 1);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Cancelled"));
    }

    #[test]
    fn begin_turn_from_failed_unclosed_closes_it_failed_then_opens_a_new_run() {
        let log = log_in_state("Failed");
        let seeded = log.events().len();
        let codebase = TempDir::new().unwrap();
        let started = begin_turn(
            &log,
            &crate::turn::SessionGit::null(),
            codebase.path(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert_eq!(started.run.index, 1);
        let kinds: Vec<&str> = log.events().iter().skip(seeded).map(kind_name).collect();
        assert_eq!(kinds, expected_new_events("Failed"));
    }
}

//! The RunLifecycle state machine: one pure table that decides what may
//! happen next in a run. See the lane design (m1). Nothing calls it yet (r2
//! wires the callers); until then the module is dead code on purpose.

#![allow(dead_code)] // r2 wires the run-lifecycle callers to this machine.

use state_graph::machine;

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

#[cfg(test)]
mod tests {
    use super::{
        BeginTurn, Cancelled, Closed, Done, Failed, Input, Opened, Paused, Refusal, RunClosed,
        RunLifecycle, RunOpened, Running, State, TurnCancelled, TurnDone, TurnFailed, TurnPaused,
    };
    use coded_error::CodedError;
    use state_graph::{Machine, Step};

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

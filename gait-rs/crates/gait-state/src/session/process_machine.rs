//! The `ProcessLifecycle` state machine: one pure table that decides what may
//! happen next to a detached process. The facts are the lines of
//! `processes.jsonl`; a process's state is the fold over them.

use state_graph::machine;

machine! {
    name: ProcessLifecycle;
    refusals: "gait.process_lifecycle";
    derive: Debug, Clone, PartialEq;

    states { Starting, Running, KillAsked, Ended, Closed }
    inputs {
        HandRunning, HandFailed, Exited, StopAsked, SupervisorLost, GroupGone, Noticed, ParentGone,
    }

    start: Starting;
    final: [Closed];
    reach_final;

    transitions {
        Starting  + HandRunning    => Running;
        Starting  + HandFailed     => Ended;
        Starting  + Exited         => refused(not_started);
        Starting  + StopAsked      => refused(not_started);
        Starting  + SupervisorLost => Ended;
        Starting  + GroupGone      => refused(not_started);
        Starting  + Noticed        => refused(not_ended);
        Starting  + ParentGone     => refused(not_ended);

        Running   + HandRunning    => refused(already_started);
        Running   + HandFailed     => refused(already_started);
        Running   + Exited         => Ended;
        Running   + StopAsked      => KillAsked;
        Running   + SupervisorLost => Ended;
        Running   + GroupGone      => refused(kill_not_asked);
        Running   + Noticed        => refused(not_ended);
        Running   + ParentGone     => refused(not_ended);

        KillAsked + HandRunning    => refused(already_started);
        KillAsked + HandFailed     => refused(already_started);
        KillAsked + Exited         => refused(kill_pending);
        KillAsked + StopAsked      => KillAsked;
        KillAsked + SupervisorLost => refused(kill_pending);
        KillAsked + GroupGone      => Ended;
        KillAsked + Noticed        => refused(not_ended);
        KillAsked + ParentGone     => refused(not_ended);

        Ended     + HandRunning    => refused(already_ended);
        Ended     + HandFailed     => refused(already_ended);
        Ended     + Exited         => refused(already_ended);
        Ended     + StopAsked      => refused(already_ended);
        Ended     + SupervisorLost => refused(already_ended);
        Ended     + GroupGone      => refused(already_ended);
        Ended     + Noticed        => Closed;
        Ended     + ParentGone     => Closed;

        Closed    + HandRunning    => refused(closed);
        Closed    + HandFailed     => refused(closed);
        Closed    + Exited         => refused(closed);
        Closed    + StopAsked      => refused(closed);
        Closed    + SupervisorLost => refused(closed);
        Closed    + GroupGone      => refused(closed);
        Closed    + Noticed        => refused(closed);
        Closed    + ParentGone     => refused(closed);
    }
}

pub type ProcessLifecycleState = State;

/// The input a `stop` line is in `state`; `None` once the process has ended.
pub(crate) fn input_of_stop(state: &State) -> Option<Input> {
    match state {
        State::Starting(Starting) => Some(Input::HandFailed(HandFailed)),
        State::Running(Running) => Some(Input::Exited(Exited)),
        State::KillAsked(KillAsked) => Some(Input::GroupGone(GroupGone)),
        State::Ended(Ended) | State::Closed(Closed) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use coded_error::CodedError;
    use state_graph::Machine;

    #[test]
    fn the_table_refuses_every_pair_the_spec_does_not_list() {
        let states = [
            State::Starting(Starting),
            State::Running(Running),
            State::KillAsked(KillAsked),
            State::Ended(Ended),
            State::Closed(Closed),
        ];
        let inputs = [
            Input::HandRunning(HandRunning),
            Input::HandFailed(HandFailed),
            Input::Exited(Exited),
            Input::StopAsked(StopAsked),
            Input::SupervisorLost(SupervisorLost),
            Input::GroupGone(GroupGone),
            Input::Noticed(Noticed),
            Input::ParentGone(ParentGone),
        ];
        use Input as I;
        use State as S;
        let allowed = [
            (
                S::Starting(Starting),
                I::HandRunning(HandRunning),
                S::Running(Running),
            ),
            (
                S::Starting(Starting),
                I::HandFailed(HandFailed),
                S::Ended(Ended),
            ),
            (
                S::Starting(Starting),
                I::SupervisorLost(SupervisorLost),
                S::Ended(Ended),
            ),
            (S::Running(Running), I::Exited(Exited), S::Ended(Ended)),
            (
                S::Running(Running),
                I::StopAsked(StopAsked),
                S::KillAsked(KillAsked),
            ),
            (
                S::Running(Running),
                I::SupervisorLost(SupervisorLost),
                S::Ended(Ended),
            ),
            (
                S::KillAsked(KillAsked),
                I::StopAsked(StopAsked),
                S::KillAsked(KillAsked),
            ),
            (
                S::KillAsked(KillAsked),
                I::GroupGone(GroupGone),
                S::Ended(Ended),
            ),
            (S::Ended(Ended), I::Noticed(Noticed), S::Closed(Closed)),
            (
                S::Ended(Ended),
                I::ParentGone(ParentGone),
                S::Closed(Closed),
            ),
        ];
        assert_eq!(
            ProcessLifecycle::GRAPH.rows.len(),
            states.len() * inputs.len()
        );
        for state in &states {
            for input in &inputs {
                let step = ProcessLifecycle::transition(state.clone(), input.clone());
                match allowed.iter().find(|(s, i, _)| s == state && i == input) {
                    Some((_, _, next)) => {
                        assert!(step.refusal().is_none(), "{state:?} + {input:?}");
                        assert_eq!(&step.into_state(), next, "{state:?} + {input:?}");
                    }
                    None => {
                        let code = step
                            .refusal()
                            .unwrap_or_else(|| panic!("{state:?} + {input:?} must be refused"))
                            .code()
                            .to_string();
                        assert!(code.starts_with("gait.process_lifecycle."), "{code}");
                        assert_eq!(&step.into_state(), state, "{state:?} + {input:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn diagram_is_current() {
        state_graph_diagram::assert_diagram_current::<ProcessLifecycle>(
            "src/session/process_machine.diag.json",
        );
    }
}

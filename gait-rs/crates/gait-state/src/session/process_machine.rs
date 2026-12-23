//! The `ProcessLifecycle` state machine: one pure table that decides what may
//! happen next to a detached process. The facts are the lines of
//! `processes.jsonl`; a process's state is the fold over them.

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
            (S::Starting(Starting), I::HandRunning(HandRunning), S::Running(Running)),
            (S::Starting(Starting), I::HandFailed(HandFailed), S::Ended(Ended)),
            (S::Starting(Starting), I::SupervisorLost(SupervisorLost), S::Ended(Ended)),
            (S::Running(Running), I::Exited(Exited), S::Ended(Ended)),
            (S::Running(Running), I::StopAsked(StopAsked), S::KillAsked(KillAsked)),
            (S::Running(Running), I::SupervisorLost(SupervisorLost), S::Ended(Ended)),
            (S::KillAsked(KillAsked), I::StopAsked(StopAsked), S::KillAsked(KillAsked)),
            (S::KillAsked(KillAsked), I::GroupGone(GroupGone), S::Ended(Ended)),
            (S::Ended(Ended), I::Noticed(Noticed), S::Closed(Closed)),
            (S::Ended(Ended), I::ParentGone(ParentGone), S::Closed(Closed)),
        ];
        assert_eq!(ProcessLifecycle::GRAPH.rows.len(), states.len() * inputs.len());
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

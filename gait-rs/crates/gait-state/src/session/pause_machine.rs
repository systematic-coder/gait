//! The `PauseRequests` state machine: one pure table that decides which pause
//! request, if any, is open in a session, replacing the places that
//! independently replayed the log for that answer (m2). The items stay in the
//! log events; the machine only tracks which kind of request is open.

use state_graph::{machine, Machine};

use crate::proto::gait::log::v1 as pb;
use crate::proto::gait::log::v1::Event;
use crate::session::log::SessionState;

machine! {
    name: PauseRequests;
    refusals: "gait.pause_requests";
    derive: Debug, Clone, PartialEq;

    states { Idle, AwaitingPermission, AwaitingClarify, AwaitingInform, AwaitingSandboxUnlock }
    inputs  {
        PermissionsAsked, ClarifyAsked, InformAsked, UnlockAsked,
        PermissionsAnswered, ClarifyAnswered, InformAnswered, UnlockAnswered,
        RunEnded,
    }

    start: Idle;
    final: [];

    transitions {
        Idle                + PermissionsAsked => AwaitingPermission;
        Idle                + ClarifyAsked     => AwaitingClarify;
        Idle                + InformAsked      => AwaitingInform;
        Idle                + UnlockAsked      => AwaitingSandboxUnlock;
        Idle                + PermissionsAnswered => Idle;
        Idle                + ClarifyAnswered     => Idle;
        Idle                + InformAnswered      => Idle;
        Idle                + UnlockAnswered      => Idle;
        Idle                + RunEnded         => Idle;

        AwaitingPermission  + PermissionsAsked => AwaitingPermission;
        AwaitingPermission  + ClarifyAsked     => AwaitingClarify;
        AwaitingPermission  + InformAsked      => AwaitingInform;
        AwaitingPermission  + UnlockAsked      => AwaitingSandboxUnlock;
        AwaitingPermission  + PermissionsAnswered => Idle;
        AwaitingPermission  + ClarifyAnswered     => refused(wrong_answer);
        AwaitingPermission  + InformAnswered      => refused(wrong_answer);
        AwaitingPermission  + UnlockAnswered      => refused(wrong_answer);
        AwaitingPermission  + RunEnded         => Idle;

        AwaitingClarify     + PermissionsAsked => AwaitingPermission;
        AwaitingClarify     + ClarifyAsked     => AwaitingClarify;
        AwaitingClarify     + InformAsked      => AwaitingInform;
        AwaitingClarify     + UnlockAsked      => AwaitingSandboxUnlock;
        AwaitingClarify     + PermissionsAnswered => refused(wrong_answer);
        AwaitingClarify     + ClarifyAnswered     => Idle;
        AwaitingClarify     + InformAnswered      => refused(wrong_answer);
        AwaitingClarify     + UnlockAnswered      => refused(wrong_answer);
        AwaitingClarify     + RunEnded         => Idle;

        AwaitingInform      + PermissionsAsked => AwaitingPermission;
        AwaitingInform      + ClarifyAsked     => AwaitingClarify;
        AwaitingInform      + InformAsked      => AwaitingInform;
        AwaitingInform      + UnlockAsked      => AwaitingSandboxUnlock;
        AwaitingInform      + PermissionsAnswered => refused(wrong_answer);
        AwaitingInform      + ClarifyAnswered     => refused(wrong_answer);
        AwaitingInform      + InformAnswered      => Idle;
        AwaitingInform      + UnlockAnswered      => refused(wrong_answer);
        AwaitingInform      + RunEnded         => Idle;

        AwaitingSandboxUnlock + PermissionsAsked => AwaitingPermission;
        AwaitingSandboxUnlock + ClarifyAsked     => AwaitingClarify;
        AwaitingSandboxUnlock + InformAsked      => AwaitingInform;
        AwaitingSandboxUnlock + UnlockAsked      => AwaitingSandboxUnlock;
        AwaitingSandboxUnlock + PermissionsAnswered => refused(wrong_answer);
        AwaitingSandboxUnlock + ClarifyAnswered     => refused(wrong_answer);
        AwaitingSandboxUnlock + InformAnswered      => refused(wrong_answer);
        AwaitingSandboxUnlock + UnlockAnswered      => Idle;
        AwaitingSandboxUnlock + RunEnded         => Idle;
    }
}

/// The log's request / reply / run-ending events become the machine's inputs;
/// every other event (including `TurnResult(Pause)`) is not an input.
pub fn input_of_event(event: &Event) -> Option<Input> {
    use pb::event::Body;
    use pb::payload::Kind;
    match &event.body {
        Some(Body::Payload(p)) => match p.kind.as_ref() {
            Some(Kind::Permissions(_)) => Some(Input::PermissionsAsked(PermissionsAsked)),
            Some(Kind::Clarify(_)) => Some(Input::ClarifyAsked(ClarifyAsked)),
            Some(Kind::Inform(_)) => Some(Input::InformAsked(InformAsked)),
            Some(Kind::SandboxUnlock(_)) => Some(Input::UnlockAsked(UnlockAsked)),
            Some(Kind::PermissionsReply(_)) => {
                Some(Input::PermissionsAnswered(PermissionsAnswered))
            }
            Some(Kind::ClarifyReply(_)) => Some(Input::ClarifyAnswered(ClarifyAnswered)),
            Some(Kind::InformReply(_)) => Some(Input::InformAnswered(InformAnswered)),
            Some(Kind::SandboxUnlockReply(_)) => Some(Input::UnlockAnswered(UnlockAnswered)),
            Some(Kind::RunComplete(_)) | Some(Kind::RunCancelled(_)) | Some(Kind::RunFailed(_)) => {
                Some(Input::RunEnded(RunEnded))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The machine's projection plus the open request's items, read from the
/// request event the state points at. `SessionState` keeps its shape.
#[derive(Debug, Clone, PartialEq)]
pub struct PauseView {
    pub state: SessionState,
    /// The last request event's body of the open kind, so callers can read the
    /// items (or anything else) off it without a second walk.
    pub items: Option<pb::event::Body>,
}

/// Fold the events through the machine and return the pause state plus the
/// open request's items. Pure; `session_state(path)` = read events + this.
/// Not for resume pairing: `src/turn/resume.rs` keeps its own pairing because
/// it needs the paired reply event itself, not the state.
pub fn pause_state_of_events(events: &[Event]) -> PauseView {
    let mut state = State::Idle(Idle);
    let mut items = None;
    for event in events {
        let Some(input) = input_of_event(event) else {
            continue;
        };
        // Set and clear the items only AFTER the machine accepts the input: a
        // refused answer must leave the Awaiting state's items untouched (the
        // request stays open, wrong-answer refusals included).
        let step = PauseRequests::transition(state.clone(), input.clone());
        if step.refusal().is_some() {
            continue;
        }
        state = step.into_state();
        if matches!(
            input,
            Input::PermissionsAsked(_)
                | Input::ClarifyAsked(_)
                | Input::InformAsked(_)
                | Input::UnlockAsked(_)
        ) {
            items = event.body.clone();
        }
        if matches!(
            input,
            Input::PermissionsAnswered(_)
                | Input::ClarifyAnswered(_)
                | Input::InformAnswered(_)
                | Input::UnlockAnswered(_)
                | Input::RunEnded(_)
        ) {
            items = None;
        }
    }
    PauseView {
        state: session_state_of_machine_state(&state, items.as_ref()),
        items,
    }
}

/// The public enum keeps its five names; each variant is the machine's state
/// plus the items carried by the last request event of that kind.
fn session_state_of_machine_state(state: &State, items: Option<&pb::event::Body>) -> SessionState {
    use pb::payload::Kind;
    let kind = items.and_then(|body| match body {
        pb::event::Body::Payload(p) => p.kind.as_ref(),
        _ => None,
    });
    match state {
        State::Idle(Idle) => SessionState::Idle,
        State::AwaitingPermission(AwaitingPermission) => SessionState::AwaitingPermission {
            items: match kind {
                Some(Kind::Permissions(p)) => p.items.clone(),
                _ => Vec::new(),
            },
        },
        State::AwaitingClarify(AwaitingClarify) => SessionState::AwaitingClarify {
            items: match kind {
                Some(Kind::Clarify(c)) => c.items.clone(),
                _ => Vec::new(),
            },
        },
        State::AwaitingInform(AwaitingInform) => SessionState::AwaitingInform {
            items: match kind {
                Some(Kind::Inform(i)) => i.items.clone(),
                _ => Vec::new(),
            },
        },
        State::AwaitingSandboxUnlock(AwaitingSandboxUnlock) => {
            SessionState::AwaitingSandboxUnlock {
                items: match kind {
                    Some(Kind::SandboxUnlock(u)) => u.items.clone(),
                    _ => Vec::new(),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::events;
    use crate::session::log::read_events;
    use state_graph::Machine;

    /// Mint an event the way the log tests do (chaining is irrelevant here).
    fn mint(body: pb::event::Body) -> Event {
        crate::proto::envelope::mint(body, None, crate::proto::envelope::EventScope::Session)
    }

    fn write(path: &std::path::Path, bodies: &[pb::event::Body]) {
        let mut prev: Option<Event> = None;
        // Scope tracking, the way the recorder stamps coordinates: run bodies
        // carry the run index, turn bodies the run+turn, replies inherit the
        // open coordinates, and anything before the first RunStart is
        // session-level.
        let mut last_run: Option<u32> = None;
        let mut last_turn: Option<u32> = None;
        for body in bodies {
            use pb::event::Body;
            use pb::payload::Kind;
            let kind = match &body {
                Body::Payload(p) => p.kind.as_ref(),
                _ => None,
            };
            let scope = match kind {
                Some(Kind::RunStart(start)) => {
                    last_run = Some(start.index);
                    last_turn = None;
                    crate::proto::envelope::EventScope::Run { run: start.index }
                }
                Some(Kind::TurnStart(turn)) => {
                    last_turn = Some(turn.index);
                    crate::proto::envelope::EventScope::Turn {
                        run: last_run.unwrap_or(0),
                        turn: turn.index,
                    }
                }
                Some(Kind::TurnResult(result)) => crate::proto::envelope::EventScope::Turn {
                    run: last_run.unwrap_or(0),
                    turn: result.index,
                },
                Some(Kind::RunComplete(_))
                | Some(Kind::RunCancelled(_))
                | Some(Kind::RunFailed(_)) => crate::proto::envelope::EventScope::Run {
                    run: last_run.unwrap_or(0),
                },
                _ => match (last_run, last_turn) {
                    (Some(run), Some(turn)) => {
                        crate::proto::envelope::EventScope::Turn { run, turn }
                    }
                    (Some(run), None) => crate::proto::envelope::EventScope::Run { run },
                    (None, _) => crate::proto::envelope::EventScope::Session,
                },
            };
            let ev = crate::proto::envelope::mint(body.clone(), prev.as_ref(), scope);
            let json = serde_json::to_string(&ev).unwrap();
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            writeln!(file, "{json}").unwrap();
            prev = Some(ev);
        }
    }

    fn permission_item(id: &str) -> pb::PermissionItem {
        pb::PermissionItem {
            id: id.into(),
            cmd: "edit src/lib.rs".into(),
            ..Default::default()
        }
    }

    fn clarify_item(id: &str) -> pb::ClarifyItem {
        pb::ClarifyItem {
            id: id.into(),
            content: "which database?".into(),
            ..Default::default()
        }
    }

    fn inform_item(id: &str) -> pb::InformItem {
        pb::InformItem {
            id: id.into(),
            content: "note".into(),
            ..Default::default()
        }
    }

    fn unlock_item(id: &str) -> pb::SandboxUnlockItem {
        pb::SandboxUnlockItem {
            id: id.into(),
            tool_name: "write".into(),
            resource: "/built/example.txt".into(),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec![],
        }
    }

    // ── the five story tests ─────────────────────────────────────────────

    #[test]
    fn a_request_opens_its_awaiting_state() {
        for (body, expected) in [
            (
                events::permissions(&[permission_item("p1")]),
                SessionState::AwaitingPermission {
                    items: vec![permission_item("p1")],
                },
            ),
            (
                events::clarify(&[clarify_item("c1")]),
                SessionState::AwaitingClarify {
                    items: vec![clarify_item("c1")],
                },
            ),
            (
                events::inform(&[inform_item("i1")]),
                SessionState::AwaitingInform {
                    items: vec![inform_item("i1")],
                },
            ),
            (
                events::sandbox_unlock(&[unlock_item("u1")]),
                SessionState::AwaitingSandboxUnlock {
                    items: vec![unlock_item("u1")],
                },
            ),
        ] {
            let view = pause_state_of_events(&[mint(body)]);
            assert_eq!(view.state, expected);
        }
    }

    #[test]
    fn a_second_request_replaces_the_first() {
        let events = vec![
            mint(events::permissions(&[permission_item("p1")])),
            mint(events::clarify(&[clarify_item("c1")])),
        ];
        let view = pause_state_of_events(&events);
        assert_eq!(
            view.state,
            SessionState::AwaitingClarify {
                items: vec![clarify_item("c1")]
            }
        );
    }

    #[test]
    fn a_wrong_kind_answer_does_not_close_the_open_request() {
        for (request, request_state, wrong_reply) in [
            (
                events::permissions(&[permission_item("p1")]),
                SessionState::AwaitingPermission {
                    items: vec![permission_item("p1")],
                },
                events::clarify_reply(&[pb::ClarifyReplyItem {
                    id: "p1".into(),
                    content: "postgres".into(),
                    reasoning: None,
                }]),
            ),
            (
                events::clarify(&[clarify_item("c1")]),
                SessionState::AwaitingClarify {
                    items: vec![clarify_item("c1")],
                },
                events::permissions_reply(&[pb::PermissionsReplyItem {
                    id: "c1".into(),
                    decision: pb::Decision::Allow as i32,
                    text: None,
                    scope: pb::Scope::Once as i32,
                }]),
            ),
            (
                events::inform(&[inform_item("i1")]),
                SessionState::AwaitingInform {
                    items: vec![inform_item("i1")],
                },
                events::sandbox_unlock_reply(&[pb::SandboxUnlockReplyItem {
                    id: "i1".into(),
                    decision: pb::Decision::Allow as i32,
                    scope: pb::Scope::Once as i32,
                    resource: None,
                }]),
            ),
            (
                events::sandbox_unlock(&[unlock_item("u1")]),
                SessionState::AwaitingSandboxUnlock {
                    items: vec![unlock_item("u1")],
                },
                events::inform_reply(&[pb::InformReplyItem {
                    id: "u1".into(),
                    content: "done".into(),
                }]),
            ),
        ] {
            let events = vec![mint(request), mint(wrong_reply)];
            let view = pause_state_of_events(&events);
            assert_eq!(
                view.state, request_state,
                "a wrong-kind answer must leave the open request's Awaiting state, with its items"
            );
        }
    }

    #[test]
    fn a_wrong_kind_answer_keeps_the_open_requests_items() {
        let events = vec![
            mint(events::permissions(&[permission_item("p1")])),
            mint(events::clarify_reply(&[pb::ClarifyReplyItem {
                id: "p1".into(),
                content: "postgres".into(),
                reasoning: None,
            }])),
        ];
        let view = pause_state_of_events(&events);
        assert_eq!(
            view.state,
            SessionState::AwaitingPermission {
                items: vec![permission_item("p1")],
            }
        );
        assert!(view.items.is_some());
    }

    #[test]
    fn an_answer_of_the_right_kind_closes_it() {
        for (request, right_reply) in [
            (
                events::permissions(&[permission_item("p1")]),
                events::permissions_reply(&[pb::PermissionsReplyItem {
                    id: "p1".into(),
                    decision: pb::Decision::Allow as i32,
                    text: None,
                    scope: pb::Scope::Once as i32,
                }]),
            ),
            (
                events::clarify(&[clarify_item("c1")]),
                events::clarify_reply(&[pb::ClarifyReplyItem {
                    id: "c1".into(),
                    content: "postgres".into(),
                    reasoning: None,
                }]),
            ),
            (
                events::inform(&[inform_item("i1")]),
                events::inform_reply(&[pb::InformReplyItem {
                    id: "i1".into(),
                    content: "done".into(),
                }]),
            ),
            (
                events::sandbox_unlock(&[unlock_item("u1")]),
                events::sandbox_unlock_reply(&[pb::SandboxUnlockReplyItem {
                    id: "u1".into(),
                    decision: pb::Decision::Allow as i32,
                    scope: pb::Scope::Once as i32,
                    resource: None,
                }]),
            ),
        ] {
            let events = vec![mint(request), mint(right_reply)];
            let view = pause_state_of_events(&events);
            assert_eq!(view.state, SessionState::Idle);
            assert!(view.items.is_none());
        }
    }

    #[test]
    fn a_reply_returns_to_idle() {
        let events = vec![
            mint(events::clarify(&[clarify_item("c1")])),
            mint(events::clarify_reply(&[pb::ClarifyReplyItem {
                id: "c1".into(),
                content: "postgres".into(),
                reasoning: None,
            }])),
        ];
        let view = pause_state_of_events(&events);
        assert_eq!(view.state, SessionState::Idle);
        assert!(view.items.is_none());
    }

    #[test]
    fn a_stray_reply_leaves_idle_idle() {
        let events = vec![mint(events::clarify_reply(&[pb::ClarifyReplyItem {
            id: "c1".into(),
            content: "postgres".into(),
            reasoning: None,
        }]))];
        let view = pause_state_of_events(&events);
        assert_eq!(view.state, SessionState::Idle);
    }

    #[test]
    fn a_run_ending_returns_to_idle() {
        for ending in [
            events::run_complete(pb::RunComplete::default()),
            events::run_cancelled(pb::RunCancelled::default()),
            events::run_failed(pb::RunFailed::default()),
        ] {
            let events = vec![
                mint(events::permissions(&[permission_item("p1")])),
                mint(ending),
            ];
            let view = pause_state_of_events(&events);
            assert_eq!(view.state, SessionState::Idle);
        }
    }

    #[test]
    fn a_turn_result_pause_is_not_an_input() {
        let events = vec![mint(events::turn_result(pb::TurnResult::default()))];
        assert_eq!(input_of_event(&events[0]), None);
        let view = pause_state_of_events(&events);
        assert_eq!(view.state, SessionState::Idle);
    }

    // ── the library's structural checks ──────────────────────────────────

    /// 5 states x 9 inputs = 45 rows, no wildcard; the `machine!` macro itself
    /// fails the build on an unreachable state or a dead end (a state with no
    /// row that moves to another state), so a compiling machine proves both.
    #[test]
    fn table_is_complete_reachable_and_has_no_dead_ends() {
        assert_eq!(PauseRequests::GRAPH.states.len(), 5);
        assert_eq!(PauseRequests::GRAPH.inputs.len(), 9);
        assert_eq!(PauseRequests::GRAPH.rows.len(), 45);
        for row in PauseRequests::GRAPH.rows {
            assert!(
                !row.targets.is_empty() || !row.refusals.is_empty(),
                "row {} + {} must not be a silent wildcard",
                row.state,
                row.input
            );
        }
    }

    /// The only moves the design allows (m2).
    const ALLOWED_MOVES: &[(&str, &str, &str)] = &[
        ("Idle", "PermissionsAsked", "AwaitingPermission"),
        ("Idle", "ClarifyAsked", "AwaitingClarify"),
        ("Idle", "InformAsked", "AwaitingInform"),
        ("Idle", "UnlockAsked", "AwaitingSandboxUnlock"),
        ("Idle", "PermissionsAnswered", "Idle"),
        ("Idle", "ClarifyAnswered", "Idle"),
        ("Idle", "InformAnswered", "Idle"),
        ("Idle", "UnlockAnswered", "Idle"),
        ("Idle", "RunEnded", "Idle"),
        (
            "AwaitingPermission",
            "PermissionsAsked",
            "AwaitingPermission",
        ),
        ("AwaitingPermission", "ClarifyAsked", "AwaitingClarify"),
        ("AwaitingPermission", "InformAsked", "AwaitingInform"),
        ("AwaitingPermission", "UnlockAsked", "AwaitingSandboxUnlock"),
        ("AwaitingPermission", "PermissionsAnswered", "Idle"),
        (
            "AwaitingPermission",
            "ClarifyAnswered",
            "AwaitingPermission",
        ),
        ("AwaitingPermission", "InformAnswered", "AwaitingPermission"),
        ("AwaitingPermission", "UnlockAnswered", "AwaitingPermission"),
        ("AwaitingPermission", "RunEnded", "Idle"),
        ("AwaitingClarify", "PermissionsAsked", "AwaitingPermission"),
        ("AwaitingClarify", "ClarifyAsked", "AwaitingClarify"),
        ("AwaitingClarify", "InformAsked", "AwaitingInform"),
        ("AwaitingClarify", "UnlockAsked", "AwaitingSandboxUnlock"),
        ("AwaitingClarify", "PermissionsAnswered", "AwaitingClarify"),
        ("AwaitingClarify", "ClarifyAnswered", "Idle"),
        ("AwaitingClarify", "InformAnswered", "AwaitingClarify"),
        ("AwaitingClarify", "UnlockAnswered", "AwaitingClarify"),
        ("AwaitingClarify", "RunEnded", "Idle"),
        ("AwaitingInform", "PermissionsAsked", "AwaitingPermission"),
        ("AwaitingInform", "ClarifyAsked", "AwaitingClarify"),
        ("AwaitingInform", "InformAsked", "AwaitingInform"),
        ("AwaitingInform", "UnlockAsked", "AwaitingSandboxUnlock"),
        ("AwaitingInform", "PermissionsAnswered", "AwaitingInform"),
        ("AwaitingInform", "ClarifyAnswered", "AwaitingInform"),
        ("AwaitingInform", "InformAnswered", "Idle"),
        ("AwaitingInform", "UnlockAnswered", "AwaitingInform"),
        ("AwaitingInform", "RunEnded", "Idle"),
        (
            "AwaitingSandboxUnlock",
            "PermissionsAsked",
            "AwaitingPermission",
        ),
        ("AwaitingSandboxUnlock", "ClarifyAsked", "AwaitingClarify"),
        ("AwaitingSandboxUnlock", "InformAsked", "AwaitingInform"),
        (
            "AwaitingSandboxUnlock",
            "UnlockAsked",
            "AwaitingSandboxUnlock",
        ),
        (
            "AwaitingSandboxUnlock",
            "PermissionsAnswered",
            "AwaitingSandboxUnlock",
        ),
        (
            "AwaitingSandboxUnlock",
            "ClarifyAnswered",
            "AwaitingSandboxUnlock",
        ),
        (
            "AwaitingSandboxUnlock",
            "InformAnswered",
            "AwaitingSandboxUnlock",
        ),
        ("AwaitingSandboxUnlock", "UnlockAnswered", "Idle"),
        ("AwaitingSandboxUnlock", "RunEnded", "Idle"),
    ];

    #[test]
    fn every_transition_takes_only_an_allowed_move() {
        for (from_name, state) in [
            ("Idle", State::Idle(Idle)),
            (
                "AwaitingPermission",
                State::AwaitingPermission(AwaitingPermission),
            ),
            ("AwaitingClarify", State::AwaitingClarify(AwaitingClarify)),
            ("AwaitingInform", State::AwaitingInform(AwaitingInform)),
            (
                "AwaitingSandboxUnlock",
                State::AwaitingSandboxUnlock(AwaitingSandboxUnlock),
            ),
        ] {
            for input in [
                Input::PermissionsAsked(PermissionsAsked),
                Input::ClarifyAsked(ClarifyAsked),
                Input::InformAsked(InformAsked),
                Input::UnlockAsked(UnlockAsked),
                Input::PermissionsAnswered(PermissionsAnswered),
                Input::ClarifyAnswered(ClarifyAnswered),
                Input::InformAnswered(InformAnswered),
                Input::UnlockAnswered(UnlockAnswered),
                Input::RunEnded(RunEnded),
            ] {
                let step = PauseRequests::transition(state.clone(), input.clone());
                let input_name = input_name(&input);
                let refused = step.refusal().is_some();
                let to = state_name_of(step.into_state());
                assert!(
                    ALLOWED_MOVES
                        .iter()
                        .any(|(f, i, t)| { *f == from_name && *i == input_name && *t == to }),
                    "{from_name} + {input_name} -> {to} is not an allowed move"
                );
                assert!(
                    !refused || to == from_name,
                    "a refusal must leave the state in place: {from_name} + {input_name}"
                );
            }
        }
    }

    fn input_name(input: &Input) -> &'static str {
        match input {
            Input::PermissionsAsked(_) => "PermissionsAsked",
            Input::ClarifyAsked(_) => "ClarifyAsked",
            Input::InformAsked(_) => "InformAsked",
            Input::UnlockAsked(_) => "UnlockAsked",
            Input::PermissionsAnswered(_) => "PermissionsAnswered",
            Input::ClarifyAnswered(_) => "ClarifyAnswered",
            Input::InformAnswered(_) => "InformAnswered",
            Input::UnlockAnswered(_) => "UnlockAnswered",
            Input::RunEnded(_) => "RunEnded",
        }
    }

    fn state_name_of(state: State) -> &'static str {
        match state {
            State::Idle(_) => "Idle",
            State::AwaitingPermission(_) => "AwaitingPermission",
            State::AwaitingClarify(_) => "AwaitingClarify",
            State::AwaitingInform(_) => "AwaitingInform",
            State::AwaitingSandboxUnlock(_) => "AwaitingSandboxUnlock",
        }
    }

    // ── diagram ──────────────────────────────────────────────────────────

    #[test]
    fn diagram_is_current() {
        state_graph_diagram::assert_diagram_current::<PauseRequests>(
            "src/session/pause_machine.diag.json",
        );
    }

    // ── log replay against the recorded state table ──────────────────────

    /// The recorded state of each fixture log at each transition point: for
    /// every log, `(event_index_at_which_the_state_changed, state_name)`
    /// pairs, starting at the empty prefix. Baked by replaying the fixtures
    /// prefix by prefix when this table was written; the machine must keep
    /// agreeing with it, and a fixture change that moves a boundary must
    /// update the table on purpose.
    fn recorded_state_table() -> &'static [(&'static str, &'static [(usize, &'static str)])] {
        use std::sync::OnceLock;
        static TABLE: OnceLock<Vec<(&'static str, &'static [(usize, &'static str)])>> =
            OnceLock::new();
        TABLE
            .get_or_init(|| {
                let idle: &[(usize, &'static str)] = &[(0, "Idle")];
                vec![
                    (
                        "built-clarify-pause.jsonl",
                        &[(0, "Idle"), (3, "AwaitingClarify")],
                    ),
                    (
                        "built-inform-pause.jsonl",
                        &[(0, "Idle"), (3, "AwaitingInform")],
                    ),
                    (
                        "built-permissions-answered-then-run-closed.jsonl",
                        &[(0, "Idle"), (4, "AwaitingPermission"), (6, "Idle")],
                    ),
                    (
                        "built-unlock-pause.jsonl",
                        &[(0, "Idle"), (2, "AwaitingSandboxUnlock")],
                    ),
                    (
                        "built-unlock-answered-permission-open.jsonl",
                        &[
                            (0, "Idle"),
                            (2, "AwaitingSandboxUnlock"),
                            (3, "Idle"),
                            (4, "AwaitingPermission"),
                        ],
                    ),
                    ("session-s1d887e7b.jsonl", idle),
                    ("session-s3953b425.jsonl", idle),
                    ("session-s5572da43.jsonl", idle),
                    ("session-s965891f1.jsonl", idle),
                    ("session-s998c4d7d.jsonl", idle),
                    ("session-sc57df458.jsonl", idle),
                    ("session-sf24f2235.jsonl", idle),
                    (
                        "session-sf45eee3e.jsonl",
                        &[
                            (0, "Idle"),
                            (9, "AwaitingPermission"),
                            (11, "Idle"),
                            (21, "AwaitingPermission"),
                            (23, "Idle"),
                            (38, "AwaitingPermission"),
                            (40, "Idle"),
                        ],
                    ),
                ]
            })
            .as_slice()
    }

    /// Every log in tests/fixtures/logs/ — the 8 recorded fixtures and the
    /// 4 hand-built ones — folded prefix by prefix: each prefix's state must
    /// match the recorded transition table baked when this test was written
    /// (the old backward walk's answer, recorded before its deletion).
    #[test]
    fn every_prefix_of_every_recorded_log_has_its_recorded_state() {
        let fixtures = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("tests/fixtures/logs");
        let table = recorded_state_table();
        let mut seen = 0;
        for (name, transitions) in table {
            let path = fixtures.join(name);
            seen += 1;
            let events = read_events(&path).expect("the log reads");
            let mut boundaries = transitions.iter();
            let (mut at, mut want) = {
                let first = boundaries
                    .next()
                    .expect("a table starts at the empty prefix");
                (first.0, first.1)
            };
            let mut current = want;
            for n in 0..=events.len() {
                if n == at {
                    current = want;
                    if let Some(next) = boundaries.next() {
                        at = next.0;
                        want = next.1;
                    } else {
                        at = usize::MAX;
                    }
                }
                let view = pause_state_of_events(&events[..n]);
                let got = match view.state {
                    SessionState::Idle => "Idle",
                    SessionState::AwaitingPermission { .. } => "AwaitingPermission",
                    SessionState::AwaitingClarify { .. } => "AwaitingClarify",
                    SessionState::AwaitingInform { .. } => "AwaitingInform",
                    SessionState::AwaitingSandboxUnlock { .. } => "AwaitingSandboxUnlock",
                };
                assert_eq!(
                    got,
                    current,
                    "{} prefix {n}: machine and recorded state disagree",
                    path.display()
                );
            }
        }
        // 8 recorded fixtures + 4 built logs.
        assert!(seen >= 12, "the fixtures are present, saw {seen}");
    }

    /// One-off generator for the hand-built logs (run with
    /// GAIT_WRITE_BUILT_LOGS=1); not a gate.
    #[test]
    #[ignore]
    fn generate_built_logs_once() {
        if std::env::var_os("GAIT_WRITE_BUILT_LOGS").is_none() {
            return;
        }
        let fixtures = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("tests/fixtures/logs");
        let logs: &[(&str, Vec<pb::event::Body>)] = &[
            (
                "built-clarify-pause",
                vec![
                    events::session_start("sbuilt1".into(), None, None, false),
                    events::user_text("please proceed".into()),
                    events::clarify(&[clarify_item("c1")]),
                ],
            ),
            (
                "built-inform-pause",
                vec![
                    events::session_start("sbuilt2".into(), None, None, false),
                    events::user_text("go on".into()),
                    events::inform(&[inform_item("i1")]),
                ],
            ),
            (
                "built-unlock-pause",
                vec![
                    events::session_start("sbuilt3".into(), None, None, false),
                    events::sandbox_unlock(&[pb::SandboxUnlockItem {
                        id: "u1".into(),
                        tool_name: "write".into(),
                        resource: "/built/example.txt".into(),
                        dimension: "write".into(),
                        preview: None,
                        config_key: None,
                        config_value: None,
                        resources: vec![],
                    }]),
                ],
            ),
            (
                "built-permissions-answered-then-run-closed",
                vec![
                    events::session_start("sbuilt4".into(), None, None, false),
                    events::run_start(pb::RunStart {
                        run_id: "built4-run".into(),
                        index: 0,
                        ..Default::default()
                    }),
                    events::turn_start(pb::TurnStart {
                        turn_id: "built4-t0".into(),
                        index: 0,
                        ..Default::default()
                    }),
                    events::permissions(&[permission_item("p1")]),
                    events::turn_result(pb::TurnResult {
                        turn_id: "built4-t0".into(),
                        index: 0,
                        steps: vec![pb::StepResult {
                            index: 0,
                            ..Default::default()
                        }],
                        outcome: Some(pb::turn_result::Outcome::Pause(pb::TurnPause {
                            reason: pb::PauseReason::Permissions as i32,
                            request_event_id: "built4-perm".into(),
                        })),
                        ..Default::default()
                    }),
                    events::permissions_reply(&[pb::PermissionsReplyItem {
                        id: "p1".into(),
                        decision: pb::Decision::Allow as i32,
                        text: None,
                        scope: pb::Scope::Once as i32,
                    }]),
                    events::turn_start(pb::TurnStart {
                        turn_id: "built4-t1".into(),
                        index: 1,
                        ..Default::default()
                    }),
                    events::turn_result(pb::TurnResult {
                        turn_id: "built4-t1".into(),
                        index: 1,
                        steps: vec![pb::StepResult {
                            index: 0,
                            ..Default::default()
                        }],
                        usage: Some(pb::TurnTokenUsage::default()),
                        outcome: Some(pb::turn_result::Outcome::Done(Default::default())),
                        ..Default::default()
                    }),
                    events::run_complete(pb::RunComplete::default()),
                ],
            ),
            (
                "built-unlock-answered-permission-open",
                vec![
                    events::session_start("sbuilt5".into(), None, None, false),
                    events::sandbox_unlock(&[unlock_item("u1")]),
                    events::sandbox_unlock_reply(&[pb::SandboxUnlockReplyItem {
                        id: "u1".into(),
                        decision: pb::Decision::Allow as i32,
                        scope: pb::Scope::Once as i32,
                        resource: None,
                    }]),
                    events::permissions(&[permission_item("p1")]),
                ],
            ),
        ];
        for (name, bodies) in logs {
            let path = fixtures.join(format!("{name}.jsonl"));
            std::fs::remove_file(&path).ok();
            write(&path, bodies);
            let events = read_events(&path).unwrap();
            let msgs = crate::session::retrace::messages(&events).unwrap();
            let mut out = format!("events {}\nmessages {}\n", events.len(), msgs.len());
            for m in &msgs {
                let d = format!("{m:?}");
                out.push_str(d.split(|c: char| !c.is_alphanumeric()).next().unwrap_or(""));
                out.push('\n');
            }
            let agent = crate::session::retrace::active_agent(
                &events,
                crate::session::retrace::AgentState::default(),
            );
            out.push_str(&format!("tools {}\n", agent.tools.len()));
            out.push_str(&format!(
                "mutations {}\n",
                crate::session::retrace::active_mutations(&events).len()
            ));
            std::fs::write(fixtures.join(format!("{name}.shape")), out).unwrap();
        }
    }
}

//! # Permission grants — projection + session∪once union
//!
//! This is the single owner of the *effective-allow* materialization for the
//! permission gate. The gate matches tool calls against a flat `Vec<String>`
//! of allowed patterns; this module produces that vec from three sources:
//!
//! - `seed` — the config baseline (global + agent grants, passed in by caller),
//! - `session` grants — `PermissionsReply` events with `Scope::Session`,
//! - `once` grants — `PermissionsReply` events with `Scope::Once` (cleared at
//!   `RunComplete` by the `ActivePermissions` projection).
//!
//! The underlying fold is the [`ActivePermissions`] projection in
//! [`crate::session::retrace`]; this module re-exports the projection + state
//! types and owns the `session ∪ once` union. The mutation cascade (the
//! non-permission-specific `Redact`/`Replace` fold) stays with the caller —
//! this fn receives the already-cascaded event+mutation slices and only runs
//! the permission projection on top.
//!
//! Behavior is identical to the previous inline computation in
//! `turn/mod.rs`; this is a pure relocation.

pub use crate::session::retrace::ActivePermissions;
#[allow(unused_imports)]
pub use crate::session::retrace::AllowState;

use crate::proto::gait::log::v1::Event;
use crate::session::retrace::{run_projection, MutationState};
use std::collections::HashSet;

/// Resolve the config seed + replayed session grants into the flat
/// allow-list the gate matches against: `session`, seeded by `seed`
/// (config global+agent). A `Once`-scope Allow grants nothing here — it
/// approves only the call it was asked about. Callers still build `evs`/`muts` via
/// `active_mutations` + `apply_cascade` (the mutation cascade is not
/// permission-specific and stays with the caller) — this fn only runs the
/// [`ActivePermissions`] projection and unions `session ∪ once`.
pub fn effective_allow(
    seed: HashSet<String>,
    evs: &[Event],
    muts: &std::collections::HashMap<String, MutationState>,
) -> Vec<String> {
    let st = run_projection(&ActivePermissions { seed }, evs, muts);
    st.session.iter().cloned().collect()
}

/// The Once-scope Allow patterns that cover the *pending* verifier attempt, and
/// nothing else. An ordinary approved call is run directly from the reply by the
/// resume path, so a once grant needs no stored state; the one exception is the
/// `verified_goal` verifier: after its approval pauses the run, the next
/// `verify_completion` gates the same command again through
/// `dispatch_verifier`. This fold walks the log and returns the `text` of
/// Once-scope Allow reply items with id `verified_goal` that appear after the
/// last `verified_goal` event with status `pending`, with no `passed` or
/// `failed` `verified_goal` event after them. Pure; nothing is stored.
pub fn verifier_once_allow(
    evs: &[Event],
    muts: &std::collections::HashMap<String, MutationState>,
) -> Vec<String> {
    let mut active = false;
    let mut out: Vec<String> = Vec::new();
    for (ev, kind) in crate::session::retrace::effective_kinds(evs, muts) {
        match kind {
            crate::proto::gait::log::v1::payload::Kind::Raw(raw)
                if raw.r#type == "verified_goal" =>
            {
                let status = raw
                    .payload
                    .as_ref()
                    .and_then(|p| p.fields.get("status"))
                    .and_then(|v| match &v.kind {
                        Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.as_str()),
                        _ => None,
                    });
                match status {
                    Some("pending") => {
                        active = true;
                        out.clear();
                    }
                    Some("passed") | Some("failed") => {
                        active = false;
                        out.clear();
                    }
                    _ => {}
                }
                let _ = ev;
            }
            crate::proto::gait::log::v1::payload::Kind::PermissionsReply(r) if active => {
                for item in &r.items {
                    let decision = crate::proto::gait::log::v1::Decision::try_from(item.decision)
                        .unwrap_or(crate::proto::gait::log::v1::Decision::Unspecified);
                    let scope = crate::proto::gait::log::v1::Scope::try_from(item.scope)
                        .unwrap_or(crate::proto::gait::log::v1::Scope::Unspecified);
                    if item.id == "verified_goal"
                        && decision == crate::proto::gait::log::v1::Decision::Allow
                        && scope == crate::proto::gait::log::v1::Scope::Once
                    {
                        if let Some(text) = &item.text {
                            out.push(text.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Deny-side mirror of [`effective_allow`]: session-scoped Reject patterns
/// (the `deny_session` bucket of [`crate::session::retrace::AllowState`]),
/// to be unioned into the gate's `deny` list. There is no once-scoped
/// equivalent — once-scoped Deny is a deliberate no-op, matching plain
/// "Reject" today. `seed` is empty here; the config/agent deny baseline is
/// unioned in separately by the caller via `merge_deny`.
pub fn effective_deny_session(
    evs: &[Event],
    muts: &std::collections::HashMap<String, MutationState>,
) -> Vec<String> {
    let st = run_projection(
        &ActivePermissions {
            seed: HashSet::new(),
        },
        evs,
        muts,
    );
    st.deny_session.into_iter().collect()
}

/// Overlay an active mode's allow/deny policy onto the resolved turn policy.
/// `None` for either is the identity (default / no mode, or a mode with an
/// empty list). Deny is monotonic (unioned via `merge_deny`, dedup, config
/// order first — see that fn's doc). Allow is a plain union: mode allow
/// entries are appended after `effective_allow`'s existing entries,
/// deduped. Pure; no I/O.
pub fn overlay_mode_permissions(
    effective_allow: Vec<String>,
    deny: Vec<String>,
    mode_allow: Option<&Vec<String>>,
    mode_deny: Option<&Vec<String>>,
) -> (Vec<String>, Vec<String>) {
    let effective_allow = match mode_allow {
        Some(mode_allow) => {
            let mut ea = effective_allow;
            for p in mode_allow {
                if !ea.contains(p) {
                    ea.push(p.clone());
                }
            }
            ea
        }
        None => effective_allow,
    };
    let deny = match mode_deny {
        Some(mode_deny) => crate::permissions::merge_deny(&deny, mode_deny),
        None => deny,
    };
    (effective_allow, deny)
}

/// What the user answered to the last answered permission pause. The approved
/// calls are run by the turn itself, once, directly from the stored pause —
/// this fold says what was answered so the resume path can replay it without
/// re-asking. Pure; no I/O.
///
/// Takes the LAST `Permissions` event and the `PermissionsReply` after it
/// (no reply: everything empty). Items are grouped by id: an id is approved
/// only if a reply for it says Allow and none says Deny; any Deny makes it
/// rejected; no reply leaves it in neither list. An id that already has a
/// `ToolCall` after that `Permissions` is left out (the call already ran).
/// Everything is empty if a `RunComplete`, `RunCancelled` or `RunFailed`
/// follows the reply. `TurnStart` and user text after the reply change
/// nothing. The `verified_goal` id never appears in the lists; `verifier`
/// says the verifier pause was approved and not yet used — false once a
/// `verified_goal` event with any status other than `pending` follows the
/// `Permissions`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Answered {
    /// Calls to run now: (tool_call_id, tool_name, tool_args), in the order of the pause.
    pub approved: Vec<(String, String, Option<pbjson_types::Struct>)>,
    /// Calls the user refused, same shape.
    pub rejected: Vec<(String, String, Option<pbjson_types::Struct>)>,
    /// The verifier command's pause (item id `verified_goal`) was approved and not yet used.
    pub verifier: bool,
}

pub fn answered_pause(
    evs: &[Event],
    muts: &std::collections::HashMap<String, MutationState>,
) -> Answered {
    use crate::proto::gait::log::v1::payload::Kind;
    use crate::proto::gait::log::v1::{Decision, Scope};

    let mut out = Answered::default();

    // The LAST Permissions event.
    let ask_idx = evs.iter().rposition(|ev| {
        matches!(
            crate::session::retrace::effective_kinds(std::slice::from_ref(ev), muts).next(),
            Some((_, Kind::Permissions(_)))
        )
    });
    let Some(ask_idx) = ask_idx else {
        return out;
    };

    // First reply after it, and what followed.
    let mut reply_idx: Option<usize> = None;
    for (i, ev) in evs.iter().enumerate().skip(ask_idx + 1) {
        let Some((_, kind)) =
            crate::session::retrace::effective_kinds(std::slice::from_ref(ev), muts).next()
        else {
            continue;
        };
        if reply_idx.is_none() {
            if matches!(kind, Kind::PermissionsReply(_)) {
                reply_idx = Some(i);
            }
            continue;
        }
        if matches!(
            kind,
            Kind::RunComplete(_) | Kind::RunCancelled(_) | Kind::RunFailed(_)
        ) {
            return Answered::default();
        }
    }
    let Some(reply_idx) = reply_idx else {
        return out;
    };

    // Group reply items by id (over all reply events after the pause).
    // allowed[id] / denied[id] say some reply said Allow / Deny.
    let mut allowed: HashSet<String> = HashSet::new();
    let mut denied: HashSet<String> = HashSet::new();
    for ev in &evs[reply_idx..] {
        let Some((_, kind)) =
            crate::session::retrace::effective_kinds(std::slice::from_ref(ev), muts).next()
        else {
            continue;
        };
        if let Kind::PermissionsReply(r) = kind {
            for item in &r.items {
                let decision = Decision::try_from(item.decision).unwrap_or(Decision::Unspecified);
                let _ = Scope::try_from(item.scope).unwrap_or(Scope::Unspecified);
                match decision {
                    Decision::Allow => {
                        allowed.insert(item.id.clone());
                    }
                    Decision::Deny => {
                        denied.insert(item.id.clone());
                    }
                    Decision::Unspecified => {}
                }
            }
        }
    }

    // The ask items, in pause order. Skip ids that already have a ToolCall
    // after the Permissions (the call was already run from an earlier resume).
    let mut ran: HashSet<String> = HashSet::new();
    for ev in &evs[ask_idx + 1..] {
        let Some((_, kind)) =
            crate::session::retrace::effective_kinds(std::slice::from_ref(ev), muts).next()
        else {
            continue;
        };
        if let Kind::ToolCall(tc) = kind {
            ran.insert(tc.call_id.clone());
        }
    }

    // verifier flag: false once a verified_goal event with a non-pending
    // status follows the Permissions.
    out.verifier = allowed.contains("verified_goal")
        && !evs[reply_idx..].iter().any(|ev| {
            let Some((_, kind)) =
                crate::session::retrace::effective_kinds(std::slice::from_ref(ev), muts).next()
            else {
                return false;
            };
            match kind {
                Kind::Raw(raw) if raw.r#type == "verified_goal" => {
                    let status = raw
                        .payload
                        .as_ref()
                        .and_then(|p| p.fields.get("status"))
                        .and_then(|v| match &v.kind {
                            Some(pbjson_types::value::Kind::StringValue(s)) => Some(s.as_str()),
                            _ => None,
                        });
                    status.map(|s| s != "pending").unwrap_or(false)
                }
                _ => false,
            }
        });

    let push = |map: &mut Vec<(String, String, Option<pbjson_types::Struct>)>,
                item: &crate::proto::gait::log::v1::PermissionItem| {
        map.push((
            item.id.clone(),
            item.tool_name.clone(),
            item.tool_args.clone(),
        ));
    };
    let Some((_, ask_kind)) =
        crate::session::retrace::effective_kinds(std::slice::from_ref(&evs[ask_idx]), muts).next()
    else {
        return out;
    };
    let Kind::Permissions(ask) = ask_kind else {
        return out;
    };
    for item in &ask.items {
        if item.id == "verified_goal" {
            continue; // never in the lists
        }
        if ran.contains(&item.id) {
            continue; // the call already ran
        }
        if denied.contains(&item.id) {
            push(&mut out.rejected, item);
        } else if allowed.contains(&item.id) {
            push(&mut out.approved, item);
        }
        // no reply for this id: neither list
    }
    out
}

#[cfg(test)]
mod effective_deny_session_tests {
    use super::*;
    use crate::proto::events;
    use crate::proto::gait::log::v1 as pb;

    fn mint_events(bodies: Vec<pb::event::Body>) -> Vec<Event> {
        bodies
            .into_iter()
            .map(|body| {
                crate::proto::envelope::mint(
                    body,
                    None,
                    crate::proto::envelope::EventScope::Step {
                        run: 0,
                        turn: 0,
                        step: 0,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn session_scoped_reject_is_unioned_in() {
        let evs = mint_events(vec![events::permissions_reply(&[
            pb::PermissionsReplyItem {
                id: "1".into(),
                decision: pb::Decision::Deny as i32,
                text: Some("shell:curl *".into()),
                scope: pb::Scope::Session as i32,
            },
        ])]);
        let deny = effective_deny_session(&evs, &std::collections::HashMap::new());
        assert_eq!(deny, vec!["shell:curl *".to_string()]);
    }

    #[test]
    fn plain_reject_once_contributes_nothing() {
        let evs = mint_events(vec![events::permissions_reply(&[
            pb::PermissionsReplyItem {
                id: "1".into(),
                decision: pb::Decision::Deny as i32,
                text: None,
                scope: pb::Scope::Unspecified as i32,
            },
        ])]);
        let deny = effective_deny_session(&evs, &std::collections::HashMap::new());
        assert!(deny.is_empty(), "once-scoped/plain reject must not persist");
    }
}

#[cfg(test)]
mod answered_pause_tests {
    use super::*;
    use crate::proto::events;
    use crate::proto::gait::log::v1 as pb;

    fn mint_events(bodies: Vec<pb::event::Body>) -> Vec<Event> {
        bodies
            .into_iter()
            .map(|body| {
                crate::proto::envelope::mint(
                    body,
                    None,
                    crate::proto::envelope::EventScope::Step {
                        run: 0,
                        turn: 0,
                        step: 0,
                    },
                )
            })
            .collect()
    }

    fn ask_item(id: &str, tool: &str) -> pb::PermissionItem {
        pb::PermissionItem {
            id: id.into(),
            cmd: format!("{} requires permission", tool),
            reason: String::new(),
            patterns: vec![format!("{}:*", tool)],
            tool_name: tool.into(),
            tool_args: events::to_struct(&serde_json::json!({"path": "/foo"})),
            preview: None,
        }
    }

    fn reply_item(id: &str, decision: pb::Decision) -> pb::PermissionsReplyItem {
        pb::PermissionsReplyItem {
            id: id.into(),
            decision: decision as i32,
            text: None,
            scope: pb::Scope::Unspecified as i32,
        }
    }

    fn answered(evs: &[Event]) -> Answered {
        answered_pause(evs, &std::collections::HashMap::new())
    }

    fn base_log() -> Vec<pb::event::Body> {
        vec![
            events::permissions(&[ask_item("tc1", "edit"), ask_item("tc2", "write")]),
            events::permissions_reply(&[
                reply_item("tc1", pb::Decision::Allow),
                reply_item("tc2", pb::Decision::Deny),
            ]),
        ]
    }

    #[test]
    fn answered_pause_survives_turn_start_and_user_text() {
        let mut bodies = base_log();
        bodies.push(events::turn_start(pb::TurnStart::default()));
        bodies.push(events::user_text("please go on".into()));
        let evs = mint_events(bodies);
        let a = answered(&evs);
        assert_eq!(
            a.approved,
            vec![(
                "tc1".to_string(),
                "edit".to_string(),
                events::to_struct(&serde_json::json!({"path": "/foo"})),
            )]
        );
        assert_eq!(
            a.rejected,
            vec![(
                "tc2".to_string(),
                "write".to_string(),
                events::to_struct(&serde_json::json!({"path": "/foo"})),
            )]
        );
        assert!(!a.verifier);
    }

    #[test]
    fn answered_pause_skips_calls_already_run() {
        let mut bodies = base_log();
        bodies.push(events::tool_call(
            "tc1".into(),
            "edit".into(),
            &serde_json::json!({"path": "/foo"}),
        ));
        let evs = mint_events(bodies);
        let a = answered(&evs);
        assert!(a.approved.is_empty(), "tc1 already ran");
        assert_eq!(a.rejected.len(), 1);
        assert_eq!(a.rejected[0].0, "tc2");
    }

    #[test]
    fn answered_pause_is_empty_after_the_run_ends() {
        for end in [
            events::run_complete(pb::RunComplete::default()) as pb::event::Body,
            events::run_cancelled(pb::RunCancelled::default()),
            events::run_failed(pb::RunFailed::default()),
        ] {
            let mut bodies = base_log();
            bodies.push(end);
            let evs = mint_events(bodies);
            assert_eq!(answered(&evs), Answered::default());
        }
    }

    #[test]
    fn answered_pause_rejects_a_call_with_one_refused_item() {
        // Two items for the same id: one Allow, one Deny → the call is rejected.
        let mut bodies = base_log();
        bodies[1] = events::permissions_reply(&[
            reply_item("tc1", pb::Decision::Allow),
            reply_item("tc1", pb::Decision::Deny),
        ]);
        let evs = mint_events(bodies);
        let a = answered(&evs);
        assert!(a.approved.is_empty());
        assert_eq!(a.rejected.len(), 1);
        assert_eq!(a.rejected[0].0, "tc1");
    }

    #[test]
    fn answered_pause_marks_the_verifier_until_it_ran() {
        // A verified_goal ask, allowed, no verifier run yet.
        let bodies = vec![
            events::permissions(&[ask_item("verified_goal", "shell")]),
            events::permissions_reply(&[reply_item("verified_goal", pb::Decision::Allow)]),
        ];
        let evs = mint_events(bodies);
        let a = answered(&evs);
        assert!(a.verifier);
        assert!(
            a.approved.is_empty(),
            "verified_goal never goes in the lists"
        );
        assert!(a.rejected.is_empty());

        // A pending verified_goal event after the reply does not clear it.
        let bodies = vec![
            events::permissions(&[ask_item("verified_goal", "shell")]),
            events::permissions_reply(&[reply_item("verified_goal", pb::Decision::Allow)]),
            events::verified_goal(
                "a1",
                "pending",
                "make test",
                None,
                "",
                serde_json::json!({}),
            ),
        ];
        let evs = mint_events(bodies);
        assert!(answered(&evs).verifier);

        // A passed verified_goal event clears it.
        let bodies = vec![
            events::permissions(&[ask_item("verified_goal", "shell")]),
            events::permissions_reply(&[reply_item("verified_goal", pb::Decision::Allow)]),
            events::verified_goal(
                "a1",
                "passed",
                "make test",
                Some(0),
                "",
                serde_json::json!({}),
            ),
        ];
        let evs = mint_events(bodies);
        assert!(!answered(&evs).verifier);
    }
}

#[cfg(test)]
mod overlay_tests {
    use super::*;

    #[test]
    fn overlay_only_monotonically_denies() {
        let ea = vec!["read:*".to_string()];
        let deny = vec![];
        let mode = vec!["write".into()];
        let (ea2, deny2) = overlay_mode_permissions(ea, deny, None, Some(&mode));
        assert_eq!(ea2, vec!["read:*".to_string()]);
        assert_eq!(deny2, vec!["write".to_string()]); // mode deny lands in the monotonic deny set
                                                      // None overlay is identity:
        let (ea3, deny3) = overlay_mode_permissions(vec!["x".into()], vec!["y".into()], None, None);
        assert_eq!((ea3, deny3), (vec!["x".to_string()], vec!["y".to_string()]));
    }

    #[test]
    fn overlay_unions_mode_allow_into_effective_allow() {
        let ea = vec!["read:*".to_string()];
        let deny = vec![];
        let mode_allow = vec!["shell:cargo *".to_string()];
        let mode_deny = vec!["write".to_string()];
        let (ea2, deny2) = overlay_mode_permissions(ea, deny, Some(&mode_allow), Some(&mode_deny));
        assert_eq!(ea2, vec!["read:*".to_string(), "shell:cargo *".to_string()]);
        assert_eq!(deny2, vec!["write".to_string()]);
    }

    #[test]
    fn merge_deny_unions_and_dedups() {
        let d = super::super::merge_deny(
            &["shell:rm *".into(), "shell:curl *".into()],
            &["shell:curl *".into(), "edit:secrets/*".into()],
        );
        // config denies survive; agent denies are added; no duplicates
        assert_eq!(d, vec!["shell:rm *", "shell:curl *", "edit:secrets/*"]);
    }
}

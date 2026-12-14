//! Pure translation between gait proto events and ACP schema types, plus the
//! TurnSink/TurnSource port impls that drive one ACP-initiated turn.
//! See docs/plans/2026-07-10-acp-adapter-phase2-design.md.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use agent_client_protocol::schema::v1::{
    ContentBlock, ContentChunk, CurrentModeUpdate, MessageId, PermissionOption, PermissionOptionId,
    PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    SelectedPermissionOutcome, SessionId, SessionNotification, SessionUpdate, StopReason,
    TextContent, ToolCall as AcpToolCall, ToolCallId, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields,
};
use agent_client_protocol::{Client, ConnectionTo};
use gait_core::embed::{Diag, TurnSink, TurnSource, TurnStart, user_turn_events};
use gait_core::git::Repos;
use gait_core::proto::gait::log::v1::{
    Decision, Event, PermissionItem, RunResult, StreamItem, event, payload, stream_item,
};
use gait_core::session::log::{SessionState, session_state};
use gait_ops::permission::{GrantScope, ItemChoice};

/// Wrap ACP text into an `AgentMessageChunk` / `AgentThoughtChunk` body.
///
/// Each call is its own complete message (gait only streams settled events
/// over ACP today, never live deltas — see `AcpTurnSink::item`), so a fresh
/// UUID per call is correct, not a shortcut: `ContentChunk::message_id` must
/// be set for the v1->v2 conversion `acp-agui-adapter` depends on to succeed
/// (`IntoV2 for v1::ContentChunk` errors on `message_id: None`).
fn text_chunk(text: impl Into<String>) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
        .message_id(MessageId::from(uuid::Uuid::new_v4().to_string()))
}

/// Translate a client-renderable payload to an ACP `session/update`.
///
/// Shared by live settled-event delivery and durable-history replay. Returns
/// `None` for control/session metadata and errors surfaced through requests.
pub fn kind_to_session_update(kind: &payload::Kind) -> Option<SessionUpdate> {
    match kind {
        payload::Kind::UserText(t) => Some(SessionUpdate::UserMessageChunk(text_chunk(
            t.content.clone(),
        ))),
        payload::Kind::IncomingMessage(m) => Some(SessionUpdate::UserMessageChunk(text_chunk(
            m.content.clone(),
        ))),
        payload::Kind::AssistantText(t) => Some(SessionUpdate::AgentMessageChunk(text_chunk(
            t.content.clone(),
        ))),
        payload::Kind::ThinkingBlock(t) => Some(SessionUpdate::AgentThoughtChunk(text_chunk(
            t.content.clone(),
        ))),
        payload::Kind::ToolCall(tc) => {
            // proto field is `call_id` (not `id`); `input` is an Option<Struct>,
            // so convert with to_value, not from_str.
            let mut call = AcpToolCall::new(ToolCallId::new(tc.call_id.clone()), tc.name.clone());
            call.raw_input = tc.input.as_ref().and_then(|s| serde_json::to_value(s).ok());
            Some(SessionUpdate::ToolCall(call))
        }
        payload::Kind::ToolResult(tr) => {
            let ok = tr.process.as_ref().is_none_or(|pr| pr.exit_code == 0);
            // status lives on ToolCallUpdateFields, and ToolCallUpdate::new takes
            // (id, fields) — two args.
            let fields = ToolCallUpdateFields::new().status(if ok {
                ToolCallStatus::Completed
            } else {
                ToolCallStatus::Failed
            });
            let upd = ToolCallUpdate::new(ToolCallId::new(tr.call_id.clone()), fields);
            Some(SessionUpdate::ToolCallUpdate(upd))
        }
        payload::Kind::Mode(m) => Some(SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new(
            m.name.clone(),
        ))),
        _ => None,
    }
}

/// Translate one *settled* gait event to an ACP `session/update`. Live text
/// deltas (`StreamItem::Delta`) are handled in the sink, not here.
pub fn event_to_session_update(ev: &Event) -> Option<SessionUpdate> {
    let Some(event::Body::Payload(p)) = &ev.body else {
        return None;
    };
    kind_to_session_update(p.kind.as_ref()?)
}

/// Render the mutation-applied durable history in source order.
///
/// `apply_cascade` is load-bearing: a redaction of either side of a tool
/// call/result pair hides its partner as well, matching the core transcript
/// fold. Replay intentionally does not run a brain or mutate the log.
pub fn replay_updates(events: &[Event]) -> Vec<SessionUpdate> {
    let mut mutations = gait_state::session::retrace::active_mutations(events);
    gait_state::session::retrace::apply_cascade(&mut mutations, events);
    gait_state::session::retrace::effective_kinds(events, &mutations)
        .filter_map(|(_, kind)| kind_to_session_update(kind))
        .collect()
}

/// Extract the prompt text from ACP content blocks (Phase 2 handles `Text`
/// blocks; image/audio/resource blocks are a marked seam for a later phase).
pub fn content_blocks_to_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

/// Map a finished turn to an ACP `StopReason`. `Err(msg)` means the prompt must
/// be resolved as a JSON-RPC error (an internal failure is not a `Refusal`, and
/// an interaction-required result is unsupported until Phase 3).
/// Emit one `PromptAccepted` event for a prompt that is now in the log.
pub(crate) fn emit_prompt_accepted(
    source_record_id: String,
    session_id: String,
    message_ids: Vec<String>,
    source: gait_events::gait::events::v1::PromptSource,
    author: Option<gait_events::Principal>,
) {
    concord_telemetry::event!(gait_events::gait::events::v1::PromptAccepted {
        source_record_id,
        gait_session_id: session_id,
        message_count: message_ids.len() as u32,
        message_ids,
        source: source as i32,
        author,
    });
}

/// The `on_durable` hook of a direct (unattested) prompt. Each prompt gets its
/// own record id: a session id would repeat on every prompt of the session and
/// defeat per-record dedup.
pub(crate) fn direct_on_durable(session_id: String) -> gait_core::port::input::OnDurable {
    let record_id = uuid::Uuid::new_v4().to_string();
    Box::new(move || {
        emit_prompt_accepted(
            record_id.clone(),
            session_id,
            vec![record_id],
            gait_events::gait::events::v1::PromptSource::Direct,
            None,
        );
        Ok(())
    })
}

fn internal(message: impl Into<String>) -> anyhow::Error {
    coded_error::into_anyhow(crate::error::PromptError::Internal(message.into()))
}

pub fn turn_result_to_stop_reason(r: &RunResult) -> Result<StopReason, anyhow::Error> {
    use gait_core::proto::gait::log::v1::turn_result::Outcome;
    match r.turns.last().and_then(|turn| turn.outcome.as_ref()) {
        Some(Outcome::Done(_)) => Ok(StopReason::EndTurn),
        Some(Outcome::Cancelled(_)) => Ok(StopReason::Cancelled),
        Some(Outcome::Failed(failed)) if failed.reason == "max_steps" => {
            Ok(StopReason::MaxTurnRequests)
        }
        Some(Outcome::Failed(failed)) => Err(match failed.error_code.as_deref() {
            Some(code) => coded_error::from_remote(
                Some(code),
                failed
                    .error_class
                    .as_deref()
                    .and_then(|class| class.parse().ok()),
                failed.message.clone(),
            ),
            None => internal(failed.message.clone()),
        }),
        Some(Outcome::Pause(_)) => {
            // Permissions/Clarify/Inform/SandboxUnlock all resume via
            // AcpTurnSource::next() before a run ever finalizes into this arm for
            // the single-pending-item case. This arm is now reached only for:
            // multi-item Clarify/Inform batches (unsupported — see
            // pending_interaction's caller in next()), or any pause next()
            // couldn't resolve (transport error, protocol violation, cancellation
            // after the fact).
            Err(internal(
                "turn ended awaiting interaction, which is unsupported here",
            ))
        }
        None => Err(internal("run produced no final turn outcome")),
    }
}

/// Build the singular `tool_call` field an ACP `session/request_permission`
/// carries. Title is the item's display command; id is the gait tool_call_id.
pub fn tool_call_update(item: &PermissionItem) -> ToolCallUpdate {
    ToolCallUpdate::new(
        ToolCallId::new(item.id.clone()),
        ToolCallUpdateFields::new().title(item.cmd.clone()),
    )
}

/// Bridge one tool call's segments to a flat ACP option list plus an in-scope
/// decode map (design §4.2/§4.3). `segs` all share one `tool_call_id`.
///
/// Options (per design):
///   - Allow once      -> each seg { Allow, Once, patterns[0] }        (kind AllowOnce)
///   - Allow session   -> each seg { Allow, Session, patterns.last() } (kind AllowAlways)
///   - Reject          -> each seg { Deny }                            (kind RejectOnce)
///   - Reject session  -> each seg { Deny, Session, patterns.last() }  (kind RejectAlways)
///   - (single-segment only) one Allow-session per *middle* rung        (kind AllowAlways)
///
/// "Reject session" mirrors "Allow session" on the deny side: the client
/// picks it to mean "no, and stop asking me about this exact command" —
/// see AllowState::deny_session's doc comment for the mechanism. Plain
/// "Reject" keeps today's behavior (asked again on the next identical
/// attempt), matching "Allow once" on the allow side.
///
/// The `option_id` is an opaque ordinal; the map records exactly which
/// `ItemChoice`s selecting it yields. No semantics are encoded in the string.
pub fn build_permission_options(
    segs: &[PermissionItem],
) -> (
    Vec<PermissionOption>,
    HashMap<PermissionOptionId, Vec<ItemChoice>>,
) {
    let mut options = Vec::new();
    let mut map: HashMap<PermissionOptionId, Vec<ItemChoice>> = HashMap::new();
    let mut next = 0u32;

    let mut push = |options: &mut Vec<PermissionOption>,
                    map: &mut HashMap<PermissionOptionId, Vec<ItemChoice>>,
                    name: String,
                    kind: PermissionOptionKind,
                    choices: Vec<ItemChoice>| {
        let id = PermissionOptionId::new(next.to_string());
        next += 1;
        options.push(PermissionOption::new(id.clone(), name, kind));
        map.insert(id, choices);
    };

    let allow = |id: &str, scope: GrantScope, pat: &str| ItemChoice {
        id: id.to_string(),
        decision: Decision::Allow,
        scope,
        pattern: Some(pat.to_string()),
    };
    let deny = |id: &str| ItemChoice {
        id: id.to_string(),
        decision: Decision::Deny,
        scope: GrantScope::Once, // ignored for Deny — plain "reject once"
        pattern: None,
    };
    let deny_session = |id: &str, pat: &str| ItemChoice {
        id: id.to_string(),
        decision: Decision::Deny,
        scope: GrantScope::Session,
        pattern: Some(pat.to_string()),
    };

    // A segment always has at least one rung; guard defensively.
    let narrow = |s: &PermissionItem| s.patterns.first().cloned().unwrap_or_else(|| s.cmd.clone());
    let broad = |s: &PermissionItem| s.patterns.last().cloned().unwrap_or_else(|| s.cmd.clone());

    // Canonical: allow once (narrowest per seg).
    push(
        &mut options,
        &mut map,
        "Allow once".to_string(),
        PermissionOptionKind::AllowOnce,
        segs.iter()
            .map(|s| allow(&s.id, GrantScope::Once, &narrow(s)))
            .collect(),
    );
    // Canonical: allow this session (broadest per seg).
    push(
        &mut options,
        &mut map,
        "Allow this session".to_string(),
        PermissionOptionKind::AllowAlways,
        segs.iter()
            .map(|s| allow(&s.id, GrantScope::Session, &broad(s)))
            .collect(),
    );
    // Canonical: reject.
    push(
        &mut options,
        &mut map,
        "Reject".to_string(),
        PermissionOptionKind::RejectOnce,
        segs.iter().map(|s| deny(&s.id)).collect(),
    );
    // Canonical: reject this session (broadest per seg) — the deny-side
    // mirror of "Allow this session" below.
    push(
        &mut options,
        &mut map,
        "Reject this session".to_string(),
        PermissionOptionKind::RejectAlways,
        segs.iter()
            .map(|s| deny_session(&s.id, &broad(s)))
            .collect(),
    );

    // Session-granular: single-segment only (per-rung is ambiguous for compounds).
    if let [seg] = segs {
        let n = seg.patterns.len();
        // Middle rungs: indices 1..n-1 (narrowest is the Once option, broadest the
        // Session option already offered above).
        for rung in seg.patterns.iter().take(n.saturating_sub(1)).skip(1) {
            push(
                &mut options,
                &mut map,
                format!("Allow `{rung}` this session"),
                PermissionOptionKind::AllowAlways,
                vec![allow(&seg.id, GrantScope::Session, rung)],
            );
        }
    }

    (options, map)
}

/// Bridge a sandbox-unlock pause to a flat ACP option list plus a decode map
/// from option id to `(GrantScope, Option<UnlockChoice>)` — the unlock
/// mirror of `build_permission_options`. Opaque ordinal option ids; labels
/// come from each item's own resources. A single-item pause offers one
/// option per listed resource (the item's exact resource first, then each
/// wider rung: "Allow <resource> once" / "Allow <resource> this session");
/// a multi-item pause offers exact only ("Allow once" / "Allow this
/// session"). No deny-side options: `unlock()` is allow-only, and a
/// cancelled dialog leaves the log awaiting-unlock for `/unlock` later.
pub fn build_unlock_options(
    items: &[gait_core::proto::gait::log::v1::SandboxUnlockItem],
) -> (
    Vec<PermissionOption>,
    HashMap<PermissionOptionId, (GrantScope, Option<gait_ops::permission::UnlockChoice>)>,
) {
    let mut options = Vec::new();
    let mut map: HashMap<
        PermissionOptionId,
        (GrantScope, Option<gait_ops::permission::UnlockChoice>),
    > = HashMap::new();
    let mut next = 0u32;
    let mut push = |options: &mut Vec<PermissionOption>,
                    map: &mut HashMap<
        PermissionOptionId,
        (GrantScope, Option<gait_ops::permission::UnlockChoice>),
    >,
                    label: String,
                    kind: PermissionOptionKind,
                    scope: GrantScope,
                    choice: Option<gait_ops::permission::UnlockChoice>| {
        let id = PermissionOptionId::new(next.to_string());
        next += 1;
        options.push(PermissionOption::new(id.clone(), label.as_str(), kind));
        map.insert(id, (scope, choice));
    };

    if let [item] = items {
        // Broad → specific list: index 0 is the widest rung, the last the
        // item's exact resource. Present exact first, then each wider rung.
        let resources = gait_ops::permission::item_resources(item);
        for res in resources.iter().rev() {
            for (scope, kind, tag) in [
                (GrantScope::Once, PermissionOptionKind::AllowOnce, "once"),
                (
                    GrantScope::Session,
                    PermissionOptionKind::AllowAlways,
                    "this session",
                ),
            ] {
                push(
                    &mut options,
                    &mut map,
                    format!("Allow {res} {tag}"),
                    kind,
                    scope,
                    Some(gait_ops::permission::UnlockChoice {
                        id: item.id.clone(),
                        resource: res.clone(),
                    }),
                );
            }
        }
    } else {
        // Multi-item pause: the door enforces exact-only, so no wider options
        // are offered (None choice = each item's own resource). The labels
        // name each item's own resource.
        let exact: Vec<&str> = items.iter().map(|i| i.resource.as_str()).collect();
        let exact = exact.join(", ");
        push(
            &mut options,
            &mut map,
            format!("Allow {exact} once"),
            PermissionOptionKind::AllowOnce,
            GrantScope::Once,
            None,
        );
        push(
            &mut options,
            &mut map,
            format!("Allow {exact} this session"),
            PermissionOptionKind::AllowAlways,
            GrantScope::Session,
            None,
        );
    }

    (options, map)
}

/// Drives one ACP-initiated turn, including the Phase-3 permission loop.
pub struct AcpTurnSource {
    first: Option<TurnStart>,
    cx: ConnectionTo<Client>,
    session_id: SessionId,
    sid: String,
    gait_dir: PathBuf,
    /// Shared per-turn cancel signal (a clone of the SessionEntry token). Tripped
    /// by the cancel handler and, on the compliant Cancelled outcome, by us.
    cancel: tokio_util::sync::CancellationToken,
    /// Where cancels this source initiates (a declined question, a cancelled
    /// permission) record who and why. First cause wins.
    cause: crate::notice_meta::CauseSlot,
    /// Set by the sink when the preceding turn produced a result.
    result_gate: Option<Arc<AtomicBool>>,
}

impl AcpTurnSource {
    fn note_cause(&self, meta: Option<&serde_json::Map<String, serde_json::Value>>) {
        crate::notice_meta::record_cause(&self.cause, crate::notice_meta::cancel_cause(meta));
    }

    fn cancel_with(&self, meta: Option<&serde_json::Map<String, serde_json::Value>>) {
        self.note_cause(meta);
        self.cancel.cancel();
    }

    /// Share the session's per-turn cancel-cause slot with this source.
    pub fn with_cause_slot(mut self, slot: crate::notice_meta::CauseSlot) -> Self {
        self.cause = slot;
        self
    }

    /// Require a completed turn before inspecting pending interactions.
    pub fn with_result_gate(mut self, gate: Arc<AtomicBool>) -> Self {
        self.result_gate = Some(gate);
        self
    }

    /// Mark input durable before running its existing durability hook.
    pub fn with_durable_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        if let Some(TurnStart::Input { on_durable, .. }) = self.first.as_mut() {
            let previous = on_durable.take();
            *on_durable = Some(Box::new(move || {
                flag.store(true, Ordering::SeqCst);
                match previous {
                    Some(hook) => hook(),
                    None => Ok(()),
                }
            }));
        }
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        text: String,
        repos: Repos,
        codebase: PathBuf,
        cx: ConnectionTo<Client>,
        session_id: SessionId,
        gait_dir: PathBuf,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Self {
        Self::new_with_claim(
            text,
            repos,
            codebase,
            cx,
            session_id,
            gait_dir,
            cancel,
            gait_core::port::input::ProvenanceClaim::Absent,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_claim(
        text: String,
        repos: Repos,
        codebase: PathBuf,
        cx: ConnectionTo<Client>,
        session_id: SessionId,
        gait_dir: PathBuf,
        cancel: tokio_util::sync::CancellationToken,
        claim: gait_core::port::input::ProvenanceClaim,
    ) -> Self {
        let sid = session_id.0.to_string();
        // `provenance` (when present) belongs to the message body only --
        // user_turn_events()'s second body (context_status) is spine-derived
        // metadata, not attributable content, so it never carries provenance.
        let incoming = !matches!(&claim, gait_core::port::input::ProvenanceClaim::Absent);
        let message_body = if incoming {
            gait_core::proto::events::incoming_message(text.clone())
        } else {
            gait_core::proto::events::user_text(text.clone())
        };
        let mut bodies: Vec<gait_core::port::input::InputEnvelope> =
            user_turn_events(&repos, &codebase, text)
                .into_iter()
                .map(|b| (b, None).into())
                .collect();
        let direct_prompt = matches!(&claim, gait_core::port::input::ProvenanceClaim::Absent);
        if let Some(first) = bodies.first_mut() {
            *first = gait_core::port::input::InputEnvelope::with_claim(message_body, claim);
        }
        let on_durable = if direct_prompt {
            Some(direct_on_durable(sid.clone()))
        } else {
            None
        };
        Self {
            first: Some(TurnStart::Input { bodies, on_durable }),
            cx,
            session_id,
            sid,
            gait_dir,
            cancel,
            cause: Default::default(),
            result_gate: None,
        }
    }

    /// Construct a turn source from an already-verified list of `(body,
    /// provenance)` pairs -- one per attested room message -- instead of a
    /// single free-text `task` plus one optional provenance. Used by the
    /// `PromptRequest` handler's attested-delivery branch, where the caller
    /// (`gait_acp::attestation::verify_prompt`) has already produced the
    /// authoritative bodies and must not re-derive them from `req.prompt`.
    /// `on_durable` confirms the batch's replay sequence once the core has
    /// appended the batch to the log.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_bodies(
        bodies: Vec<(
            gait_core::proto::gait::log::v1::event::Body,
            Option<gait_core::proto::gait::log::v1::Provenance>,
        )>,
        on_durable: gait_core::port::input::OnDurable,
        cx: ConnectionTo<Client>,
        session_id: SessionId,
        gait_dir: PathBuf,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Self {
        let sid = session_id.0.to_string();
        Self {
            first: Some(TurnStart::Input {
                bodies: bodies.into_iter().map(Into::into).collect(),
                on_durable: Some(on_durable),
            }),
            cx,
            session_id,
            sid,
            gait_dir,
            cancel,
            cause: Default::default(),
            result_gate: None,
        }
    }
    /// A turn over the existing log with no new input: the retry of a turn that
    /// failed after its messages were already logged.
    pub fn new_resume(
        cx: ConnectionTo<Client>,
        session_id: SessionId,
        gait_dir: PathBuf,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Self {
        let sid = session_id.0.to_string();
        Self {
            first: Some(TurnStart::Resume),
            cx,
            session_id,
            sid,
            gait_dir,
            cancel,
            cause: Default::default(),
            result_gate: None,
        }
    }
    /// Sends one `elicitation/create` request (a single free-text field) and
    /// decodes the reply. `why_or_context` folds `ClarifyItem.why` /
    /// `InformItem.context` into the message body — elicitation has no
    /// separate rationale field. Returns `None` on decline/cancel/any
    /// non-Accept outcome; the caller is responsible for treating `None`
    /// the same way the existing `Permissions` path treats
    /// `RequestPermissionOutcome::Cancelled` (trip `self.cancel`, abandon the
    /// turn). This method itself does not touch `self.cancel`.
    async fn resume_clarify_or_inform(
        &self,
        content: &str,
        why_or_context: Option<&str>,
    ) -> Option<String> {
        use agent_client_protocol::schema::v1::{
            CreateElicitationRequest, ElicitationAction, ElicitationFormMode, ElicitationMode,
            ElicitationSchema, ElicitationScope, ElicitationSessionScope, StringPropertySchema,
        };
        let message = match why_or_context {
            Some(extra) if !extra.is_empty() => format!("{content}\n\n{extra}"),
            _ => content.to_string(),
        };
        let schema = ElicitationSchema::new().property("answer", StringPropertySchema::new(), true);
        let mode = ElicitationMode::Form(ElicitationFormMode::new(
            ElicitationScope::Session(ElicitationSessionScope::new(self.session_id.clone())),
            schema,
        ));
        let req = CreateElicitationRequest::new(mode, message);
        let span = tracing::info_span!(
            "acp.elicitation",
            acp_session_id = %self.session_id.0,
            error.code = tracing::field::Empty,
                error.class = tracing::field::Empty
        );
        let resp = match client_request(span, self.cx.send_request(req).block_task()).await {
            Ok(resp) => resp,
            Err(e) => {
                answer_transport_failed("elicitation", &e);
                return None;
            }
        };
        note_answer("elicitation", resp.meta.as_ref());
        match resp.action {
            ElicitationAction::Accept(accept) => {
                let content = accept.content?;
                match content.get("answer")? {
                    agent_client_protocol::schema::v1::ElicitationContentValue::String(s) => {
                        Some(s.clone())
                    }
                    _ => None,
                }
            }
            _ => {
                self.note_cause(resp.meta.as_ref());
                None
            }
        }
    }

    /// Sends one `session/request_permission` for the pause. Single-item
    /// pauses offer an option per listed resource (from `item_resources`)
    /// for Once and Session at each rung; multi-item pauses are exact-only.
    /// The dialog text names the resources and the `config_key` of the first
    /// item. Returns the chosen scope and the chosen resource (`None` =
    /// each item's own exact resource).
    async fn resume_sandbox_unlock(
        &self,
        items: &[gait_core::proto::gait::log::v1::SandboxUnlockItem],
    ) -> Option<(
        gait_ops::permission::GrantScope,
        Option<gait_ops::permission::UnlockChoice>,
    )> {
        use agent_client_protocol::schema::v1::{
            RequestPermissionOutcome, RequestPermissionRequest, SelectedPermissionOutcome,
        };
        let (options, map) = build_unlock_options(items);
        let resources: Vec<&str> = items.iter().map(|i| i.resource.as_str()).collect();
        let title = match items {
            [] => "Sandbox unlock requested".to_string(),
            [item] => match item.config_key.as_deref() {
                Some(key) => format!("Sandbox unlock requested: {} (not in {key})", item.resource),
                None => format!("Sandbox unlock requested: {}", item.resource),
            },
            _ => format!("Sandbox unlock requested: {}", resources.join(", ")),
        };
        let tool_call = ToolCallUpdate::new(
            ToolCallId::new("sandbox-unlock"),
            ToolCallUpdateFields::new().title(title),
        );
        let req = RequestPermissionRequest::new(self.session_id.clone(), tool_call, options);
        let span = tracing::info_span!(
            "acp.sandbox_unlock",
            acp_session_id = %self.session_id.0,
            error.code = tracing::field::Empty,
                error.class = tracing::field::Empty
        );
        let resp = match client_request(span, self.cx.send_request(req).block_task()).await {
            Ok(resp) => resp,
            Err(e) => {
                answer_transport_failed("unlock", &e);
                return None;
            }
        };
        note_answer("permission", resp.meta.as_ref());
        match resp.outcome {
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome { option_id, .. }) => {
                map.get(&option_id).cloned()
            }
            _ => {
                self.note_cause(resp.meta.as_ref());
                None
            }
        }
    }
}

/// A transport failure while waiting for the client's answer: the turn is
/// abandoned, and the failure is recorded with its code.
/// Runs a blocking op (one that may take the session lock, which retries a
/// busy lock with a blocking sleep) on the blocking pool instead of a runtime
/// thread, and awaits its result.
async fn in_blocking<T, F>(f: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(result) => result,
        Err(e) => Err(anyhow::Error::from(e)),
    }
}

/// Awaits an outbound request to the client under `span` (a child of the
/// running `acp.prompt`), recording the transport failure's code on it.
async fn client_request<T>(
    span: tracing::Span,
    request: impl std::future::Future<Output = Result<T, agent_client_protocol::Error>>,
) -> Result<T, agent_client_protocol::Error> {
    let result = tracing::Instrument::instrument(request, span.clone()).await;
    if result.is_err() {
        use coded_error::CodedError;
        let failure = crate::error::PromptError::AnswerTransportFailed(String::new());
        span.record("error.code", failure.code());
        span.record("error.class", failure.class().as_str());
    }
    if result.is_err() {
        park_if_held().await;
    }
    result
}

/// Never returns while the host is exiting (the refresh gate holds): the turn
/// behind the caller is held, so nothing it was doing is reported and it is
/// retried.
pub(crate) async fn park_if_held() {
    if gait_auth::refresh_gate::RefreshGate::process().is_holding() {
        std::future::pending::<()>().await;
    }
}

fn answer_transport_failed(kind: &str, error: &agent_client_protocol::Error) {
    concord_telemetry::error_anyhow!(
        &coded_error::into_anyhow(crate::error::PromptError::AnswerTransportFailed(format!(
            "{kind}: {error}"
        ))),
        source = "acp.answer"
    );
}

/// Opens and closes the span for a received answer, linked to its carrier.
fn note_answer(kind: &'static str, meta: Option<&serde_json::Map<String, serde_json::Value>>) {
    drop(crate::trace_meta::answer_span(kind, meta));
}

/// A durable pause a session is currently awaiting a reply for, read
/// straight off the log — generalizes the old `pending_permissions` to
/// cover all four of gait's `PauseReason` peers, not just `Permissions`.
#[derive(Debug)]
enum PendingInteraction {
    Permission(Vec<PermissionItem>),
    Clarify(Vec<gait_core::proto::gait::log::v1::ClarifyItem>),
    Inform(Vec<gait_core::proto::gait::log::v1::InformItem>),
    SandboxUnlock(Vec<gait_core::proto::gait::log::v1::SandboxUnlockItem>),
}

/// A paused turn can leave terminal bookkeeping after its interaction event.
/// The pause view decides what is open (a run ending hides an unanswered
/// request, as `session_state` always did), so bookkeeping does not wrongly
/// hide an unanswered request from the next ACP source round. Generalizes the
/// old `pending_permissions` to all four pause reasons.
fn pending_interaction(path: &std::path::Path) -> Option<PendingInteraction> {
    match session_state(path) {
        Ok(SessionState::AwaitingPermission { items }) => {
            Some(PendingInteraction::Permission(items))
        }
        Ok(SessionState::AwaitingClarify { items }) => Some(PendingInteraction::Clarify(items)),
        Ok(SessionState::AwaitingInform { items }) => Some(PendingInteraction::Inform(items)),
        Ok(SessionState::AwaitingSandboxUnlock { items }) => {
            Some(PendingInteraction::SandboxUnlock(items))
        }
        _ => None,
    }
}

#[async_trait::async_trait(?Send)]
impl TurnSource for AcpTurnSource {
    async fn next(&mut self) -> Option<TurnStart> {
        // First call: feed the user input.
        if let Some(start) = self.first.take() {
            return Some(start);
        }

        if let Some(gate) = &self.result_gate
            && !gate.swap(false, Ordering::SeqCst)
        {
            return None;
        }

        // Post-turn: is the turn waiting for an interaction?
        let log_path = gait_core::session::live::log_path(&self.gait_dir, &self.sid);
        // The relay returns after the brain's terminal frame, while the
        // append-only log writer can flush the preceding permission event a
        // few scheduler ticks later. Do not interpret that tiny publication
        // window as an exhausted source: doing so finalizes the pause before
        // ACP has had a chance to answer it. Once the log is quiescent this is
        // a short, bounded wait and the normal no-permission path is unchanged.
        let mut interaction: Option<PendingInteraction> = None;
        for _ in 0..20 {
            interaction = pending_interaction(&log_path);
            if interaction.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        match interaction? {
            PendingInteraction::Permission(items) => {
                // Ask round: one request per distinct tool_call_id; accumulate choices.
                let mut choices: Vec<ItemChoice> = Vec::new();
                // Preserve first-seen order of ids (grouping is by shared tool_call_id).
                let mut seen: Vec<String> = Vec::new();
                for it in &items {
                    if !seen.iter().any(|s| s == &it.id) {
                        seen.push(it.id.clone());
                    }
                }
                for id in &seen {
                    let segs: Vec<_> = items.iter().filter(|it| &it.id == id).cloned().collect();
                    let (options, map) = build_permission_options(&segs);
                    let tool_call = tool_call_update(&segs[0]);
                    let req =
                        RequestPermissionRequest::new(self.session_id.clone(), tool_call, options);
                    let resp = tokio::select! {
                            biased;
                            // Our own session/cancel tripped the token: abandon. The completion
                            // path sees was_cancelled() and resolves StopReason::Cancelled.
                            _ = self.cancel.cancelled() => return None,
                            r = client_request(
                                tracing::info_span!(
                                    "acp.request_permission",
                                    acp_session_id = %self.session_id.0,
                                    error.code = tracing::field::Empty,
                    error.class = tracing::field::Empty
                                ),
                                self.cx.send_request(req).block_task(),
                            ) => match r {
                                Ok(r) => r,
                                // Transport/connection error: abandon the turn (drain reaps it).
                                Err(e) => {
                                    answer_transport_failed("permission", &e);
                                    return None;
                                }
                            },
                        };
                    note_answer("permission", resp.meta.as_ref());
                    match resp.outcome {
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome {
                            option_id,
                            ..
                        }) => match map.get(&option_id) {
                            Some(cs) => choices.extend(cs.iter().cloned()),
                            // Client echoed an option we never offered -> protocol violation.
                            // Bail; the run loop finalizes and the prompt resolves as an error
                            // (no reply written). NOT a cancellation — leave the token alone.
                            None => return None,
                        },
                        // The client cancelled while we awaited: trip the shared token so the
                        // completion path reports StopReason::Cancelled, then finalize (no reply).
                        RequestPermissionOutcome::Cancelled => {
                            self.cancel_with(resp.meta.as_ref());
                            return None;
                        }
                        // Future-proof: any new outcome is treated like cancelled.
                        _ => {
                            self.cancel_with(resp.meta.as_ref());
                            return None;
                        }
                    }
                }

                // Write the reply (a log append — never a turn) and resume. Completeness is
                // guaranteed by construction (choices cover every pending id). A reply error
                // is an internal bug; abandon rather than half-answer.
                // The brain may append terminal bookkeeping immediately after the
                // permission event. Use the request snapshot we just presented rather
                // than re-deriving state from that now-advanced tail.
                if self.cancel.is_cancelled() {
                    return None;
                }
                let session_dir = gait_state::session::live::worktree_dir(&self.gait_dir, &self.sid);
                let answered =
                    match gait_state::session::SessionLock::assume_held(&session_dir) {
                        Ok(lock) => gait_ops::permission::reply_for_items_locked_by_caller(
                            &self.gait_dir,
                            &self.sid,
                            &lock,
                            items,
                            choices,
                        ),
                        // No live turn of this process holds the lock: the
                        // locking door may sleep on a busy lock, so it runs
                        // off the runtime thread.
                        Err(_) => {
                            let gait_dir = self.gait_dir.clone();
                            let sid = self.sid.clone();
                            in_blocking(move || {
                                gait_ops::permission::reply_for_items(
                                    &gait_dir, &sid, items, choices,
                                )
                            })
                            .await
                        }
                    };
                match answered {
                    Ok(_) => Some(TurnStart::Resume),
                    Err(_) => None,
                }
            }
            PendingInteraction::Clarify(items) => {
                if items.len() != 1 {
                    return None;
                }
                let item = &items[0];
                let answer = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return None,
                    a = self.resume_clarify_or_inform(&item.content, Some(&item.why)) => a,
                };
                let Some(answer) = answer else {
                    self.cancel.cancel();
                    return None;
                };
                // A parked turn holds the session lock in this process, so
                // route via `reply_auto` to the lock-proofed body instead of
                // the locking door (which would self-conflict).
                let gait_dir = self.gait_dir.clone();
                let sid = self.sid.clone();
                match in_blocking(move || gait_ops::interaction::reply_auto(&gait_dir, &sid, answer))
                    .await
                {
                    Ok(_) => Some(TurnStart::Resume),
                    Err(_) => None,
                }
            }
            PendingInteraction::Inform(items) => {
                if items.len() != 1 {
                    return None;
                }
                let item = &items[0];
                let answer = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return None,
                    a = self.resume_clarify_or_inform(&item.content, item.context.as_deref()) => a,
                };
                let Some(answer) = answer else {
                    self.cancel.cancel();
                    return None;
                };
                // Same parked-turn lock as the clarify arm above.
                let gait_dir = self.gait_dir.clone();
                let sid = self.sid.clone();
                match in_blocking(move || gait_ops::interaction::reply_auto(&gait_dir, &sid, answer))
                    .await
                {
                    Ok(_) => Some(TurnStart::Resume),
                    Err(_) => None,
                }
            }
            PendingInteraction::SandboxUnlock(items) => {
                let choice = tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return None,
                    s = self.resume_sandbox_unlock(&items) => s,
                };
                let Some((scope, unlock_choice)) = choice else {
                    self.cancel.cancel();
                    return None;
                };
                // A multi-item pause decodes to a `None` choice (exact
                // only); a single item decodes to the chosen listed resource.
                let choices = unlock_choice.map(|c| vec![c]).unwrap_or_default();
                // Same parked-turn lock: route via `unlock_auto`.
                let params = gait_ops::permission::UnlockParams {
                    gait_dir: self.gait_dir.clone(),
                    session_id: self.sid.clone(),
                    scope,
                    agent: None,
                    choices,
                };
                match in_blocking(move || gait_ops::permission::unlock_auto(params)).await {
                    Ok(_) => Some(TurnStart::Resume),
                    Err(_) => None,
                }
            }
        }
    }
}

/// Streams settled turn events out as ACP `session/update` notifications and
/// captures the final `TurnResult`. `cx.send_notification` is synchronous, so
/// `item()` sends inline — no bridge task, and FIFO ordering is preserved.
pub struct AcpTurnSink {
    cx: ConnectionTo<Client>,
    session_id: SessionId,
    result: Option<RunResult>,
    cause: crate::notice_meta::CauseSlot,
    result_gate: Arc<AtomicBool>,
}

impl AcpTurnSink {
    pub fn new(cx: ConnectionTo<Client>, session_id: SessionId) -> Self {
        Self {
            cx,
            session_id,
            result: None,
            cause: Default::default(),
            result_gate: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn with_cause_slot(mut self, slot: crate::notice_meta::CauseSlot) -> Self {
        self.cause = slot;
        self
    }
    pub fn result_gate(&self) -> Arc<AtomicBool> {
        self.result_gate.clone()
    }
    pub fn take_result(&mut self) -> Option<RunResult> {
        self.result.take()
    }
}

impl TurnSink for AcpTurnSink {
    fn item(&mut self, item: &StreamItem) {
        // Live text deltas are a no-op stub this phase (the settled AssistantText
        // event carries the full text — see design §6).
        let Some(stream_item::Item::Event(ev)) = &item.item else {
            return;
        };
        if let Some(update) = event_to_session_update(ev) {
            let _ = self
                .cx
                .send_notification(SessionNotification::new(self.session_id.clone(), update));
        }
    }
    fn result(&mut self, r: &RunResult) {
        self.result = Some(r.clone());
        self.result_gate.store(true, Ordering::SeqCst);
    }
    fn session_id(&mut self, _id: &str) {}
    fn diagnostic(&mut self, _level: Diag, _msg: &str) {}
    fn cancel_cause(&mut self) -> Option<gait_core::proto::events::CancelCause> {
        self.cause.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn direct_prompts_in_one_session_get_distinct_record_ids() {
        let cap = concord_telemetry::testing::capture_exclusive();
        let session = format!("direct-session-{}", std::process::id());
        direct_on_durable(session.clone())().unwrap();
        direct_on_durable(session.clone())().unwrap();
        let events = cap.events_where::<gait_events::gait::events::v1::PromptAccepted>(|v| {
            v.gait_session_id == session
        });
        assert_eq!(events.len(), 2);
        assert_ne!(events[0].source_record_id, events[1].source_record_id);
        for event in &events {
            assert_ne!(event.source_record_id, session);
            assert_eq!(event.message_ids, vec![event.source_record_id.clone()]);
            assert_eq!(
                event.source,
                gait_events::gait::events::v1::PromptSource::Direct as i32
            );
        }
    }

    use super::*;
    use agent_client_protocol::schema::v1::{
        ContentBlock, PermissionOptionKind, SessionUpdate, StopReason, TextContent, ToolCallId,
    };
    use gait_core::proto::events;
    use gait_core::proto::gait::log::v1::{Event, PauseReason};
    use gait_ops::permission::GrantScope;

    fn run_with(outcome: gait_core::proto::gait::log::v1::turn_result::Outcome) -> RunResult {
        RunResult {
            run_id: "r1".into(),
            turns: vec![gait_core::proto::gait::log::v1::TurnResult {
                turn_id: "t1".into(),
                outcome: Some(outcome),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn event(body: gait_core::proto::gait::log::v1::event::Body) -> Event {
        Event {
            body: Some(body),
            ..Default::default()
        }
    }

    #[test]
    fn assistant_text_maps_to_agent_message_chunk() {
        let ev = event(events::assistant_text("hello".into()));
        match event_to_session_update(&ev) {
            Some(SessionUpdate::AgentMessageChunk(chunk)) => {
                assert!(matches!(&chunk.content, ContentBlock::Text(t) if t.text == "hello"));
                assert!(
                    chunk.message_id.is_some(),
                    "message_id must be set for v1->v2 conversion"
                );
            }
            other => panic!("expected AgentMessageChunk, got {other:?}"),
        }
    }

    #[test]
    fn user_text_maps_to_user_message_chunk() {
        let ev = event(events::user_text("hello".into()));
        match event_to_session_update(&ev) {
            Some(SessionUpdate::UserMessageChunk(chunk)) => {
                assert!(matches!(&chunk.content, ContentBlock::Text(t) if t.text == "hello"));
                assert!(
                    chunk.message_id.is_some(),
                    "message_id must be set for v1->v2 conversion"
                );
            }
            other => panic!("expected UserMessageChunk, got {other:?}"),
        }
    }

    #[test]
    fn each_text_chunk_call_gets_a_distinct_message_id() {
        // Each settled event is its own complete message (no live-delta
        // streaming today), so two separate chunks must never collide.
        let a = text_chunk("first");
        let b = text_chunk("second");
        assert_ne!(a.message_id, b.message_id);
    }

    #[test]
    fn replay_updates_preserve_renderable_event_order() {
        let events = vec![
            event(events::user_text("question".into())),
            event(events::assistant_text("answer".into())),
        ];
        let updates = replay_updates(&events);
        assert!(matches!(
            &updates[..],
            [
                SessionUpdate::UserMessageChunk(_),
                SessionUpdate::AgentMessageChunk(_)
            ]
        ));
    }

    #[test]
    fn mode_maps_to_current_mode_update() {
        let ev = event(events::mode(
            "plan",
            vec!["shell".to_string()],
            vec![],
            "steer text",
            "Plan mode",
            None,
        ));
        match event_to_session_update(&ev) {
            Some(SessionUpdate::CurrentModeUpdate(upd)) => {
                assert_eq!(
                    upd.current_mode_id,
                    agent_client_protocol::schema::v1::SessionModeId::new("plan")
                );
            }
            other => panic!("expected CurrentModeUpdate, got {other:?}"),
        }
    }

    #[test]
    fn thinking_maps_to_agent_thought_chunk() {
        let ev = event(events::thinking_block("pondering".into(), String::new()));
        assert!(matches!(
            event_to_session_update(&ev),
            Some(SessionUpdate::AgentThoughtChunk(_))
        ));
    }

    #[test]
    fn tool_call_maps_to_tool_call_update_kind() {
        let ev = event(events::tool_call(
            "c1".into(),
            "read".into(),
            &serde_json::json!({"file_path": "a.rs"}),
        ));
        assert!(matches!(
            event_to_session_update(&ev),
            Some(SessionUpdate::ToolCall(_))
        ));
    }

    #[test]
    fn tool_result_maps_to_tool_call_update() {
        let ev = event(events::tool_result("c1".into(), "ok".into(), None, None));
        assert!(matches!(
            event_to_session_update(&ev),
            Some(SessionUpdate::ToolCallUpdate(_))
        ));
    }

    #[test]
    fn non_client_facing_events_map_to_none() {
        // A session_start / context event has no client-facing rendering.
        let ev = event(events::cwd("/tmp"));
        assert!(event_to_session_update(&ev).is_none());
    }

    #[test]
    fn content_blocks_to_text_concatenates_text_blocks() {
        let blocks = vec![
            ContentBlock::Text(TextContent::new("say ")),
            ContentBlock::Text(TextContent::new("hi")),
        ];
        assert_eq!(content_blocks_to_text(&blocks), "say hi");
    }

    #[test]
    fn done_maps_to_end_turn() {
        let r = run_with(gait_core::proto::gait::log::v1::turn_result::Outcome::Done(
            Default::default(),
        ));
        assert!(matches!(
            turn_result_to_stop_reason(&r),
            Ok(StopReason::EndTurn)
        ));
    }

    #[test]
    fn cancelled_maps_to_cancelled() {
        assert!(matches!(
            turn_result_to_stop_reason(&run_with(
                gait_core::proto::gait::log::v1::turn_result::Outcome::Cancelled(Default::default())
            )),
            Ok(StopReason::Cancelled)
        ));
    }

    #[test]
    fn max_steps_maps_to_max_turn_requests() {
        let r = run_with(
            gait_core::proto::gait::log::v1::turn_result::Outcome::Failed(
                gait_core::proto::gait::log::v1::TurnFailed {
                    reason: "max_steps".into(),
                    message: "hit cap".into(),
                    error_code: None,
                    error_class: None,
                },
            ),
        );
        assert!(matches!(
            turn_result_to_stop_reason(&r),
            Ok(StopReason::MaxTurnRequests)
        ));
    }

    #[test]
    fn error_maps_to_jsonrpc_error() {
        let r = run_with(
            gait_core::proto::gait::log::v1::turn_result::Outcome::Failed(
                gait_core::proto::gait::log::v1::TurnFailed {
                    reason: "error".into(),
                    message: "boom".into(),
                    error_code: None,
                    error_class: None,
                },
            ),
        );
        let err = turn_result_to_stop_reason(&r).unwrap_err();
        assert_eq!(err.to_string(), "boom");
        let wire = crate::error::acp_error(&err, crate::error::PROMPT);
        assert_eq!(
            wire.data.as_ref().unwrap()["code"],
            "gait.acp.prompt.internal"
        );
    }

    #[test]
    fn coded_failure_answers_its_own_code_and_class() {
        let r = run_with(
            gait_core::proto::gait::log::v1::turn_result::Outcome::Failed(
                gait_core::proto::gait::log::v1::TurnFailed {
                    reason: "error".into(),
                    message: "secret provider details".into(),
                    error_code: Some("gait.provider.timeout".into()),
                    error_class: Some("transient".into()),
                },
            ),
        );
        let err = turn_result_to_stop_reason(&r).unwrap_err();
        let wire = crate::error::acp_error(&err, crate::error::PROMPT);
        let data = wire.data.as_ref().unwrap();
        assert_eq!(data["code"], "gait.provider.timeout");
        assert_eq!(data["class"], "transient");
        assert_eq!(wire.message, "request failed");
    }

    #[test]
    fn interaction_required_maps_to_jsonrpc_error() {
        // Permissions/Clarify/Inform/Unlock are the Phase-3 seam: no interactive
        // support yet, so surface a loud error rather than a fake completion.
        for reason in [
            PauseReason::Permissions,
            PauseReason::Clarify,
            PauseReason::Inform,
            PauseReason::SandboxUnlock,
        ] {
            let run = run_with(
                gait_core::proto::gait::log::v1::turn_result::Outcome::Pause(
                    gait_core::proto::gait::log::v1::TurnPause {
                        reason: reason as i32,
                        ..Default::default()
                    },
                ),
            );
            assert!(turn_result_to_stop_reason(&run).is_err());
        }
    }

    fn item(id: &str, cmd: &str, patterns: &[&str]) -> PermissionItem {
        PermissionItem {
            id: id.to_string(),
            cmd: cmd.to_string(),
            reason: String::new(),
            patterns: patterns.iter().map(|s| s.to_string()).collect(),
            tool_name: "shell".to_string(),
            tool_args: None,
            preview: None,
        }
    }

    #[test]
    fn single_segment_request_offers_canonical_plus_ladder() {
        // A 3-rung ladder: narrowest "cargo build", mid "cargo *", broadest "*".
        let segs = vec![item("tc1", "cargo build", &["cargo build", "cargo *", "*"])];
        let (options, map) = build_permission_options(&segs);

        // Canonical four (allow-once, allow-session, reject, reject-session)
        // + one middle-rung session option = 5.
        assert_eq!(options.len(), 5, "4 canonical + 1 middle rung");

        // Every option decodes.
        for opt in &options {
            assert!(
                map.contains_key(&opt.option_id),
                "option {:?} must decode",
                opt.option_id
            );
        }

        // Allow-once (kind AllowOnce) -> Once scope, narrowest pattern.
        let once = options
            .iter()
            .find(|o| o.kind == PermissionOptionKind::AllowOnce)
            .unwrap();
        let once_choices = &map[&once.option_id];
        assert_eq!(once_choices.len(), 1);
        assert_eq!(once_choices[0].decision, Decision::Allow);
        assert_eq!(once_choices[0].scope, GrantScope::Once);
        assert_eq!(once_choices[0].pattern.as_deref(), Some("cargo build"));

        // Reject (kind RejectOnce) -> Deny.
        let reject = options
            .iter()
            .find(|o| o.kind == PermissionOptionKind::RejectOnce)
            .unwrap();
        assert_eq!(map[&reject.option_id][0].decision, Decision::Deny);

        // The Session options (kind AllowAlways) carry Session scope; the broadest
        // one grants "*", and the ladder as a whole covers the mid rung "cargo *".
        let session_patterns: std::collections::HashSet<String> = options
            .iter()
            .filter(|o| o.kind == PermissionOptionKind::AllowAlways)
            .flat_map(|o| map[&o.option_id].iter())
            .inspect(|c| assert_eq!(c.scope, GrantScope::Session))
            .filter_map(|c| c.pattern.clone())
            .collect();
        assert!(
            session_patterns.contains("*"),
            "broadest session grant present"
        );
        assert!(
            session_patterns.contains("cargo *"),
            "mid-rung session grant present"
        );
    }

    #[test]
    fn compound_segments_offer_canonical_only() {
        // Two segments sharing one tool_call_id -> compound command, all-or-nothing.
        let segs = vec![
            item("tc9", "cargo build", &["cargo build", "cargo *"]),
            item("tc9", "git push", &["git push", "git *"]),
        ];
        let (options, map) = build_permission_options(&segs);

        // Exactly the canonical four — no per-rung explosion for multi-segment.
        assert_eq!(options.len(), 4, "compound requests get canonical-only");

        // "Allow this session" expands to ONE choice per segment (both broadest),
        // proving all-or-nothing coverage of the shared id.
        let session = options
            .iter()
            .find(|o| o.kind == PermissionOptionKind::AllowAlways)
            .unwrap();
        let choices = &map[&session.option_id];
        assert_eq!(choices.len(), 2, "one choice per segment");
        assert!(
            choices
                .iter()
                .all(|c| c.id == "tc9" && c.scope == GrantScope::Session)
        );
        let pats: std::collections::HashSet<&str> = choices
            .iter()
            .filter_map(|c| c.pattern.as_deref())
            .collect();
        assert!(
            pats.contains("cargo *") && pats.contains("git *"),
            "each seg broadest"
        );
    }

    #[test]
    fn reject_decodes_to_deny_for_all_segments() {
        let segs = vec![
            item("tc9", "cargo build", &["cargo build"]),
            item("tc9", "git push", &["git push"]),
        ];
        let (options, map) = build_permission_options(&segs);
        let reject = options
            .iter()
            .find(|o| o.kind == PermissionOptionKind::RejectOnce)
            .unwrap();
        let choices = &map[&reject.option_id];
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().all(|c| c.decision == Decision::Deny));
    }

    #[test]
    fn reject_session_decodes_to_session_scoped_deny_broadest_pattern() {
        // The deny-side mirror of "Allow this session": kind RejectAlways,
        // Decision::Deny, GrantScope::Session, broadest pattern per segment.
        let segs = vec![
            item("tc9", "cargo build", &["cargo build", "cargo *"]),
            item("tc9", "git push", &["git push", "git *"]),
        ];
        let (options, map) = build_permission_options(&segs);
        let reject_session = options
            .iter()
            .find(|o| o.kind == PermissionOptionKind::RejectAlways)
            .unwrap();
        let choices = &map[&reject_session.option_id];
        assert_eq!(choices.len(), 2, "one choice per segment");
        assert!(choices.iter().all(|c| c.id == "tc9"
            && c.decision == Decision::Deny
            && c.scope == GrantScope::Session));
        let pats: std::collections::HashSet<&str> = choices
            .iter()
            .filter_map(|c| c.pattern.as_deref())
            .collect();
        assert!(
            pats.contains("cargo *") && pats.contains("git *"),
            "each seg's broadest pattern"
        );
    }

    #[test]
    fn tool_call_update_carries_id_and_title() {
        let it = item("tc1", "cargo build", &["cargo build"]);
        let upd = tool_call_update(&it);
        assert_eq!(upd.tool_call_id, ToolCallId::new("tc1"));
        assert_eq!(upd.fields.title.as_deref(), Some("cargo build"));
    }

    #[test]
    fn pending_interaction_detects_clarify() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        gait_state::proto::wire::append(
            &path,
            gait_state::proto::events::clarify(&[gait_core::proto::gait::log::v1::ClarifyItem {
                id: "c1".into(),
                content: "which db?".into(),
                why: "ambiguous".into(),
                kind: gait_core::proto::gait::log::v1::ClarifyKind::Is as i32,
                options: vec![],
            }]),
        )
        .unwrap();
        match pending_interaction(&path) {
            Some(PendingInteraction::Clarify(items)) => assert_eq!(items.len(), 1),
            other => panic!("expected Clarify, got {other:?}"),
        }
    }

    #[test]
    fn pending_interaction_detects_inform() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        gait_state::proto::wire::append(
            &path,
            gait_state::proto::events::inform(&[gait_core::proto::gait::log::v1::InformItem {
                id: "i1".into(),
                content: "deleted 3 stale branches".into(),
                context: None,
            }]),
        )
        .unwrap();
        match pending_interaction(&path) {
            Some(PendingInteraction::Inform(items)) => assert_eq!(items.len(), 1),
            other => panic!("expected Inform, got {other:?}"),
        }
    }

    #[test]
    fn pending_interaction_detects_sandbox_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        gait_state::proto::wire::append(
            &path,
            gait_state::proto::events::sandbox_unlock(&[
                gait_core::proto::gait::log::v1::SandboxUnlockItem {
                    id: "u1".into(),
                    tool_name: "shell".into(),
                    resource: "/etc".into(),
                    dimension: "write".into(),
                    preview: None,
                    config_key: None,
                    config_value: None,
                    resources: vec![],
                },
            ]),
        )
        .unwrap();
        match pending_interaction(&path) {
            Some(PendingInteraction::SandboxUnlock(items)) => assert_eq!(items.len(), 1),
            other => panic!("expected SandboxUnlock, got {other:?}"),
        }
    }

    #[test]
    fn pending_interaction_none_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        assert!(pending_interaction(&path).is_none());
    }

    #[test]
    fn a_request_followed_by_a_failed_run_is_no_longer_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        gait_state::proto::wire::append(
            &path,
            gait_state::proto::events::permissions(&[gait_core::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                cmd: "ls".into(),
                ..Default::default()
            }]),
        )
        .unwrap();
        gait_state::proto::wire::append(
            &path,
            gait_state::proto::events::run_failed(gait_core::proto::gait::log::v1::RunFailed::default()),
        )
        .unwrap();
        assert!(
            pending_interaction(&path).is_none(),
            "a run ending hides an unanswered request, as session_state always did"
        );
    }

    #[tokio::test]
    async fn resume_clarify_sends_elicitation_and_returns_accepted_text() {
        use agent_client_protocol::schema::ProtocolVersion;
        use agent_client_protocol::schema::v1::{
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAcceptAction,
            ElicitationAction, ElicitationContentValue, InitializeRequest, InitializeResponse,
        };
        use agent_client_protocol::{Agent, Client, ConnectTo, Responder};
        let (cx_tx, cx_rx) = tokio::sync::oneshot::channel();
        let cx_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(cx_tx)));
        let server = Agent.builder().on_receive_request(
            move |_req: InitializeRequest,
                  responder: Responder<InitializeResponse>,
                  cx: agent_client_protocol::ConnectionTo<Client>| {
                let cx_tx = cx_tx.clone();
                async move {
                    cx_tx.lock().unwrap().take().unwrap().send(cx).unwrap();
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                }
            },
            agent_client_protocol::on_receive_request!(),
        );
        let (channel, server_future) = server.into_channel_and_future();
        tokio::spawn(server_future);
        tokio::spawn(
            Client
                .builder()
                .on_receive_request(
                    |_req: CreateElicitationRequest,
                     responder: Responder<CreateElicitationResponse>,
                     _cx| async move {
                        let mut content = std::collections::BTreeMap::new();
                        content.insert(
                            "answer".to_string(),
                            ElicitationContentValue::String("postgres".into()),
                        );
                        responder.respond(CreateElicitationResponse::new(
                            ElicitationAction::Accept(
                                ElicitationAcceptAction::new().content(Some(content)),
                            ),
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(channel, async |cx| {
                    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    std::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        );
        let cx = cx_rx.await.unwrap();
        let source = AcpTurnSource::new(
            "hello".into(),
            Repos::production(),
            PathBuf::from("."),
            cx,
            SessionId::new("s1"),
            PathBuf::from("."),
            tokio_util::sync::CancellationToken::new(),
        );
        let answer = source
            .resume_clarify_or_inform("which db?", Some("ambiguous config"))
            .await;
        assert_eq!(answer.as_deref(), Some("postgres"));
    }

    #[tokio::test]
    async fn resume_clarify_decline_returns_none() {
        use agent_client_protocol::schema::ProtocolVersion;
        use agent_client_protocol::schema::v1::{
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
            InitializeRequest, InitializeResponse,
        };
        use agent_client_protocol::{Agent, Client, ConnectTo, Responder};
        let (cx_tx, cx_rx) = tokio::sync::oneshot::channel();
        let cx_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(cx_tx)));
        let server = Agent.builder().on_receive_request(
            move |_req: InitializeRequest,
                  responder: Responder<InitializeResponse>,
                  cx: agent_client_protocol::ConnectionTo<Client>| {
                let cx_tx = cx_tx.clone();
                async move {
                    cx_tx.lock().unwrap().take().unwrap().send(cx).unwrap();
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                }
            },
            agent_client_protocol::on_receive_request!(),
        );
        let (channel, server_future) = server.into_channel_and_future();
        tokio::spawn(server_future);
        tokio::spawn(
            Client
                .builder()
                .on_receive_request(
                    |_req: CreateElicitationRequest,
                     responder: Responder<CreateElicitationResponse>,
                     _cx| async move {
                        responder
                            .respond(CreateElicitationResponse::new(ElicitationAction::Decline))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(channel, async |cx| {
                    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    std::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        );
        let cx = cx_rx.await.unwrap();
        let source = AcpTurnSource::new(
            "hello".into(),
            Repos::production(),
            PathBuf::from("."),
            cx,
            SessionId::new("s1"),
            PathBuf::from("."),
            tokio_util::sync::CancellationToken::new(),
        );
        assert!(
            source
                .resume_clarify_or_inform("which db?", None)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn acp_single_item_offers_each_listed_resource_and_decodes_it() {
        use agent_client_protocol::schema::ProtocolVersion;
        use agent_client_protocol::schema::v1::{
            InitializeRequest, InitializeResponse, PermissionOptionKind, RequestPermissionOutcome,
            RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
        };
        use agent_client_protocol::{Agent, Client, ConnectTo, Responder};
        let (cx_tx, cx_rx) = tokio::sync::oneshot::channel();
        let cx_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(cx_tx)));
        let server = Agent.builder().on_receive_request(
            move |_req: InitializeRequest,
                  responder: Responder<InitializeResponse>,
                  cx: agent_client_protocol::ConnectionTo<Client>| {
                let cx_tx = cx_tx.clone();
                async move {
                    cx_tx.lock().unwrap().take().unwrap().send(cx).unwrap();
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                }
            },
            agent_client_protocol::on_receive_request!(),
        );
        let (channel, server_future) = server.into_channel_and_future();
        tokio::spawn(server_future);
        tokio::spawn(
            Client
                .builder()
                .on_receive_request(
                    |req: RequestPermissionRequest,
                     responder: Responder<RequestPermissionResponse>,
                     _cx| async move {
                        // Two listed resources × once/session, widest last,
                        // each labelled with its own resource.
                        let names: Vec<String> =
                            req.options.iter().map(|o| o.name.clone()).collect();
                        assert_eq!(
                            names,
                            vec![
                                "Allow /srv/data once".to_string(),
                                "Allow /srv/data this session".to_string(),
                                "Allow /srv once".to_string(),
                                "Allow /srv this session".to_string(),
                            ]
                        );
                        // The widest session option is the last AllowAlways.
                        let session_opt = req
                            .options
                            .iter()
                            .rfind(|o| o.kind == PermissionOptionKind::AllowAlways)
                            .unwrap();
                        responder.respond(RequestPermissionResponse::new(
                            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                session_opt.option_id.clone(),
                            )),
                        ))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(channel, async |cx| {
                    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    std::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        );
        let cx = cx_rx.await.unwrap();
        let source = AcpTurnSource::new(
            "hello".into(),
            Repos::production(),
            PathBuf::from("."),
            cx,
            SessionId::new("s1"),
            PathBuf::from("."),
            tokio_util::sync::CancellationToken::new(),
        );
        let items = vec![gait_core::proto::gait::log::v1::SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "shell".into(),
            resource: "/srv/data".into(),
            dimension: "write".into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources: vec!["/srv".into(), "/srv/data".into()],
        }];
        let choice = source.resume_sandbox_unlock(&items).await;
        let (scope, chosen) = choice.expect("the picked option decodes");
        assert_eq!(scope, gait_ops::permission::GrantScope::Session);
        let chosen = chosen.expect("a single-item pause names the widened resource");
        assert_eq!(chosen.id, "u1");
        assert_eq!(chosen.resource, "/srv");
    }

    #[tokio::test]
    async fn acp_multi_item_offers_exact_only() {
        let mut a = unlock_item("/a/x", Some("sandbox.writable"));
        a.resources = vec!["/a".into(), "/a/x".into()];
        let mut b = unlock_item("/b/y", Some("sandbox.writable"));
        b.id = "u2".into();
        let (req, choice) = unlock_request_seen_by_client(vec![a, b], 0).await;
        let names: Vec<String> = req.options.iter().map(|o| o.name.clone()).collect();
        assert_eq!(
            names,
            vec![
                "Allow /a/x, /b/y once".to_string(),
                "Allow /a/x, /b/y this session".to_string(),
            ],
            "a multi-item pause offers only each item's own resource"
        );
        let (scope, chosen) = choice.expect("the picked option decodes");
        assert_eq!(scope, gait_ops::permission::GrantScope::Once);
        assert!(
            chosen.is_none(),
            "exact-only: each item keeps its own resource"
        );
    }

    fn unlock_item(
        resource: &str,
        config_key: Option<&str>,
    ) -> gait_core::proto::gait::log::v1::SandboxUnlockItem {
        gait_core::proto::gait::log::v1::SandboxUnlockItem {
            id: "u1".into(),
            tool_name: "shell".into(),
            resource: resource.into(),
            dimension: "write".into(),
            preview: None,
            config_key: config_key.map(Into::into),
            config_value: None,
            resources: vec![],
        }
    }

    /// Runs `resume_sandbox_unlock` for `items` against a mock client that
    /// records the `session/request_permission` it receives, then answers it
    /// with the option at index `pick` (option ids are opaque). Returns the
    /// recorded request and the decoded choice.
    async fn unlock_request_seen_by_client(
        items: Vec<gait_core::proto::gait::log::v1::SandboxUnlockItem>,
        pick: usize,
    ) -> (
        agent_client_protocol::schema::v1::RequestPermissionRequest,
        Option<(
            gait_ops::permission::GrantScope,
            Option<gait_ops::permission::UnlockChoice>,
        )>,
    ) {
        use agent_client_protocol::schema::ProtocolVersion;
        use agent_client_protocol::schema::v1::{
            InitializeRequest, InitializeResponse, RequestPermissionOutcome,
            RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome,
        };
        use agent_client_protocol::{Agent, Client, ConnectTo, Responder};
        let (cx_tx, cx_rx) = tokio::sync::oneshot::channel();
        let cx_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(cx_tx)));
        let server = Agent.builder().on_receive_request(
            move |_req: InitializeRequest,
                  responder: Responder<InitializeResponse>,
                  cx: agent_client_protocol::ConnectionTo<Client>| {
                let cx_tx = cx_tx.clone();
                async move {
                    cx_tx.lock().unwrap().take().unwrap().send(cx).unwrap();
                    responder.respond(InitializeResponse::new(ProtocolVersion::V1))
                }
            },
            agent_client_protocol::on_receive_request!(),
        );
        let (channel, server_future) = server.into_channel_and_future();
        tokio::spawn(server_future);
        let (req_tx, req_rx) = tokio::sync::oneshot::channel();
        let req_tx = std::sync::Arc::new(std::sync::Mutex::new(Some(req_tx)));
        tokio::spawn(
            Client
                .builder()
                .on_receive_request(
                    move |req: RequestPermissionRequest,
                          responder: Responder<RequestPermissionResponse>,
                          _cx| {
                        let req_tx = req_tx.clone();
                        async move {
                            let picked = req
                                .options
                                .get(pick)
                                .unwrap_or(&req.options[0])
                                .option_id
                                .clone();
                            req_tx.lock().unwrap().take().unwrap().send(req).unwrap();
                            responder.respond(RequestPermissionResponse::new(
                                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                                    picked,
                                )),
                            ))
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .connect_with(channel, async |cx| {
                    cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                        .block_task()
                        .await?;
                    std::future::pending::<Result<(), agent_client_protocol::Error>>().await
                }),
        );
        let cx = cx_rx.await.unwrap();
        let source = AcpTurnSource::new(
            "hello".into(),
            Repos::production(),
            PathBuf::from("."),
            cx,
            SessionId::new("s1"),
            PathBuf::from("."),
            tokio_util::sync::CancellationToken::new(),
        );
        let choice = source.resume_sandbox_unlock(&items).await;
        (req_rx.await.unwrap(), choice)
    }

    #[tokio::test]
    async fn acp_unlock_dialog_text_names_the_config_key() {
        let (req, _) = unlock_request_seen_by_client(
            vec![unlock_item("/etc/x/y", Some("sandbox.allow_paths"))],
            0,
        )
        .await;
        let title = req.tool_call.fields.title.clone().unwrap_or_default();
        assert!(title.contains("/etc/x/y"), "{title}");
        assert!(title.contains("sandbox.allow_paths"), "{title}");
    }

    // ---- the locking fallbacks never sleep on a runtime thread ----
    //
    // s2 asked for one `current_thread` test per locking call site of
    // `AcpTurnSource::next`'s fallbacks. The three fallbacks funnel into
    // exactly two lock-taking bodies: `reply_for_items` (the permission arm)
    // and `reply_auto` (shared verbatim by the clarify and inform arms — same
    // call with the same arguments, so one test covers both arms). The unlock
    // arm's `unlock_auto` gets its own test. The `assume_held` proof paths
    // take no sleep and stay inline, so they need no test.
    //
    // Each test holds the session lock from the test, starts the locking call
    // (on the blocking pool, exactly as `in_blocking` runs it), and shows a
    // ticking task on the same runtime still advancing while the call waits
    // out the busy retries. The ticker (30 x 2 ms = 60 ms) is far shorter
    // than the ~200 ms retry window and is read immediately when the call
    // returns, so it cannot catch up afterwards; if the call blocked the
    // runtime thread the ticker would never have been polled. The call then
    // comes back with the busy conflict.

    /// One session's dirs inside a temp gait dir: the live worktree, its log
    /// (an empty file is enough — the busy lock surfaces before any state is
    /// read) and the lock file flock-ed from the test's own descriptor.
    ///
    /// The flock is taken on a raw `File`, NOT through
    /// `SessionLock::acquire`: the `_auto` ops route via
    /// `assume_held`, which succeeds whenever this PROCESS holds the lock —
    /// an in-process `SessionLock` would send them down the inline proof
    /// path instead of the locking fallback under test. A raw descriptor
    /// keeps `held_in_process` empty while the kernel `flock` still makes
    /// the lock busy.
    fn busy_session(dir: &std::path::Path, sid: &str) -> (PathBuf, std::fs::File) {
        let session_dir = gait_state::session::live::worktree_dir(dir, sid);
        let log = gait_state::session::live::log_path(dir, sid);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(&log, b"").unwrap();
        let lock_path = session_dir.join("lock");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        file.try_lock().expect("the test must hold the flock");
        (session_dir, file)
    }

    /// Runs `f` on the blocking pool and asserts a ticker on the same
    /// `current_thread` runtime finished before the call returned with the
    /// busy conflict.
    async fn assert_ticker_advances_while_op_waits<F, T>(f: F)
    where
        F: FnOnce() -> anyhow::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticker_ticks = ticks.clone();
        let ticker = tokio::spawn(async move {
            for _ in 0..30 {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                ticker_ticks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let result = tokio::task::spawn_blocking(f).await.unwrap();
        // Read the ticker IMMEDIATELY when the call returns.
        let observed = ticks.load(std::sync::atomic::Ordering::SeqCst);
        if let Err(e) = &result {
            eprintln!("op error: {e:#}");
        }
        let _ = ticker.await;
        assert_eq!(
            observed, 30,
            "the runtime stalled while the lock was busy: {observed}/30 ticks"
        );
        let Err(err) = result else {
            panic!("the busy lock must be a conflict");
        };
        assert!(
            err.to_string().contains("conflict"),
            "the busy lock must surface as the lock conflict, got {err:#}"
        );
    }

    /// The permission arm's fallback `gait_ops::permission::reply_for_items`.
    #[tokio::test(flavor = "current_thread")]
    async fn reply_for_items_on_a_busy_lock_does_not_stall_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let (_session_dir, _held) = busy_session(dir.path(), "sreplybusy");
        assert_ticker_advances_while_op_waits(move || {
            gait_ops::permission::reply_for_items(
                dir.path(),
                "sreplybusy",
                vec![PermissionItem {
                    id: "tc1".into(),
                    cmd: "ls".into(),
                    ..Default::default()
                }],
                vec![],
            )
        })
        .await;
    }

    /// The clarify and inform arms' fallback
    /// `gait_ops::interaction::reply_auto` (both arms call it identically, so
    /// one test covers both).
    #[tokio::test(flavor = "current_thread")]
    async fn reply_auto_on_a_busy_lock_does_not_stall_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let (_session_dir, _held) = busy_session(dir.path(), "sreplyautobusy");
        assert_ticker_advances_while_op_waits(move || {
            gait_ops::interaction::reply_auto(dir.path(), "sreplyautobusy", "ok".into())
        })
        .await;
    }

    /// The unlock arm's fallback `gait_ops::permission::unlock_auto`.
    #[tokio::test(flavor = "current_thread")]
    async fn unlock_auto_on_a_busy_lock_does_not_stall_the_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let (_session_dir, _held) = busy_session(dir.path(), "sunlockbusy");
        assert_ticker_advances_while_op_waits(move || {
            gait_ops::permission::unlock_auto(gait_ops::permission::UnlockParams {
                gait_dir: dir.path().to_path_buf(),
                session_id: "sunlockbusy".into(),
                scope: GrantScope::Once,
                agent: None,
                choices: vec![],
            })
        })
        .await;
    }
}

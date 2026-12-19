//! Permission verbs: `allow`, `deny`, `unlock`.
//!
//! Sources: `crates/gait-cli/src/cli/session.rs` (`cmd_allow`, `cmd_deny`,
//! `cmd_unlock`). The core decision logic already lives in gait-core; these
//! ops wrap it and own the log/config writes. `unlock` has a distinct
//! per-scope branch (once/session write only the reply; global/agent also
//! persist a `SandboxGrant` via `persist_grant_items(parent)`; agent first
//! resolves the target via
//! `agent_frontmatter::resolve_markdown_context_path(MarkdownKind::Agent, name)`)
//! — do not flatten it.
use crate::OpError;
use coded_error::ResultExt;
use std::path::{Path, PathBuf};

/// Acquire the session's door lock: the same flock lock a live brain turn
/// holds (`SessionLog::open`), so a door entry point refuses while another
/// turn or reply is using the session instead of interleaving log appends.
/// The lock is a kernel `flock` on the lock file; the kernel releases it when
/// the holder dies; the pid written inside the file is for display only.
/// `flock` is not shared across a host-to-container bind mount, so a session
/// directory must be locked and used from one kernel (host or container,
/// never both). A held lock is a coded `OpError::Conflict`; the caller must
/// not wait or retry.
pub(crate) fn lock_session(
    gait_dir: &Path,
    session_id: &str,
) -> anyhow::Result<gait_state::session::SessionLock> {
    let session_dir = gait_state::session::live::worktree_dir(gait_dir, session_id);
    // Validate the session BEFORE creating anything: an unknown session id
    // must come back NotFound, not leave a stray directory behind.
    let log_path = gait_state::session::live::log_path(gait_dir, session_id);
    if !log_path.exists() {
        return Err(coded_error::into_anyhow(OpError::NotFound(format!(
            "no such session {session_id}"
        ))));
    }
    // A brand-new session has no worktree yet; the lock file needs its parent.
    std::fs::create_dir_all(&session_dir)?;
    let session_in_use = || {
        coded_error::into_anyhow(OpError::Conflict(format!(
            "another turn or reply is using session {session_id}"
        )))
    };
    match gait_state::session::SessionLock::acquire(&session_dir) {
        Ok(lock) => Ok(lock),
        Err(e)
            if e.downcast_ref::<gait_state::session::lock::AlreadyRunning>()
                .is_some() =>
        {
            Err(session_in_use())
        }
        Err(e) => Err(e),
    }
}

/// One rule a reply can violate. One variant per rule; the module maps each
/// onto today's `OpError` wording (keeping the NotFound / Invalid / Conflict
/// codes), so front ends keep rendering the same messages.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.op.reply")]
pub enum ReplyRuleError {
    /// A choice names no pending item.
    #[error("no pending permission item '{0}' for session {1}")]
    #[coded(code = "unknown_id", class = Logical)]
    UnknownId(String, String),
    /// A pending item was not answered.
    #[error("incomplete reply: pending item '{0}' for session {1} was not answered")]
    #[coded(code = "uncovered_pending_id", class = Logical)]
    UncoveredPendingId(String, String),
    /// An Allow choice carries no pattern.
    #[error("allow choice for item '{0}' is missing a pattern")]
    #[coded(code = "allow_without_pattern", class = Logical)]
    AllowWithoutPattern(String),
    /// A session-scoped deny choice carries no pattern.
    #[error("session-scoped deny choice for item '{0}' is missing a pattern")]
    #[coded(code = "session_deny_without_pattern", class = Logical)]
    SessionDenyWithoutPattern(String),
    /// The reply uses the agent scope.
    #[error("scope 'agent' is not supported for reply/allow; use 'mode'")]
    #[coded(code = "agent_scope", class = Logical)]
    AgentScope,
    /// An unlock choice names a resource the item does not offer.
    #[error("resource {2:?} is not offered by item '{0}'; allowed entries: {1}")]
    #[coded(code = "resource_not_offered", class = Logical)]
    ResourceNotOffered(String, String, String),
    /// A multi-item pause is exact only.
    #[error(
        "a pause with more than one item is exact only: item '{0}' can only be granted at its own resource {1:?}"
    )]
    #[coded(code = "exact_only", class = Logical)]
    ExactOnly(String, String),
    /// A single-message clarify/inform reply hit a multi-item batch.
    #[error("session {0} has {1} pending {2} items ({3}); `gait reply` only answers a single pending item")]
    #[coded(code = "multi_item_clarify_reply", class = Logical)]
    MultiItemClarifyReply(String, usize, String, String),
    /// An unlock choice's id matches no pending item.
    #[error("no pending unlock item '{0}' for session {1}")]
    #[coded(code = "unmatched_unlock_choice_id", class = Logical)]
    UnmatchedUnlockChoiceId(String, String),
    /// Two choices in one reply name the same item.
    #[error("two choices name item '{0}'; answer each item once")]
    #[coded(code = "duplicate_choice_id", class = Logical)]
    DuplicateChoiceId(String),
}

impl From<ReplyRuleError> for OpError {
    fn from(e: ReplyRuleError) -> Self {
        match e {
            ReplyRuleError::UnknownId(..) => OpError::NotFound(e.to_string()),
            ReplyRuleError::UnmatchedUnlockChoiceId(..) => OpError::NotFound(e.to_string()),
            ReplyRuleError::MultiItemClarifyReply(..) => OpError::Conflict(e.to_string()),
            ReplyRuleError::UncoveredPendingId(..) => OpError::Invalid(e.to_string()),
            ReplyRuleError::AllowWithoutPattern(_) => OpError::Invalid(e.to_string()),
            ReplyRuleError::SessionDenyWithoutPattern(_) => OpError::Invalid(e.to_string()),
            ReplyRuleError::AgentScope => OpError::Invalid(
                "scope 'agent' is not supported for reply/allow; use 'mode'".to_string(),
            ),
            ReplyRuleError::ResourceNotOffered(..) => OpError::Invalid(e.to_string()),
            ReplyRuleError::ExactOnly(..) => OpError::Invalid(e.to_string()),
            ReplyRuleError::DuplicateChoiceId(_) => OpError::Invalid(e.to_string()),
        }
    }
}

impl ReplyRuleError {
    /// The typed failure as an `anyhow::Error` that keeps its code and today's
    /// `OpError` wording.
    pub fn into_anyhow(self) -> anyhow::Error {
        coded_error::into_anyhow(OpError::from(self))
    }
}

/// One validated per-item permission choice.
#[derive(Debug)]
pub struct ValidatedChoice {
    pub id: String,
    pub decision: pb::Decision,
    /// The chosen pattern (present for Allow and session-scoped Deny).
    pub pattern: Option<String>,
    pub scope: GrantScope,
}

/// One answer per item: two choices naming the same item would save two
/// conflicting grants.
fn refuse_duplicate_choice_ids<'a>(
    ids: impl Iterator<Item = &'a str>,
) -> Result<(), ReplyRuleError> {
    let mut seen = std::collections::HashSet::new();
    for id in ids {
        if !seen.insert(id) {
            return Err(ReplyRuleError::DuplicateChoiceId(id.to_string()));
        }
    }
    Ok(())
}

/// Validate per-item permission choices against the pending items. Pure: no
/// reads, no writes, no state — the caller decides when to persist. The rules
/// fire in order: unknown id, uncovered pending id, agent scope, allow without
/// a pattern, session deny without a pattern. Every rule runs before any
/// result is produced, so a refused reply saves nothing.
pub fn reply_answers_request(
    items: &[pb::PermissionItem],
    choices: &[ItemChoice],
    session_id: &str,
) -> Result<Vec<ValidatedChoice>, ReplyRuleError> {
    let pending: std::collections::HashSet<&str> = items.iter().map(|it| it.id.as_str()).collect();
    let answered: std::collections::HashSet<&str> = choices.iter().map(|c| c.id.as_str()).collect();
    refuse_duplicate_choice_ids(choices.iter().map(|c| c.id.as_str()))?;

    // Reject unknown ids first: a choice naming no pending item is always a
    // caller error, and must be diagnosed *before* the completeness check —
    // otherwise a single mistargeted choice would be misreported as
    // "incomplete" (it leaves the real pending item unanswered too).
    for c in choices {
        if !pending.contains(c.id.as_str()) {
            return Err(ReplyRuleError::UnknownId(
                c.id.clone(),
                session_id.to_string(),
            ));
        }
    }

    // Completeness: every unique pending id must be answered. An omitted id is
    // permanently unanswerable (session_state flips to Idle after this reply)
    // and silently denied at resume — reject rather than half-answer.
    for it in items {
        if !answered.contains(it.id.as_str()) {
            return Err(ReplyRuleError::UncoveredPendingId(
                it.id.clone(),
                session_id.to_string(),
            ));
        }
    }

    for c in choices {
        if c.scope == GrantScope::Agent {
            return Err(ReplyRuleError::AgentScope);
        }
    }
    for c in choices {
        if c.decision == pb::Decision::Allow && c.pattern.is_none() {
            return Err(ReplyRuleError::AllowWithoutPattern(c.id.clone()));
        }
        if c.decision == pb::Decision::Deny && c.scope == GrantScope::Session && c.pattern.is_none()
        {
            return Err(ReplyRuleError::SessionDenyWithoutPattern(c.id.clone()));
        }
    }

    Ok(choices
        .iter()
        .map(|c| ValidatedChoice {
            id: c.id.clone(),
            decision: c.decision,
            pattern: c.pattern.clone(),
            scope: c.scope,
        })
        .collect())
}

/// Validate unlock per-item resource choices against the pending items. Pure.
/// Rules: an unmatched choice id, a resource the item does not offer, and —
/// for a pause with more than one item — any non-exact resource.
pub fn unlock_answers_request(
    items: &[gait_state::proto::gait::log::v1::SandboxUnlockItem],
    choices: &[UnlockChoice],
    session_id: &str,
) -> Result<Vec<(gait_state::proto::gait::log::v1::SandboxUnlockItem, String)>, ReplyRuleError> {
    let exact_only = items.len() > 1;
    refuse_duplicate_choice_ids(choices.iter().map(|c| c.id.as_str()))?;
    let mut chosen: Vec<(gait_state::proto::gait::log::v1::SandboxUnlockItem, String)> =
        Vec::with_capacity(items.len());
    for choice in choices {
        let Some(item) = items.iter().find(|it| it.id == choice.id) else {
            return Err(ReplyRuleError::UnmatchedUnlockChoiceId(
                choice.id.clone(),
                session_id.to_string(),
            ));
        };
        if exact_only && choice.resource != item.resource {
            return Err(ReplyRuleError::ExactOnly(
                item.id.clone(),
                item.resource.clone(),
            ));
        }
        let allowed = gait_state::permissions::item_resources(item);
        if !allowed.iter().any(|a| a == &choice.resource) {
            return Err(ReplyRuleError::ResourceNotOffered(
                item.id.clone(),
                allowed
                    .iter()
                    .map(|a| format!("{a:?}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                choice.resource.clone(),
            ));
        }
        chosen.push((item.clone(), choice.resource.clone()));
    }
    // One entry per item, in the order of `items`. An item without a choice
    // keeps its own resource (exact, the last entry of its list).
    let resolved = items
        .iter()
        .map(
            |item| match chosen.iter().find(|(it, _)| it.id == item.id) {
                Some((_, resource)) => (item.clone(), resource.clone()),
                None => (item.clone(), item.resource.clone()),
            },
        )
        .collect();
    Ok(resolved)
}

// -----------------------------------------------------------------------------
// allow
// -----------------------------------------------------------------------------

/// The scope of a grant — either a permission allow or a sandbox unlock.
/// `Once` is the default, matching the CLI's default `--scope once`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GrantScope {
    /// Save pattern to `gait.jsonc` (`allow[]`/`sandbox.*`).
    Global,
    /// Save pattern to the agent's frontmatter (`allow[]`).
    Agent,
    /// Save pattern to the currently active mode's MODE.md (`allow[]`).
    Mode,
    /// Log-only, lifetime = session. No file write.
    Session,
    /// Log-only, lifetime = one turn. No file write.
    #[default]
    Once,
}

impl From<GrantScope> for gait_state::proto::gait::log::v1::Scope {
    fn from(s: GrantScope) -> Self {
        match s {
            GrantScope::Global => Self::Global,
            GrantScope::Agent => Self::Agent,
            GrantScope::Mode => Self::Mode,
            GrantScope::Session => Self::Session,
            GrantScope::Once => Self::Once,
        }
    }
}

/// Parameters for [`allow`]. Mirrors the `AllowArgs` clap glue fields the CLI
/// uses; the op itself is clap-free. `scope` defaults to `GrantScope::Once`
/// to match the CLI's `--scope once` default.
#[derive(Debug, Clone, Default)]
pub struct AllowParams {
    pub scope: GrantScope,
    pub pattern: Option<String>,
}

/// Resolve the name of the session's currently active mode from its event log.
/// Returns `None` when the log cannot be read or no mode is active.
pub fn resolve_active_mode_name(gait_dir: &Path, session_id: &str) -> Option<String> {
    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    let evs = gait_state::session::log::read_events(&tx_path).ok()?;
    let mut muts = gait_state::session::retrace::active_mutations(&evs);
    gait_state::session::retrace::apply_cascade(&mut muts, &evs);
    gait_state::session::retrace::active_mode(&evs, &muts).map(|m| m.name)
}

#[cfg(feature = "telemetry")]
fn event_scope(scope: GrantScope) -> gait_events::gait::events::v1::GrantScope {
    use gait_events::gait::events::v1::GrantScope as E;
    match scope {
        GrantScope::Once => E::Once,
        GrantScope::Session => E::Session,
        GrantScope::Mode => E::Mode,
        GrantScope::Agent => E::Agent,
        GrantScope::Global => E::Global,
    }
}

#[cfg(feature = "telemetry")]
fn scope_rank(scope: GrantScope) -> u8 {
    match scope {
        GrantScope::Once => 0,
        GrantScope::Session => 1,
        GrantScope::Mode => 2,
        GrantScope::Agent => 3,
        GrantScope::Global => 4,
    }
}

#[cfg(feature = "telemetry")]
fn scope_persists(scope: GrantScope) -> bool {
    matches!(
        scope,
        GrantScope::Global | GrantScope::Agent | GrantScope::Mode
    )
}

#[cfg(feature = "telemetry")]
fn emit_permission_decided(
    source_record_id: String,
    session_id: &str,
    decision: gait_events::gait::events::v1::PermissionDecision,
    scope: Option<GrantScope>,
    item_count: usize,
    persisted: bool,
) {
    use gait_events::gait::events::v1::GrantScope as E;
    concord_telemetry::event!(gait_events::gait::events::v1::PermissionDecided {
        source_record_id,
        gait_session_id: session_id.to_owned(),
        decision: decision as i32,
        scope: scope.map_or(E::Unspecified, event_scope) as i32,
        item_count: item_count as u32,
        persisted,
    });
}

/// Emit `PermissionDecided` for a `PermissionsReply` that was written to the
/// session log (`source_record_id` is that record's id). Shared by
/// [`reply_for_items`] and by the interactive REPL, which appends its own
/// reply event: the decision is derived from the reply items (any allow means
/// an allow at the broadest allowed scope; otherwise a deny with no scope).
/// A no-op without the `telemetry` feature.
pub fn emit_reply_decided(
    source_record_id: &str,
    session_id: &str,
    reply_items: &[gait_state::proto::gait::log::v1::PermissionsReplyItem],
) {
    #[cfg(feature = "telemetry")]
    {
        use gait_state::proto::gait::log::v1 as pb;
        if reply_items.is_empty() {
            return;
        }
        let broadest = reply_items
            .iter()
            .filter(|i| i.decision == pb::Decision::Allow as i32)
            .filter_map(|i| match pb::Scope::try_from(i.scope).ok()? {
                pb::Scope::Once => Some(GrantScope::Once),
                pb::Scope::Session => Some(GrantScope::Session),
                pb::Scope::Mode => Some(GrantScope::Mode),
                pb::Scope::Global => Some(GrantScope::Global),
                _ => None,
            })
            .max_by_key(|s| scope_rank(*s));
        let decision = if reply_items
            .iter()
            .any(|i| i.decision == pb::Decision::Allow as i32)
        {
            gait_events::gait::events::v1::PermissionDecision::Allow
        } else {
            gait_events::gait::events::v1::PermissionDecision::Deny
        };
        emit_permission_decided(
            source_record_id.to_owned(),
            session_id,
            decision,
            broadest,
            reply_items.len(),
            broadest.is_some_and(scope_persists),
        );
    }
    #[cfg(not(feature = "telemetry"))]
    let _ = (source_record_id, session_id, reply_items);
}

/// Outcome returned by [`allow`]. Carries the reply items the op wrote (so the
/// adapter can render them under `--json`) and the scope it stamped on each.
#[derive(Debug)]
pub struct AllowOutcome {
    pub reply_items: Vec<gait_state::proto::gait::log::v1::PermissionsReplyItem>,
    pub scope: GrantScope,
}

/// Approve all pending permission requests for `session_id`. Wraps
/// `gait_state::permissions::compute_allow_decisions` + `write_permissions_reply`.
pub fn allow(
    gait_dir: &Path,
    session_id: &str,
    params: AllowParams,
) -> anyhow::Result<AllowOutcome> {
    // Caller-input validation precedes the lock: a bad scope is a logical
    // error regardless of the session's state.
    if params.scope == GrantScope::Agent {
        return Err(coded_error::into_anyhow(OpError::Invalid(
            "scope 'agent' is not supported for allow; use --scope mode".to_string(),
        )));
    }
    // No turn is live on this path (the CLI/API door runs between turns), so
    // the session lock must be free; a held lock means a turn or another
    // reply is mid-write and the reply must not interleave.
    let _lock = lock_session(gait_dir, session_id)?;
    use gait_state::permissions::{
        compute_allow_decisions, AllowParams as CoreAllowParams, AllowScope as CoreAllowScope,
    };
    use gait_state::session::log::{session_state, write_permissions_reply, SessionState};

    let core_scope = match params.scope {
        GrantScope::Global => CoreAllowScope::Global,
        GrantScope::Mode => CoreAllowScope::Mode,
        GrantScope::Session => CoreAllowScope::Session,
        GrantScope::Once => CoreAllowScope::Once,
        // Rejected above, before the lock.
        GrantScope::Agent => unreachable!("agent scope rejected before the lock"),
    };

    let mode_name = resolve_active_mode_name(gait_dir, session_id);

    let core_params = CoreAllowParams {
        scope: core_scope,
        pattern: params.pattern.clone(),
    };

    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    let state = session_state(&tx_path).coded()?;
    let items = match state {
        SessionState::AwaitingPermission { items } => items,
        _ => {
            return Err(coded_error::into_anyhow(OpError::NotFound(format!(
                "no pending permissions for session {session_id}"
            ))));
        }
    };

    let reply_items = compute_allow_decisions(
        &items,
        &core_params,
        gait_dir,
        session_id,
        mode_name.as_deref(),
    )?;

    let _record_id = write_permissions_reply(&tx_path, "user", reply_items.clone()).coded()?;

    #[cfg(feature = "telemetry")]
    emit_permission_decided(
        _record_id,
        session_id,
        gait_events::gait::events::v1::PermissionDecision::Allow,
        Some(params.scope),
        reply_items.len(),
        scope_persists(params.scope),
    );

    Ok(AllowOutcome {
        reply_items,
        scope: params.scope,
    })
}

// -----------------------------------------------------------------------------
// deny
// -----------------------------------------------------------------------------

/// Outcome returned by [`deny`].
#[derive(Debug)]
pub struct DenyOutcome {
    pub reply_items: Vec<gait_state::proto::gait::log::v1::PermissionsReplyItem>,
}

/// Deny all pending permission requests for `session_id`. Builds deny reply
/// items and writes the `PermissionsReply` event to the session log.
pub fn deny(gait_dir: &Path, session_id: &str) -> anyhow::Result<DenyOutcome> {
    let _lock = lock_session(gait_dir, session_id)?;
    use gait_state::proto::gait::log::v1 as pb;
    use gait_state::session::log::{session_state, write_permissions_reply, SessionState};

    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    let state = session_state(&tx_path).coded()?;
    let items = match state {
        SessionState::AwaitingPermission { items } => items,
        _ => {
            return Err(coded_error::into_anyhow(OpError::NotFound(format!(
                "no pending permissions for session {session_id}"
            ))));
        }
    };

    let reply: Vec<pb::PermissionsReplyItem> = items
        .iter()
        .map(|it| pb::PermissionsReplyItem {
            id: it.id.clone(),
            decision: pb::Decision::Deny as i32,
            text: None,
            scope: pb::Scope::Unspecified as i32,
        })
        .collect();

    if reply.is_empty() {
        return Ok(DenyOutcome { reply_items: reply });
    }

    let _record_id = write_permissions_reply(&tx_path, "user", reply.clone()).coded()?;
    #[cfg(feature = "telemetry")]
    emit_permission_decided(
        _record_id,
        session_id,
        gait_events::gait::events::v1::PermissionDecision::Deny,
        None,
        reply.len(),
        false,
    );
    Ok(DenyOutcome { reply_items: reply })
}

// -----------------------------------------------------------------------------
// reply — explicit per-item answers (one decision per pending item)
// -----------------------------------------------------------------------------

use gait_state::proto::gait::log::v1 as pb;

/// One consumer's decision about a single pending permission item. Unlike
/// `allow`/`deny` (which apply one pattern-match to the whole batch), each
/// `ItemChoice` targets one pending item by `id`, so a caller can allow some and
/// deny others — and carry the exact sub-command pattern it chose.
#[derive(Debug, Clone)]
pub struct ItemChoice {
    /// Must match a `PermissionItem.id` in the pending `AwaitingPermission` batch.
    pub id: String,
    pub decision: pb::Decision,
    /// Scope for an Allow. Ignored for Deny.
    pub scope: GrantScope,
    /// The chosen pattern (a rung of the item's ladder). Required for Allow.
    pub pattern: Option<String>,
}

/// Outcome of [`reply`]: the reply items written.
#[derive(Debug)]
pub struct ReplyOutcome {
    pub reply_items: Vec<pb::PermissionsReplyItem>,
}

/// Write one `PermissionsReply` covering explicit per-item `choices`. Persists any
/// Global/Mode grant via `save_choice`; Once/Session are log-derived.
///
/// Errors if there is no pending `AwaitingPermission` state, if a choice's `id`
/// matches no pending item, if an Allow choice has no `pattern`, or if the
/// choices do not cover **every** unique pending id — an omitted id would be
/// silently denied at resume and can never be answered (`session_state` returns
/// `Idle` after the first reply, session/log/mod.rs:112). Multiple choices with
/// the same id (compound-command segments) are permitted; the engine collapses
/// them per-id at resume.
pub fn reply(
    gait_dir: &Path,
    session_id: &str,
    choices: Vec<ItemChoice>,
) -> anyhow::Result<ReplyOutcome> {
    // No turn is live on this path (the CLI/API door runs between turns);
    // `reply_locked_by_caller` is the escape hatch for a caller that already
    // holds the session lock (proof: the `&SessionLock` argument).
    let lock = lock_session(gait_dir, session_id)?;
    reply_locked_by_caller(gait_dir, session_id, &lock, choices)
}

/// The body of [`reply`] for a caller that already holds the session lock —
/// the `&SessionLock` argument is that proof. The in-turn ACP path does not
/// go through here (it uses [`reply_for_items`]); this seam exists so a
/// lock-holding caller never takes the locking entry point and never sees a
/// spurious Conflict from its own lock.
pub fn reply_locked_by_caller(
    gait_dir: &Path,
    session_id: &str,
    lock: &gait_state::session::SessionLock,
    choices: Vec<ItemChoice>,
) -> anyhow::Result<ReplyOutcome> {
    use gait_state::session::log::{session_state, SessionState};

    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    let state = session_state(&tx_path).coded()?;
    let items = match state {
        SessionState::AwaitingPermission { items } => items,
        _ => {
            return Err(coded_error::into_anyhow(OpError::NotFound(format!(
                "no pending permissions for session {session_id}"
            ))));
        }
    };
    reply_for_items_locked_by_caller(gait_dir, session_id, lock, items, choices)
}

/// Write a permission reply for a request which is known by the caller to be
/// pending. This is the adapter seam for runners that observe a permission
/// event in a live brain stream before terminal bookkeeping is appended to the
/// log. `reply` deliberately keeps its stricter `session_state` check for the
/// ordinary CLI/API path; ACP supplies the request it just presented to its
/// client. A run only ever ends while a request is open when the turn failed
/// or was cancelled after the request was written (the machine refuses closing
/// a paused run), and a run ending hides the request — the pause view reports
/// Idle, exactly as `session_state` always did — so a caller reading the view
/// before answering finds nothing to answer.
///
/// This is the locking door: it takes the session lock (a held lock is a
/// Conflict). A caller inside a live, parked turn holds that lock through the
/// turn and uses [`reply_for_items_locked_by_caller`] with its proof instead.
pub fn reply_for_items(
    gait_dir: &Path,
    session_id: &str,
    items: Vec<pb::PermissionItem>,
    choices: Vec<ItemChoice>,
) -> anyhow::Result<ReplyOutcome> {
    let lock = lock_session(gait_dir, session_id)?;
    reply_for_items_locked_by_caller(gait_dir, session_id, &lock, items, choices)
}

/// The body of [`reply_for_items`] for a caller that already holds the session
/// lock; the `&SessionLock` argument is that proof.
pub fn reply_for_items_locked_by_caller(
    gait_dir: &Path,
    session_id: &str,
    _lock: &gait_state::session::SessionLock,
    items: Vec<pb::PermissionItem>,
    choices: Vec<ItemChoice>,
) -> anyhow::Result<ReplyOutcome> {
    use gait_state::permissions::{save_choice, PermissionChoice};
    use gait_state::session::log::write_permissions_reply;

    // Validate everything up front — before any write — so a reply that
    // breaks any rule persists nothing (no grant, no reply event).
    let validated = reply_answers_request(&items, &choices, session_id)
        .map_err(|e| coded_error::into_anyhow(OpError::from(e)))?;

    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    let mode_name = resolve_active_mode_name(gait_dir, session_id);
    let mut reply_items: Vec<pb::PermissionsReplyItem> = Vec::with_capacity(validated.len());
    for v in validated {
        let item = if v.decision == pb::Decision::Allow {
            let pattern = v.pattern.expect("validator guarantees an Allow pattern");
            let (choice, scope_tag) = match v.scope {
                GrantScope::Global => {
                    (PermissionChoice::Global(pattern.clone()), pb::Scope::Global)
                }
                GrantScope::Mode => (PermissionChoice::Mode(pattern.clone()), pb::Scope::Mode),
                GrantScope::Session => (
                    PermissionChoice::Session(pattern.clone()),
                    pb::Scope::Session,
                ),
                GrantScope::Once => (PermissionChoice::Once(pattern.clone()), pb::Scope::Once),
                GrantScope::Agent => unreachable!("validator rejects the agent scope"),
            };
            save_choice(&choice, gait_dir, session_id, mode_name.as_deref())?;
            pb::PermissionsReplyItem {
                id: v.id.clone(),
                decision: pb::Decision::Allow as i32,
                text: Some(pattern),
                scope: scope_tag as i32,
            }
        } else if v.scope == GrantScope::Session {
            // Mirrors the Allow/Session branch above: requires a pattern,
            // persists via save_choice (log-only, see DenySession's doc
            // comment), and carries the pattern in `text` so the
            // ActivePermissions fold picks it up into `deny_session`.
            let pattern = v
                .pattern
                .expect("validator guarantees a session-deny pattern");
            save_choice(
                &PermissionChoice::DenySession(pattern.clone()),
                gait_dir,
                session_id,
                None,
            )?;
            pb::PermissionsReplyItem {
                id: v.id.clone(),
                decision: pb::Decision::Deny as i32,
                text: Some(pattern),
                scope: pb::Scope::Session as i32,
            }
        } else {
            // Plain "reject once" — no persistence, matches today's behavior.
            pb::PermissionsReplyItem {
                id: v.id.clone(),
                decision: pb::Decision::Deny as i32,
                text: None,
                scope: pb::Scope::Unspecified as i32,
            }
        };
        reply_items.push(item);
    }

    if reply_items.is_empty() {
        return Ok(ReplyOutcome { reply_items });
    }
    let record_id = write_permissions_reply(&tx_path, "user", reply_items.clone()).coded()?;
    emit_reply_decided(&record_id, session_id, &reply_items);
    Ok(ReplyOutcome { reply_items })
}
// -----------------------------------------------------------------------------
// unlock
// -----------------------------------------------------------------------------

/// Parameters for [`unlock`].
#[derive(Debug, Clone, Default)]
pub struct UnlockParams {
    pub gait_dir: PathBuf,
    pub session_id: String,
    pub scope: GrantScope,
    /// Required when `scope == GrantScope::Agent`. Resolves against
    /// `<gait_dir>/agents/<name>/AGENT.md`.
    pub agent: Option<String>,
    /// Per-item resource choices. An item without a choice keeps its own
    /// `resource` (exact, the last entry of its list). A choice's `resource`
    /// must be one of the item's `item_resources` entries; a pause with more
    /// than one item accepts only exact choices.
    pub choices: Vec<UnlockChoice>,
}

/// One per-item resource choice for [`UnlockParams`]: which pending item and
/// which entry of its resource list to grant.
#[derive(Debug, Clone)]
pub struct UnlockChoice {
    /// Must match a pending `SandboxUnlockItem.id`.
    pub id: String,
    /// One of the item's `item_resources` entries.
    pub resource: String,
}

/// Re-export so front ends (REPL, plain, ACP) can read an item's resource
/// list without a direct `gait-state` dependency.
pub use gait_state::permissions::item_resources;

/// Outcome returned by [`unlock`]. Carries the reply items, the count of
/// grants persisted to config/frontmatter (0 for once/session), and any
/// non-fatal warnings the persistence step emitted.
#[derive(Debug)]
pub struct UnlockOutcome {
    pub reply_items: Vec<gait_state::proto::gait::log::v1::SandboxUnlockReplyItem>,
    pub persisted_grants: usize,
    /// Ids of reply items whose grant was written to config/frontmatter.
    pub persisted: Vec<String>,
    pub warnings: Vec<String>,
}

/// The pending unlock items of `session_id`, or a `NotFound` error when the
/// session is not paused on a sandbox unlock. Adapter seam for callers that
/// need to validate a per-item resource choice before calling [`unlock`].
pub fn pending_unlock_items(
    gait_dir: &Path,
    session_id: &str,
) -> anyhow::Result<Vec<gait_state::proto::gait::log::v1::SandboxUnlockItem>> {
    use gait_state::session::log::{session_state, SessionState};
    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    match session_state(&tx_path).coded()? {
        SessionState::AwaitingSandboxUnlock { items } => Ok(items),
        _ => Err(coded_error::into_anyhow(OpError::NotFound(format!(
            "no pending unlock for session {session_id}"
        )))),
    }
}

/// Approve all pending unlock requests for `session_id`. The branch fan-out
/// from the original `cmd_unlock` is preserved:
///
/// * `Once` / `Session` — write only the `SandboxUnlockReply` to the log.
/// * `Global` — persist every item as a `SandboxGrant` to `gait.jsonc`,
///   then write the reply.
/// * `Agent` — first resolve `<gait_dir>/agents/<name>/AGENT.md` via
///   `resolve_markdown_context_path`, then persist every item as a
///   `SandboxGrant` against the agent file's parent dir, then write the
///   reply. Without `--agent`, the grant is silently log-only (matching
///   the original CLI warning behavior).
pub fn unlock(params: UnlockParams) -> anyhow::Result<UnlockOutcome> {
    // No turn is live on this path (the CLI/API door runs between turns);
    // `unlock_locked_by_caller` is the escape hatch for a caller that already
    // holds the session lock.
    let lock = lock_session(&params.gait_dir, &params.session_id)?;
    unlock_locked_by_caller(params, &lock)
}

/// Route an unlock by the caller's lock state: a caller whose OWN process
/// already holds the session lock (it runs inside a live, parked turn) goes
/// to [`unlock_locked_by_caller`] with the [`SessionLock::assume_held`]
/// proof; every other caller takes the locking [`unlock`], which refuses
/// with a Conflict when another process holds the lock and acquires it when
/// the lock is free.
pub fn unlock_auto(params: UnlockParams) -> anyhow::Result<UnlockOutcome> {
    let session_dir = gait_state::session::live::worktree_dir(&params.gait_dir, &params.session_id);
    match gait_state::session::SessionLock::assume_held(&session_dir) {
        Ok(lock) => unlock_locked_by_caller(params, &lock),
        Err(_) => unlock(params),
    }
}

/// The body of [`unlock`] for a caller that already holds the session lock —
/// the `&SessionLock` argument is that proof, so a lock-holding caller never
/// takes the locking entry point and never sees a spurious Conflict from its
/// own lock.
pub fn unlock_locked_by_caller(
    params: UnlockParams,
    _lock: &gait_state::session::SessionLock,
) -> anyhow::Result<UnlockOutcome> {
    use gait_state::proto::gait::log::v1 as pb;
    use gait_state::session::log::{session_state, write_unlock_reply, SessionState};

    let scope_pb: pb::Scope = params.scope.into();

    let tx_path = gait_state::session::live::log_path(&params.gait_dir, &params.session_id);
    let state = session_state(&tx_path).coded()?;
    let items = match state {
        SessionState::AwaitingSandboxUnlock { items } => items,
        _ => {
            return Err(coded_error::into_anyhow(OpError::NotFound(format!(
                "no pending unlock for session {}",
                params.session_id
            ))));
        }
    };

    if items.is_empty() {
        return Ok(UnlockOutcome {
            reply_items: Vec::new(),
            persisted_grants: 0,
            persisted: Vec::new(),
            warnings: Vec::new(),
        });
    }

    // Validate the choices up front so an invalid choice is rejected before
    // any state is written. An item without a choice keeps its own resource
    // (exact, the last entry of its list); a choice whose id matches no item
    // is refused (after a request was replaced between two reads it would
    // otherwise grant the new item at its exact resource).
    let resolved = unlock_answers_request(&items, &params.choices, &params.session_id)
        .map_err(|e| coded_error::into_anyhow(OpError::from(e)))?;
    let chosen: Vec<(String, String)> = resolved
        .iter()
        .map(|(item, resource)| (item.id.clone(), resource.clone()))
        .collect();

    let mut warnings: Vec<String> = Vec::new();
    let mut persisted: Vec<String> = Vec::new();

    // Persist the chosen resource for Global/Agent grants.
    let granted_items: Vec<gait_state::proto::gait::log::v1::SandboxUnlockItem> = items
        .iter()
        .map(|it| match chosen.iter().find(|(id, _)| *id == it.id) {
            Some((_, r)) => gait_state::proto::gait::log::v1::SandboxUnlockItem {
                resource: r.clone(),
                ..it.clone()
            },
            None => it.clone(),
        })
        .collect();

    // Per-scope persistence side-effects (file writes happen here, never as a
    // print — Wall 1). The op captures warnings instead of printing.
    match params.scope {
        GrantScope::Once | GrantScope::Session => {
            // log-only; nothing to persist.
        }
        GrantScope::Mode => {
            // Mode is a tool-permission scope; unlock has no mode grant
            // persistence target and therefore remains log-only.
        }
        GrantScope::Global => {
            persisted = persist_grant_items(&granted_items, &params.gait_dir, &mut warnings);
        }
        GrantScope::Agent => {
            if let Some(agent_name) = params.agent.as_deref() {
                use gait_state::agent_frontmatter::{resolve_markdown_context_path, MarkdownKind};
                let agent_path = resolve_markdown_context_path(
                    &params.gait_dir,
                    MarkdownKind::Agent,
                    agent_name,
                );
                if let Some(parent) = agent_path.parent() {
                    persisted = persist_grant_items(&granted_items, parent, &mut warnings);
                }
            } else {
                warnings.push(
                    "--agent required for agent-scope grants; writing to log only".to_string(),
                );
            }
        }
    }

    // Always write the SandboxUnlockReply to the log.
    let reply_items: Vec<pb::SandboxUnlockReplyItem> = items
        .iter()
        .map(|it| {
            let resource = chosen
                .iter()
                .find(|(id, _)| *id == it.id)
                .map(|(_, r)| r.clone())
                // On Allow the reply ALWAYS carries the chosen entry, even
                // when it is the item's own (exact) resource.
                .or_else(|| Some(it.resource.clone()));
            pb::SandboxUnlockReplyItem {
                id: it.id.clone(),
                decision: pb::Decision::Allow as i32,
                scope: scope_pb as i32,
                resource,
            }
        })
        .collect();

    let _record_id = write_unlock_reply(&tx_path, "user", reply_items.clone()).coded()?;

    #[cfg(feature = "telemetry")]
    emit_permission_decided(
        _record_id,
        &params.session_id,
        gait_events::gait::events::v1::PermissionDecision::SandboxUnlock,
        Some(params.scope),
        reply_items.len(),
        !persisted.is_empty(),
    );

    Ok(UnlockOutcome {
        reply_items,
        persisted_grants: persisted.len(),
        persisted,
        warnings,
    })
}

/// Route a list of `SandboxUnlockItem`s through `SandboxGrant`. Each item's
/// `dimension` is mapped to a `SandboxGrant` arm and persisted via
/// `SandboxGrant::apply(target_dir, resource)`. Failures and unknown
/// dimensions are captured as warnings on the supplied buffer instead of
/// printed (Wall 1). Returns the ids of the items whose grants were
/// successfully persisted.
fn persist_grant_items(
    items: &[gait_state::proto::gait::log::v1::SandboxUnlockItem],
    target_dir: &Path,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    use gait_state::sandbox_grant::SandboxGrant;

    let mut ok: Vec<String> = Vec::new();
    for item in items {
        match SandboxGrant::from_dimension(&item.dimension) {
            Some(g) => {
                if let Err(e) = g.apply(target_dir, &item.resource) {
                    warnings.push(format!("could not persist grant to config: {e}"));
                } else {
                    ok.push(item.id.clone());
                }
            }
            None => warnings.push(format!(
                "unknown dimension {:?}, skipping config write",
                item.dimension
            )),
        }
    }
    ok
}

// -----------------------------------------------------------------------------
// tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use gait_state::proto::gait::log::v1::{event, payload};
    use gait_state::proto::wire;
    use gait_state::session::log::read_events;
    use tempfile::TempDir;

    #[test]
    fn allow_with_agent_scope_is_a_logical_invalid() {
        let dir = TempDir::new().unwrap();
        let err = allow(
            dir.path(),
            "any",
            AllowParams {
                scope: GrantScope::Agent,
                pattern: None,
            },
        )
        .unwrap_err();
        let facts = coded_error::facts_anyhow(&err);
        assert_eq!(facts.code, "gait.op.invalid");
        assert_eq!(facts.class, coded_error::ErrorClass::Logical);
    }

    #[test]
    fn grant_scope_default_is_once() {
        assert_eq!(GrantScope::default(), GrantScope::Once);
    }

    #[test]
    fn grant_scope_maps_to_proto_scope() {
        use gait_state::proto::gait::log::v1 as pb;
        assert_eq!(pb::Scope::from(GrantScope::Global), pb::Scope::Global);
        assert_eq!(pb::Scope::from(GrantScope::Agent), pb::Scope::Agent);
        assert_eq!(pb::Scope::from(GrantScope::Mode), pb::Scope::Mode);
        assert_eq!(pb::Scope::from(GrantScope::Session), pb::Scope::Session);
        assert_eq!(pb::Scope::from(GrantScope::Once), pb::Scope::Once);
    }

    /// Build a minimal gait-dir with `gait.jsonc` so `SandboxGrant::apply`
    /// has something to read/write, plus a session log path ready to be
    /// seeded with an Unlock event.
    fn ws() -> TempDir {
        let ws = TempDir::new().unwrap();
        // Minimal config so config::append_* has a starting block.
        std::fs::write(
            ws.path().join("gait.jsonc"),
            r#"{
  "allow": ["read"],
  "sandbox": { "on": true, "readable": [], "writable": [], "network": false }
}
"#,
        )
        .unwrap();
        ws
    }

    /// Seed `tx_path` with a single Permissions event carrying one item.
    fn seed_permission(tx_path: &Path, item: gait_state::proto::gait::log::v1::PermissionItem) {
        let body = gait_state::proto::events::permissions(&[item]);
        wire::append(tx_path, body).unwrap();
    }

    /// Seed `tx_path` with a single Unlock event carrying one item.
    fn seed_unlock(tx_path: &Path, item: gait_state::proto::gait::log::v1::SandboxUnlockItem) {
        let body = gait_state::proto::events::sandbox_unlock(&[item]);
        wire::append(tx_path, body).unwrap();
    }

    fn make_session(ws: &Path, id: &str) -> std::path::PathBuf {
        let tx_path = gait_state::session::live::log_path(ws, id);
        std::fs::create_dir_all(tx_path.parent().unwrap()).unwrap();
        tx_path
    }

    fn read_kind(tx_path: &Path, idx: usize) -> payload::Kind {
        let events = read_events(tx_path).unwrap();
        let e = events.get(idx).expect("event present");
        match &e.body {
            Some(event::Body::Payload(p)) => p.kind.clone().expect("kind set"),
            other => panic!("expected payload body, got {other:?}"),
        }
    }

    fn reload_config(ws: &Path) -> gait_state::config::GaitConfig {
        gait_state::config::load_config(ws)
    }

    // -- allow --

    #[test]
    fn allow_writes_permissions_reply_for_pending_items() {
        let ws = ws();
        let tx = make_session(ws.path(), "sallow01");
        seed_permission(
            &tx,
            gait_state::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "cargo test".into(),
                patterns: vec!["cargo *".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );

        let outcome = allow(
            ws.path(),
            "sallow01",
            AllowParams {
                scope: GrantScope::Once,
                pattern: None,
            },
        )
        .unwrap();
        assert_eq!(outcome.reply_items.len(), 1);
        assert_eq!(
            outcome.reply_items[0].decision,
            gait_state::proto::gait::log::v1::Decision::Allow as i32,
        );
        assert_eq!(outcome.scope, GrantScope::Once);

        // A PermissionsReply event now trails the Permissions request.
        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::PermissionsReply(_)));
    }

    #[test]
    fn allow_session_scope_grants_real_session_with_pattern() {
        let ws = ws();
        let tx = make_session(ws.path(), "sallow02");
        seed_permission(
            &tx,
            gait_state::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "ls".into(),
                patterns: vec!["ls".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );

        let outcome = allow(
            ws.path(),
            "sallow02",
            AllowParams {
                scope: GrantScope::Session,
                pattern: None,
            },
        )
        .unwrap();
        assert_eq!(
            outcome.reply_items[0].scope,
            gait_state::proto::gait::log::v1::Scope::Session as i32,
        );
        // The hack produced Scope::Session but text:None (dropped by the fold).
        // A genuine session grant carries the pattern.
        assert_eq!(outcome.reply_items[0].text.as_deref(), Some("ls"));
    }

    #[test]
    fn allow_returns_not_found_when_no_pending_permissions() {
        let ws = ws();
        let _tx = make_session(ws.path(), "sallow03");
        let err = allow(
            ws.path(),
            "sallow03",
            AllowParams {
                scope: GrantScope::Once,
                pattern: None,
            },
        )
        .unwrap_err();
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&err),
            Some(OpError::NotFound(_))
        ));
    }

    #[test]
    fn two_unlocks_of_one_session_cannot_both_save() {
        // A turn (or another reply) holding the session lock must refuse an
        // unlock outright: no SandboxUnlockReply is appended and no grant is
        // persisted to config.
        let ws = ws();
        let tx = make_session(ws.path(), "slocku1");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a.txt"));
        let session_dir = gait_state::session::live::worktree_dir(ws.path(), "slocku1");
        let _held = gait_state::session::SessionLock::acquire(&session_dir).unwrap();
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();

        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "slocku1".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![],
        })
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Conflict(_))
            ),
            "got {err:?}"
        );
        // Nothing was appended or saved.
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap(),
            config_before
        );
    }

    #[test]
    fn a_reply_while_the_session_is_locked_is_refused() {
        // Same rule for `reply`: when the session lock is held, the reply is
        // a Conflict and nothing is appended.
        let ws = ws();
        let tx = make_session(ws.path(), "slockr1");
        seed_permission(
            &tx,
            gait_state::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "ls".into(),
                patterns: vec!["ls".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );
        let session_dir = gait_state::session::live::worktree_dir(ws.path(), "slockr1");
        let _held = gait_state::session::SessionLock::acquire(&session_dir).unwrap();

        let err = reply(
            ws.path(),
            "slockr1",
            vec![ItemChoice {
                id: "p1".into(),
                decision: gait_state::proto::gait::log::v1::Decision::Deny,
                scope: GrantScope::Once,
                pattern: None,
            }],
        )
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Conflict(_))
            ),
            "got {err:?}"
        );
        // No PermissionsReply was written.
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
    }

    #[test]
    fn an_allow_while_the_session_is_locked_is_refused() {
        // Same rule for `allow`: when the session lock is held, the allow is
        // a Conflict and nothing is appended or persisted.
        let ws = ws();
        let tx = make_session(ws.path(), "slocka1");
        seed_permission(
            &tx,
            gait_state::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "ls".into(),
                patterns: vec!["ls".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );
        let session_dir = gait_state::session::live::worktree_dir(ws.path(), "slocka1");
        let _held = gait_state::session::SessionLock::acquire(&session_dir).unwrap();
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();

        let err = allow(
            ws.path(),
            "slocka1",
            AllowParams {
                scope: GrantScope::Global,
                pattern: Some("ls".into()),
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Conflict(_))
            ),
            "got {err:?}"
        );
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap(),
            config_before
        );
    }

    #[test]
    fn a_deny_while_the_session_is_locked_is_refused() {
        // Same rule for `deny`: when the session lock is held, the deny is a
        // Conflict and nothing is appended.
        let ws = ws();
        let tx = make_session(ws.path(), "slockd1");
        seed_permission(
            &tx,
            gait_state::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "rm -rf /".into(),
                patterns: vec![],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );
        let session_dir = gait_state::session::live::worktree_dir(ws.path(), "slockd1");
        let _held = gait_state::session::SessionLock::acquire(&session_dir).unwrap();

        let err = deny(ws.path(), "slockd1").unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Conflict(_))
            ),
            "got {err:?}"
        );
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
    }

    // -- deny --

    #[test]
    fn deny_writes_deny_reply_for_pending_items() {
        let ws = ws();
        let tx = make_session(ws.path(), "sdeny01");
        seed_permission(
            &tx,
            gait_state::proto::gait::log::v1::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "rm -rf /".into(),
                patterns: vec!["rm -rf /".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );

        let outcome = deny(ws.path(), "sdeny01").unwrap();
        assert_eq!(outcome.reply_items.len(), 1);
        assert_eq!(
            outcome.reply_items[0].decision,
            gait_state::proto::gait::log::v1::Decision::Deny as i32,
        );

        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::PermissionsReply(_)));
    }

    #[test]
    fn deny_returns_not_found_when_no_pending_permissions() {
        let ws = ws();
        let _tx = make_session(ws.path(), "sdeny02");
        let err = deny(ws.path(), "sdeny02").unwrap_err();
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&err),
            Some(OpError::NotFound(_))
        ));
    }

    // -- unlock (3 plan tests + a few extras) --

    fn make_unlock_item(
        id: &str,
        dimension: &str,
        resource: &str,
    ) -> gait_state::proto::gait::log::v1::SandboxUnlockItem {
        make_unlock_item_with_resources(id, dimension, resource, vec![])
    }

    fn make_unlock_item_with_resources(
        id: &str,
        dimension: &str,
        resource: &str,
        resources: Vec<String>,
    ) -> gait_state::proto::gait::log::v1::SandboxUnlockItem {
        gait_state::proto::gait::log::v1::SandboxUnlockItem {
            id: id.into(),
            tool_name: "write".into(),
            resource: resource.into(),
            dimension: dimension.into(),
            preview: None,
            config_key: None,
            config_value: None,
            resources,
        }
    }

    /// Test (a): once scope appends only the SandboxUnlockReply — no config change.
    #[test]
    fn unlock_once_appends_only_unlock_reply_no_config_change() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunc01");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a.txt"));
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc01".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.reply_items.len(), 1);
        assert_eq!(out.persisted_grants, 0);
        assert!(out.warnings.is_empty());

        // Log gained one SandboxUnlockReply event.
        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::SandboxUnlockReply(_)));
        // gait.jsonc untouched.
        let config_after = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();
        assert_eq!(config_before, config_after);
    }

    /// Test (b): global scope also writes the sandbox grant to gait.jsonc.
    #[test]
    fn unlock_global_writes_config_grant() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunc02");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a.txt"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc02".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.reply_items.len(), 1);
        assert_eq!(out.persisted_grants, 1, "one write grant must persist");
        assert!(
            out.warnings.is_empty(),
            "no warnings expected: {:?}",
            out.warnings
        );

        // gait.jsonc now has /tmp/a.txt in sandbox.writable.
        let sb = reload_config(ws.path()).sandbox;
        assert!(
            sb.writable.iter().any(|p| p == "/tmp/a.txt"),
            "global write grant must land in sandbox.writable, got {:?}",
            sb.writable
        );

        // Log gained SandboxUnlockReply too.
        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::SandboxUnlockReply(_)));
    }

    /// Test (c): agent scope with a name resolves the agent frontmatter path
    /// and persists the grant into a `gait.jsonc` alongside it (parent dir =
    /// agents/<name>/) — same `SandboxGrant::apply` sink as the global case,
    /// just scoped to the agent's own directory rather than the gait-dir root.
    #[test]
    fn unlock_agent_with_name_resolves_frontmatter_and_writes_grant() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunc03");
        let agent_path = gait_state::agent_frontmatter::resolve_markdown_context_path(
            ws.path(),
            gait_state::agent_frontmatter::MarkdownKind::Agent,
            "coder",
        );
        std::fs::create_dir_all(agent_path.parent().unwrap()).unwrap();
        std::fs::write(&agent_path, "---\nallow:\n  - read\n---\n# prompt body\n").unwrap();

        seed_unlock(&tx, make_unlock_item("u1", "read", "/etc/hosts"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc03".to_string(),
            scope: GrantScope::Agent,
            agent: Some("coder".to_string()),
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.persisted_grants, 1, "one read grant must persist");
        assert!(
            out.warnings.is_empty(),
            "no warnings expected: {:?}",
            out.warnings
        );

        // The grant lands in a gait.jsonc next to the agent file (the same
        // SandboxGrant::apply sink as global, just rooted at the agent's dir).
        let sb = reload_config(agent_path.parent().unwrap()).sandbox;
        assert!(
            sb.readable.iter().any(|p| p == "/etc/hosts"),
            "agent-scope grant must land in the identity dir's sandbox.readable; got {:?}",
            sb.readable
        );

        // Log gained SandboxUnlockReply.
        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::SandboxUnlockReply(_)));
    }

    /// Agent scope without a name captures a warning and writes the reply
    /// log-only — matches the original CLI behavior.
    #[test]
    fn unlock_agent_without_name_emits_warning_no_persist() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunc04");
        seed_unlock(&tx, make_unlock_item("u1", "read", "/etc/hosts"));
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc04".to_string(),
            scope: GrantScope::Agent,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.persisted_grants, 0);
        assert!(
            out.warnings.iter().any(|w| w.contains("--agent required")),
            "expected --agent warning, got {:?}",
            out.warnings
        );
        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::SandboxUnlockReply(_)));
        let config_after = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();
        assert_eq!(config_before, config_after);
    }

    #[test]
    fn unlock_unknown_dimension_emits_warning_but_still_writes_reply() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunc05");
        seed_unlock(&tx, make_unlock_item("u1", "mystery", "/some/path"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc05".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.persisted_grants, 0);
        assert!(
            out.warnings.iter().any(|w| w.contains("unknown dimension")),
            "expected unknown-dimension warning, got {:?}",
            out.warnings
        );
        let kind = read_kind(&tx, 1);
        assert!(matches!(kind, payload::Kind::SandboxUnlockReply(_)));
    }

    #[test]
    fn unlock_session_scope_writes_reply_no_config_change() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunc06");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/x.txt"));
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc06".to_string(),
            scope: GrantScope::Session,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.reply_items.len(), 1);
        assert_eq!(out.persisted_grants, 0);
        assert_eq!(
            out.reply_items[0].scope,
            gait_state::proto::gait::log::v1::Scope::Session as i32,
        );
        let config_after = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();
        assert_eq!(config_before, config_after);
    }

    #[test]
    fn unlock_returns_not_found_when_no_pending_unlock() {
        let ws = ws();
        let _tx = make_session(ws.path(), "sunc07");
        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc07".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![],
        })
        .unwrap_err();
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&err),
            Some(OpError::NotFound(_))
        ));
    }

    #[test]
    fn unlock_empty_pending_items_writes_no_reply_no_grants() {
        // An empty unlock event list (no items) returns Ok with empty
        // reply_items — matches the original CLI's "no pending unlock
        // items" branch.
        let ws = ws();
        let tx = make_session(ws.path(), "sunc08");
        let body = gait_state::proto::events::sandbox_unlock(&[]);
        wire::append(&tx, body).unwrap();

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc08".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert!(out.reply_items.is_empty());
        assert_eq!(out.persisted_grants, 0);
        // Still no events beyond the seeded empty Unlock.
        let events = read_events(&tx).unwrap();
        assert_eq!(events.len(), 1);
    }

    // -- reply --

    #[test]
    fn reply_writes_per_item_distinct_tool_calls() {
        use gait_state::proto::gait::log::v1 as pb;
        let ws = ws();
        let tx = make_session(ws.path(), "srep01");
        let body = gait_state::proto::events::permissions(&[
            pb::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "cargo build".into(),
                patterns: vec!["shell:cargo *".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
            pb::PermissionItem {
                id: "p2".into(),
                tool_name: "shell".into(),
                cmd: "git push".into(),
                patterns: vec!["shell:git push".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        ]);
        gait_state::proto::wire::append(&tx, body).unwrap();

        let outcome = reply(
            ws.path(),
            "srep01",
            vec![
                ItemChoice {
                    id: "p1".into(),
                    decision: pb::Decision::Allow,
                    scope: GrantScope::Session,
                    pattern: Some("shell:cargo *".into()),
                },
                ItemChoice {
                    id: "p2".into(),
                    decision: pb::Decision::Deny,
                    scope: GrantScope::Once,
                    pattern: None,
                },
            ],
        )
        .unwrap();

        assert_eq!(outcome.reply_items.len(), 2);
        // p1: allow / session / pattern carried in text
        assert_eq!(outcome.reply_items[0].id, "p1");
        assert_eq!(outcome.reply_items[0].decision, pb::Decision::Allow as i32);
        assert_eq!(outcome.reply_items[0].scope, pb::Scope::Session as i32);
        assert_eq!(
            outcome.reply_items[0].text.as_deref(),
            Some("shell:cargo *")
        );
        // p2: deny / no pattern
        assert_eq!(outcome.reply_items[1].decision, pb::Decision::Deny as i32);
        assert_eq!(outcome.reply_items[1].text, None);
        assert_eq!(outcome.reply_items[1].scope, pb::Scope::Unspecified as i32);
        // one PermissionsReply event trails the Permissions request
        assert!(matches!(
            read_kind(&tx, 1),
            payload::Kind::PermissionsReply(_)
        ));
    }

    #[test]
    fn reply_errors_on_unknown_item_id() {
        use gait_state::proto::gait::log::v1 as pb;
        let ws = ws();
        let tx = make_session(ws.path(), "srep02");
        seed_permission(
            &tx,
            pb::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "ls".into(),
                patterns: vec!["ls".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        );
        let err = reply(
            ws.path(),
            "srep02",
            vec![ItemChoice {
                id: "nope".into(),
                decision: pb::Decision::Deny,
                scope: GrantScope::Once,
                pattern: None,
            }],
        )
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::NotFound(_))
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn reply_errors_when_no_pending_permissions() {
        use gait_state::proto::gait::log::v1 as pb;
        let ws = ws();
        make_session(ws.path(), "srep03"); // session dir exists, no Permissions event
        let err = reply(
            ws.path(),
            "srep03",
            vec![ItemChoice {
                id: "p1".into(),
                decision: pb::Decision::Deny,
                scope: GrantScope::Once,
                pattern: None,
            }],
        )
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::NotFound(_))
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn reply_errors_on_incomplete_coverage() {
        // Two pending items; answer only one. The omitted item would be silently
        // denied at resume and can never be answered, so reply must reject.
        use gait_state::proto::gait::log::v1 as pb;
        let ws = ws();
        let tx = make_session(ws.path(), "srep04");
        let body = gait_state::proto::events::permissions(&[
            pb::PermissionItem {
                id: "p1".into(),
                tool_name: "read".into(),
                cmd: "read a".into(),
                patterns: vec!["read:a".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
            pb::PermissionItem {
                id: "p2".into(),
                tool_name: "shell".into(),
                cmd: "ls".into(),
                patterns: vec!["shell:ls".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        ]);
        gait_state::proto::wire::append(&tx, body).unwrap();

        let err = reply(
            ws.path(),
            "srep04",
            vec![ItemChoice {
                id: "p1".into(),
                decision: pb::Decision::Allow,
                scope: GrantScope::Once,
                pattern: Some("read:a".into()),
            }],
        )
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Invalid(_))
            ),
            "an incomplete reply is caller input and must be OpError::Invalid, got {err:?}"
        );
        // No PermissionsReply was written — the session is still AwaitingPermission.
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
    }

    #[test]
    fn two_choices_for_one_permission_item_are_refused_and_save_nothing() {
        use gait_state::proto::gait::log::v1 as pb;
        let ws = ws();
        let tx = make_session(ws.path(), "srep06");
        let body = gait_state::proto::events::permissions(&[pb::PermissionItem {
            id: "p1".into(),
            tool_name: "shell".into(),
            cmd: "cargo build".into(),
            patterns: vec!["shell:cargo *".into()],
            reason: String::new(),
            preview: None,
            tool_args: None,
        }]);
        gait_state::proto::wire::append(&tx, body).unwrap();
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();
        let choice = |decision, pattern: Option<&str>| ItemChoice {
            id: "p1".into(),
            decision,
            scope: GrantScope::Global,
            pattern: pattern.map(String::from),
        };
        let err = reply(
            ws.path(),
            "srep06",
            vec![
                choice(pb::Decision::Allow, Some("shell:cargo *")),
                choice(pb::Decision::Deny, Some("shell:cargo *")),
            ],
        )
        .unwrap_err();
        assert!(format!("{err}").contains("'p1'"), "{err}");
        assert_eq!(
            std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap(),
            config_before
        );
    }

    #[test]
    fn a_bad_second_choice_saves_no_grant() {
        // The validator runs before any write: a Global allow that is valid
        // must NOT be persisted when a later choice breaks a rule. Today the
        // pattern checks live inside the write loop, so choice 1 lands in
        // gait.jsonc before the call fails on choice 2.
        use gait_state::proto::gait::log::v1 as pb;
        let ws = ws();
        let tx = make_session(ws.path(), "srep05");
        let body = gait_state::proto::events::permissions(&[
            pb::PermissionItem {
                id: "p1".into(),
                tool_name: "shell".into(),
                cmd: "cargo build".into(),
                patterns: vec!["shell:cargo *".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
            pb::PermissionItem {
                id: "p2".into(),
                tool_name: "shell".into(),
                cmd: "ls".into(),
                patterns: vec!["shell:ls".into()],
                reason: String::new(),
                preview: None,
                tool_args: None,
            },
        ]);
        gait_state::proto::wire::append(&tx, body).unwrap();
        let config_before = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();

        let err = reply(
            ws.path(),
            "srep05",
            vec![
                ItemChoice {
                    id: "p1".into(),
                    decision: pb::Decision::Allow,
                    scope: GrantScope::Global,
                    pattern: Some("shell:cargo *".into()),
                },
                ItemChoice {
                    id: "p2".into(),
                    decision: pb::Decision::Allow,
                    scope: GrantScope::Once,
                    pattern: None,
                },
            ],
        )
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Invalid(_))
            ),
            "got {err:?}"
        );
        let config_after = std::fs::read_to_string(ws.path().join("gait.jsonc")).unwrap();
        assert_eq!(
            config_before, config_after,
            "a refused reply must save no grant"
        );
        // No PermissionsReply was written either.
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
    }

    #[test]
    fn a_reply_resource_is_always_set_on_allow() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunca1");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a.txt"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca1".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.reply_items.len(), 1);
        assert_eq!(
            out.reply_items[0].resource.as_deref(),
            Some("/tmp/a.txt"),
            "the reply always names the granted resource, even at exact"
        );
    }

    #[test]
    fn a_resource_outside_the_items_list_is_refused() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunca2");
        seed_unlock(
            &tx,
            make_unlock_item_with_resources(
                "u1",
                "write",
                "/tmp/a/b.txt",
                vec!["/tmp".into(), "/tmp/a".into(), "/tmp/a/b.txt".into()],
            ),
        );

        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca2".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![UnlockChoice {
                id: "u1".into(),
                resource: "/etc".into(),
            }],
        })
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Invalid(_))
            ),
            "got {err:?}"
        );
        let msg = format!("{err}");
        assert!(msg.contains("'u1'"), "{msg}");
        assert!(msg.contains("\"/tmp\""), "{msg}");
        assert!(msg.contains("\"/tmp/a/b.txt\""), "{msg}");
        // No state was written.
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
    }

    #[test]
    fn an_old_item_without_a_list_accepts_only_its_own_resource() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunca3");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a/b.txt"));

        // Its own resource is accepted.
        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca3".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![UnlockChoice {
                id: "u1".into(),
                resource: "/tmp/a/b.txt".into(),
            }],
        })
        .unwrap();
        assert_eq!(out.reply_items[0].resource.as_deref(), Some("/tmp/a/b.txt"));

        // A wider ancestor (a valid list entry for a fresh item) is refused.
        let tx2 = make_session(ws.path(), "sunca4");
        seed_unlock(&tx2, make_unlock_item("u1", "write", "/tmp/a/b.txt"));
        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca4".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![UnlockChoice {
                id: "u1".into(),
                resource: "/tmp".into(),
            }],
        })
        .unwrap_err();
        assert!(matches!(
            coded_error::downcast_ref::<OpError>(&err),
            Some(OpError::Invalid(_))
        ));
    }

    #[test]
    fn an_unmatched_unlock_choice_is_refused() {
        // A choice whose id matches no pending item was skipped silently
        // (after a request was replaced between two reads it would grant the
        // new item at its exact resource). It is now refused.
        let ws = ws();
        let tx = make_session(ws.path(), "sunc09");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a.txt"));

        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunc09".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![UnlockChoice {
                id: "nope".into(),
                resource: "/tmp".into(),
            }],
        })
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::NotFound(_))
            ),
            "got {err:?}"
        );
        let msg = format!("{err}");
        assert!(msg.contains("'nope'"), "{msg}");
        // No SandboxUnlockReply was written.
        assert_eq!(read_events(&tx).map(|e| e.len()).unwrap_or(0), 1);
    }

    #[test]
    fn a_multi_item_pause_refuses_a_wider_resource() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunca5");
        let body = gait_state::proto::events::sandbox_unlock(&[
            make_unlock_item_with_resources(
                "u1",
                "write",
                "/tmp/a/b.txt",
                vec!["/tmp".into(), "/tmp/a".into(), "/tmp/a/b.txt".into()],
            ),
            make_unlock_item("u2", "read", "/etc/hosts"),
        ]);
        wire::append(&tx, body).unwrap();

        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca5".to_string(),
            scope: GrantScope::Once,
            agent: None,
            choices: vec![UnlockChoice {
                id: "u1".into(),
                resource: "/tmp/a".into(),
            }],
        })
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Invalid(_))
            ),
            "got {err:?}"
        );
        let msg = format!("{err}");
        assert!(
            msg.contains("exact only"),
            "the refusal must name the exact-only rule, got {msg}"
        );
    }

    #[test]
    fn a_global_grant_persists_the_chosen_resource() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunca6");
        seed_unlock(
            &tx,
            make_unlock_item_with_resources(
                "u1",
                "write",
                "/tmp/a/b.txt",
                vec!["/tmp".into(), "/tmp/a".into(), "/tmp/a/b.txt".into()],
            ),
        );

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca6".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![UnlockChoice {
                id: "u1".into(),
                resource: "/tmp/a".into(),
            }],
        })
        .unwrap();
        assert_eq!(out.persisted_grants, 1);
        assert_eq!(out.persisted, vec!["u1".to_string()]);
        let sb = reload_config(ws.path()).sandbox;
        assert!(
            sb.writable.iter().any(|p| p == "/tmp/a"),
            "the chosen entry must be persisted, got {:?}",
            sb.writable
        );
    }

    #[test]
    fn persisted_names_the_items_that_were_written() {
        let ws = ws();
        let tx = make_session(ws.path(), "sunca7");
        let body = gait_state::proto::events::sandbox_unlock(&[
            make_unlock_item("u1", "write", "/tmp/a.txt"),
            make_unlock_item("u2", "read", "/etc/hosts"),
        ]);
        wire::append(&tx, body).unwrap();

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca7".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        assert_eq!(out.persisted, vec!["u1".to_string(), "u2".to_string()]);
        assert_eq!(out.persisted_grants, out.persisted.len());
    }

    fn two_item_unlock(ws: &Path, id: &str) -> std::path::PathBuf {
        let tx = make_session(ws, id);
        let body = gait_state::proto::events::sandbox_unlock(&[
            make_unlock_item("u1", "write", "/tmp/a.txt"),
            make_unlock_item("u2", "read", "/etc/hosts"),
        ]);
        wire::append(&tx, body).unwrap();
        tx
    }

    fn reply_resources(tx: &Path) -> Vec<(String, String)> {
        let events = gait_state::session::log::read_events(tx).unwrap();
        let reply = events
            .iter()
            .rev()
            .find_map(|e| match &e.body {
                Some(gait_state::proto::gait::log::v1::event::Body::Payload(p)) => match &p.kind {
                    Some(gait_state::proto::gait::log::v1::payload::Kind::SandboxUnlockReply(
                        r,
                    )) => Some(r.clone()),
                    _ => None,
                },
                _ => None,
            })
            .expect("a reply was written");
        reply
            .items
            .iter()
            .map(|i| (i.id.clone(), i.resource.clone().unwrap_or_default()))
            .collect()
    }

    #[test]
    fn choosing_only_the_second_item_keeps_each_resource_on_its_own_item() {
        let ws = ws();
        let tx = two_item_unlock(ws.path(), "sunca8");
        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca8".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![UnlockChoice {
                id: "u2".into(),
                resource: "/etc/hosts".into(),
            }],
        })
        .unwrap();
        assert_eq!(
            reply_resources(&tx),
            vec![
                ("u1".to_string(), "/tmp/a.txt".to_string()),
                ("u2".to_string(), "/etc/hosts".to_string()),
            ]
        );
        assert_eq!(out.persisted, vec!["u1".to_string(), "u2".to_string()]);
        let sb = reload_config(ws.path()).sandbox;
        assert!(
            sb.writable.iter().any(|p| p == "/tmp/a.txt"),
            "{:?}",
            sb.writable
        );
        assert!(
            !sb.writable.iter().any(|p| p == "/etc/hosts"),
            "{:?}",
            sb.writable
        );
        assert!(
            sb.readable.iter().any(|p| p == "/etc/hosts"),
            "{:?}",
            sb.readable
        );
        assert!(
            !sb.readable.iter().any(|p| p == "/tmp/a.txt"),
            "{:?}",
            sb.readable
        );
    }

    #[test]
    fn choices_given_out_of_order_still_land_on_their_own_items() {
        let ws = ws();
        let tx = two_item_unlock(ws.path(), "sunca9");
        unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca9".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![
                UnlockChoice {
                    id: "u2".into(),
                    resource: "/etc/hosts".into(),
                },
                UnlockChoice {
                    id: "u1".into(),
                    resource: "/tmp/a.txt".into(),
                },
            ],
        })
        .unwrap();
        assert_eq!(
            reply_resources(&tx),
            vec![
                ("u1".to_string(), "/tmp/a.txt".to_string()),
                ("u2".to_string(), "/etc/hosts".to_string()),
            ]
        );
        let sb = reload_config(ws.path()).sandbox;
        assert!(
            sb.writable.iter().any(|p| p == "/tmp/a.txt"),
            "{:?}",
            sb.writable
        );
        assert!(
            !sb.writable.iter().any(|p| p == "/etc/hosts"),
            "{:?}",
            sb.writable
        );
    }

    #[test]
    fn two_choices_for_one_unlock_item_are_refused() {
        let ws = ws();
        let tx = two_item_unlock(ws.path(), "sunca10");
        let before = read_events(&tx).unwrap().len();
        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "sunca10".to_string(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![
                UnlockChoice {
                    id: "u1".into(),
                    resource: "/tmp/a.txt".into(),
                },
                UnlockChoice {
                    id: "u1".into(),
                    resource: "/tmp/a.txt".into(),
                },
            ],
        })
        .unwrap_err();
        assert!(format!("{err}").contains("'u1'"), "{err}");
        assert_eq!(read_events(&tx).unwrap().len(), before);
    }
}

#[cfg(all(test, feature = "telemetry"))]
mod telemetry_tests {
    use super::*;
    use gait_events::gait::events::v1 as ev;
    use gait_state::proto::gait::log::v1 as pb;
    use gait_state::proto::wire;
    use gait_state::session::log::read_events;
    use tempfile::TempDir;

    fn ws() -> TempDir {
        let ws = TempDir::new().unwrap();
        std::fs::write(
            ws.path().join("gait.jsonc"),
            r#"{
  "allow": ["read"],
  "sandbox": { "on": true, "readable": [], "writable": [], "network": false }
}
"#,
        )
        .unwrap();
        ws
    }

    fn session(ws: &Path, id: &str) -> std::path::PathBuf {
        let tx = gait_state::session::live::log_path(ws, id);
        std::fs::create_dir_all(tx.parent().unwrap()).unwrap();
        tx
    }

    fn perm_item(id: &str) -> pb::PermissionItem {
        pb::PermissionItem {
            id: id.into(),
            tool_name: "shell".into(),
            cmd: "ls".into(),
            patterns: vec!["ls".into()],
            reason: String::new(),
            preview: None,
            tool_args: None,
        }
    }

    fn seed_permission(tx: &Path, id: &str) {
        wire::append(tx, gait_state::proto::events::permissions(&[perm_item(id)])).unwrap();
    }

    fn last_id(tx: &Path) -> String {
        read_events(tx).unwrap().last().unwrap().id.clone()
    }

    fn unique(prefix: &str) -> String {
        format!("{prefix}-{}", std::process::id())
    }

    #[test]
    fn allow_emits_permission_decided_after_the_reply_is_written() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let ws = ws();
        let sid = unique("pdallow");
        let tx = session(ws.path(), &sid);
        seed_permission(&tx, "p1");
        allow(
            ws.path(),
            &sid,
            AllowParams {
                scope: GrantScope::Session,
                pattern: None,
            },
        )
        .unwrap();
        let event =
            capture.single_event_where::<ev::PermissionDecided>(|e| e.gait_session_id == sid);
        assert_eq!(event.decision, ev::PermissionDecision::Allow as i32);
        assert_eq!(event.scope, ev::GrantScope::Session as i32);
        assert_eq!(event.item_count, 1);
        assert!(!event.persisted);
        assert_eq!(event.source_record_id, last_id(&tx));
    }

    #[test]
    fn deny_emits_permission_decided_deny() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let ws = ws();
        let sid = unique("pddeny");
        let tx = session(ws.path(), &sid);
        seed_permission(&tx, "p1");
        deny(ws.path(), &sid).unwrap();
        let event =
            capture.single_event_where::<ev::PermissionDecided>(|e| e.gait_session_id == sid);
        assert_eq!(event.decision, ev::PermissionDecision::Deny as i32);
        assert_eq!(event.scope, ev::GrantScope::Unspecified as i32);
        assert!(!event.persisted);
        assert_eq!(event.source_record_id, last_id(&tx));
    }

    #[test]
    fn reply_for_items_emits_permission_decided() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let ws = ws();
        let sid = unique("pdreply");
        let tx = session(ws.path(), &sid);
        seed_permission(&tx, "p1");
        reply_for_items(
            ws.path(),
            &sid,
            vec![perm_item("p1")],
            vec![ItemChoice {
                id: "p1".into(),
                decision: pb::Decision::Allow,
                scope: GrantScope::Global,
                pattern: Some("ls".into()),
            }],
        )
        .unwrap();
        let event =
            capture.single_event_where::<ev::PermissionDecided>(|e| e.gait_session_id == sid);
        assert_eq!(event.decision, ev::PermissionDecision::Allow as i32);
        assert_eq!(event.scope, ev::GrantScope::Global as i32);
        assert_eq!(event.item_count, 1);
        assert!(event.persisted);
        assert_eq!(event.source_record_id, last_id(&tx));
    }

    #[test]
    fn unlock_global_emits_persisted_true() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let ws = ws();
        let sid = unique("pdunlock");
        let tx = session(ws.path(), &sid);
        wire::append(
            &tx,
            gait_state::proto::events::sandbox_unlock(&[pb::SandboxUnlockItem {
                id: "u1".into(),
                tool_name: "write".into(),
                resource: "/tmp/a.txt".into(),
                dimension: "write".into(),
                preview: None,
                config_key: None,
                config_value: None,
                resources: vec![],
            }]),
        )
        .unwrap();
        unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: sid.clone(),
            scope: GrantScope::Global,
            agent: None,
            choices: vec![],
        })
        .unwrap();
        let event =
            capture.single_event_where::<ev::PermissionDecided>(|e| e.gait_session_id == sid);
        assert_eq!(event.decision, ev::PermissionDecision::SandboxUnlock as i32);
        assert_eq!(event.scope, ev::GrantScope::Global as i32);
        assert!(event.persisted);
        assert_eq!(event.source_record_id, last_id(&tx));
    }

    #[test]
    fn failed_allow_emits_nothing() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let ws = ws();
        let sid = unique("pdfail");
        let _tx = session(ws.path(), &sid);
        allow(
            ws.path(),
            &sid,
            AllowParams {
                scope: GrantScope::Once,
                pattern: None,
            },
        )
        .unwrap_err();
        let events = capture.events_where::<ev::PermissionDecided>(|e| e.gait_session_id == sid);
        assert!(events.is_empty());
    }
}

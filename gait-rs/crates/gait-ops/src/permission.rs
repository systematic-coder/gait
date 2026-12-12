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
    use gait_state::permissions::{
        compute_allow_decisions, AllowParams as CoreAllowParams, AllowScope as CoreAllowScope,
    };
    use gait_state::session::log::{session_state, write_permissions_reply, SessionState};

    let core_scope = match params.scope {
        GrantScope::Global => CoreAllowScope::Global,
        GrantScope::Mode => CoreAllowScope::Mode,
        GrantScope::Session => CoreAllowScope::Session,
        GrantScope::Once => CoreAllowScope::Once,
        GrantScope::Agent => {
            return Err(coded_error::into_anyhow(OpError::Invalid(
                "scope 'agent' is not supported for allow; use --scope mode".to_string(),
            )));
        }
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
    reply_for_items(gait_dir, session_id, items, choices)
}

/// Write a permission reply for a request which is known by the caller to be
/// pending. This is the adapter seam for runners that observe a permission
/// event in a live brain stream before terminal bookkeeping is appended to the
/// log. `reply` deliberately keeps its stricter `session_state` check for the
/// ordinary CLI/API path; ACP supplies the request it just presented to its
/// client and therefore must not lose it merely because a `RunComplete` event
/// followed the pause event.
pub fn reply_for_items(
    gait_dir: &Path,
    session_id: &str,
    items: Vec<pb::PermissionItem>,
    choices: Vec<ItemChoice>,
) -> anyhow::Result<ReplyOutcome> {
    use gait_state::permissions::{save_choice, PermissionChoice};
    use gait_state::session::log::write_permissions_reply;

    let tx_path = gait_state::session::live::log_path(gait_dir, session_id);
    let pending: std::collections::HashSet<&str> = items.iter().map(|it| it.id.as_str()).collect();
    let answered: std::collections::HashSet<&str> = choices.iter().map(|c| c.id.as_str()).collect();

    // Reject unknown ids first: a choice naming no pending item is always a
    // caller error, and must be diagnosed *before* the completeness check —
    // otherwise a single mistargeted choice would be misreported as "incomplete"
    // (it leaves the real pending item unanswered too).
    for c in &choices {
        if !pending.contains(c.id.as_str()) {
            return Err(coded_error::into_anyhow(OpError::NotFound(format!(
                "no pending permission item '{}' for session {session_id}",
                c.id
            ))));
        }
    }

    // Completeness: every unique pending id must be answered. An omitted id is
    // permanently unanswerable (session_state flips to Idle after this reply) and
    // silently denied at resume — reject rather than half-answer.
    for it in &items {
        if !answered.contains(it.id.as_str()) {
            return Err(coded_error::into_anyhow(OpError::Invalid(format!(
                "incomplete reply: pending item '{}' for session {session_id} was not answered",
                it.id
            ))));
        }
    }

    let mut reply_items: Vec<pb::PermissionsReplyItem> = Vec::with_capacity(choices.len());
    for c in &choices {
        let item = if c.decision == pb::Decision::Allow {
            let Some(pattern) = c.pattern.clone() else {
                return Err(coded_error::into_anyhow(OpError::Invalid(format!(
                    "allow choice for item '{}' is missing a pattern",
                    c.id
                ))));
            };
            let mode_name = resolve_active_mode_name(gait_dir, session_id);
            let (choice, scope_tag) = match c.scope {
                GrantScope::Global => {
                    (PermissionChoice::Global(pattern.clone()), pb::Scope::Global)
                }
                GrantScope::Mode => (PermissionChoice::Mode(pattern.clone()), pb::Scope::Mode),
                GrantScope::Session => (
                    PermissionChoice::Session(pattern.clone()),
                    pb::Scope::Session,
                ),
                GrantScope::Once => (PermissionChoice::Once(pattern.clone()), pb::Scope::Once),
                GrantScope::Agent => {
                    return Err(coded_error::into_anyhow(OpError::Invalid(
                        "scope 'agent' is not supported for reply/allow; use 'mode'".to_string(),
                    )));
                }
            };
            save_choice(&choice, gait_dir, session_id, mode_name.as_deref())?;
            pb::PermissionsReplyItem {
                id: c.id.clone(),
                decision: pb::Decision::Allow as i32,
                text: Some(pattern),
                scope: scope_tag as i32,
            }
        } else if c.scope == GrantScope::Session {
            // Mirrors the Allow/Session branch above: requires a pattern,
            // persists via save_choice (log-only, see DenySession's doc
            // comment), and carries the pattern in `text` so the
            // ActivePermissions fold picks it up into `deny_session`.
            let Some(pattern) = c.pattern.clone() else {
                return Err(coded_error::into_anyhow(OpError::Invalid(format!(
                    "session-scoped deny choice for item '{}' is missing a pattern",
                    c.id
                ))));
            };
            save_choice(
                &PermissionChoice::DenySession(pattern.clone()),
                gait_dir,
                session_id,
                None,
            )?;
            pb::PermissionsReplyItem {
                id: c.id.clone(),
                decision: pb::Decision::Deny as i32,
                text: Some(pattern),
                scope: pb::Scope::Session as i32,
            }
        } else {
            // Plain "reject once" — no persistence, matches today's behavior.
            pb::PermissionsReplyItem {
                id: c.id.clone(),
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
    /// How far up the directory tree the grant extends. `Exact` (default)
    /// keeps the item's resource; `Parent`/`Grandparent` step one/two
    /// directories up. Non-path resources (e.g. `(shell)`) only allow
    /// `Exact`. When the widened path differs from the logged resource it
    /// travels via `SandboxUnlockReplyItem.resource` (and through the
    /// Global/Agent grant persistence); the logged item is never rewritten.
    pub width: Width,
}

/// How far a grant extends up the directory tree from the item's resource.
///
/// A pending unlock may hold several items, but the user answers once: the
/// one chosen width applies to every item in the pause (a resource that cannot
/// be widened, such as `(shell)`, rejects any width other than `Exact`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Width {
    /// The item's resource itself.
    #[default]
    Exact,
    /// One directory above the resource.
    Parent,
    /// Two directories above the resource.
    Grandparent,
}

impl Width {
    /// How many directories this width steps up from the resource.
    fn levels(self) -> u32 {
        match self {
            Width::Exact => 0,
            Width::Parent => 1,
            Width::Grandparent => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Width::Exact => "exact",
            Width::Parent => "parent",
            Width::Grandparent => "grandparent",
        }
    }
}

/// The widest path a width may reach: the home directory's parent, or the
/// filesystem root when the home directory is unknown.
fn widen_ceiling() -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    match home.as_deref().and_then(Path::parent) {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("/"),
    }
}

/// Whether `candidate` is at or above `ceiling` (the ceiling is an ancestor of
/// it or is the same path), or is the filesystem root — none of those are ever
/// offered as a width.
fn is_above_ceiling(candidate: &Path, ceiling: &Path) -> bool {
    candidate == Path::new("/") || ceiling.starts_with(candidate)
}

/// Step a path up `levels` directories, or `None` when it cannot go that far
/// up without reaching the filesystem root or above the home directory's
/// parent (a path like `/x.txt` has no meaningful parent to offer).
fn widen_path(resource: &str, levels: u32) -> Option<String> {
    let ceiling = widen_ceiling();
    let mut p = PathBuf::from(resource);
    for _ in 0..levels {
        let parent = p.parent()?;
        // Stop at the filesystem root (no meaningful grant above it) and at
        // the home directory's parent (granting the whole home parent is
        // never a width we offer).
        if parent.as_os_str().is_empty() || is_above_ceiling(parent, &ceiling) {
            return None;
        }
        p = parent.to_path_buf();
    }
    Some(p.to_string_lossy().into_owned())
}

/// The resource this unlock item grants at each width, from `Exact` outward.
/// Deduplicated (a top-level path's parent is the root and is dropped), 1 to
/// 3 entries, never above the filesystem root or the home directory's parent.
/// A non-path resource (e.g. `(shell)`) yields only itself.
pub fn width_options(item: &gait_state::proto::gait::log::v1::SandboxUnlockItem) -> Vec<String> {
    let mut out = vec![item.resource.clone()];
    for levels in [1u32, 2] {
        if let Some(w) = widen_path(&item.resource, levels) {
            if !out.contains(&w) {
                out.push(w);
            }
        }
    }
    out
}

/// The widened resource for `item` at `width`, or an error when a
/// non-path resource (e.g. `(shell)`) is widened.
pub fn item_resource_at_width(
    item: &gait_state::proto::gait::log::v1::SandboxUnlockItem,
    width: Width,
) -> anyhow::Result<String> {
    let levels = width.levels();
    if levels == 0 {
        return Ok(item.resource.clone());
    }
    widen_path(&item.resource, levels).ok_or_else(|| {
        coded_error::into_anyhow(OpError::Invalid(format!(
            "resource {:?} cannot be widened to {} width (only 'exact' is valid for it)",
            item.resource,
            width.name()
        )))
    })
}

/// Outcome returned by [`unlock`]. Carries the reply items, the count of
/// grants persisted to config/frontmatter (0 for once/session), and any
/// non-fatal warnings the persistence step emitted.
#[derive(Debug)]
pub struct UnlockOutcome {
    pub reply_items: Vec<gait_state::proto::gait::log::v1::SandboxUnlockReplyItem>,
    pub persisted_grants: usize,
    pub warnings: Vec<String>,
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
            warnings: Vec::new(),
        });
    }

    // Resolve the width per item up front so a non-widenable resource
    // (e.g. `(shell)`) is rejected before any state is written.
    let mut widened: Vec<(usize, String)> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let r = item_resource_at_width(item, params.width)?;
        if r != item.resource {
            widened.push((i, r));
        }
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut persisted_grants: usize = 0;

    // Persist the widened resource for Global/Agent grants.
    let granted_items: Vec<gait_state::proto::gait::log::v1::SandboxUnlockItem> = items
        .iter()
        .enumerate()
        .map(|(i, it)| match widened.iter().find(|(wi, _)| *wi == i) {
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
            persisted_grants = persist_grant_items(&granted_items, &params.gait_dir, &mut warnings);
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
                    persisted_grants = persist_grant_items(&granted_items, parent, &mut warnings);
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
        .enumerate()
        .map(|(i, it)| {
            let resource = widened
                .iter()
                .find(|(wi, _)| *wi == i)
                .map(|(_, r)| r.clone());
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
        persisted_grants > 0,
    );

    Ok(UnlockOutcome {
        reply_items,
        persisted_grants,
        warnings,
    })
}

/// Route a list of `SandboxUnlockItem`s through `SandboxGrant`. Each item's
/// `dimension` is mapped to a `SandboxGrant` arm and persisted via
/// `SandboxGrant::apply(target_dir, resource)`. Failures and unknown
/// dimensions are captured as warnings on the supplied buffer instead of
/// printed (Wall 1). Returns the number of grants successfully persisted.
fn persist_grant_items(
    items: &[gait_state::proto::gait::log::v1::SandboxUnlockItem],
    target_dir: &Path,
    warnings: &mut Vec<String>,
) -> usize {
    use gait_state::sandbox_grant::SandboxGrant;

    let mut ok = 0;
    for item in items {
        match SandboxGrant::from_dimension(&item.dimension) {
            Some(g) => {
                if let Err(e) = g.apply(target_dir, &item.resource) {
                    warnings.push(format!("could not persist grant to config: {e}"));
                } else {
                    ok += 1;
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
        gait_state::proto::gait::log::v1::SandboxUnlockItem {
            id: id.into(),
            tool_name: "write".into(),
            resource: resource.into(),
            dimension: dimension.into(),
            preview: None,
            config_key: None,
            config_value: None,
                resources: vec![],
        }
    }

    // -- width --

    #[test]
    fn exact_width_keeps_the_resource() {
        let ws = ws();
        let tx = make_session(ws.path(), "suncw1");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a/b.txt"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "suncw1".to_string(),
            scope: GrantScope::Once,
            agent: None,
            width: Width::Exact,
        })
        .unwrap();
        assert_eq!(out.reply_items.len(), 1);
        assert_eq!(
            out.reply_items[0].resource, None,
            "exact width carries no rewrite"
        );
    }

    #[test]
    fn parent_width_rewrites_a_path_to_its_directory() {
        let ws = ws();
        let tx = make_session(ws.path(), "suncw2");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a/b.txt"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "suncw2".to_string(),
            scope: GrantScope::Once,
            agent: None,
            width: Width::Parent,
        })
        .unwrap();
        assert_eq!(
            out.reply_items[0].resource.as_deref(),
            Some("/tmp/a"),
            "the reply must carry the widened path"
        );
    }

    #[test]
    fn a_shell_resource_only_allows_exact_width() {
        let ws = ws();
        let tx = make_session(ws.path(), "suncw3");
        seed_unlock(&tx, make_unlock_item("u1", "write", "(shell)"));

        let err = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "suncw3".to_string(),
            scope: GrantScope::Once,
            agent: None,
            width: Width::Parent,
        })
        .unwrap_err();
        assert!(
            matches!(
                coded_error::downcast_ref::<OpError>(&err),
                Some(OpError::Invalid(_))
            ),
            "got {err:?}"
        );
        // Exact still works for a shell resource.
        let tx2 = make_session(ws.path(), "suncw4");
        seed_unlock(&tx2, make_unlock_item("u1", "write", "(shell)"));
        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "suncw4".to_string(),
            scope: GrantScope::Once,
            agent: None,
            width: Width::Exact,
        })
        .unwrap();
        assert_eq!(out.reply_items[0].resource, None);
    }

    #[test]
    fn a_global_choice_persists_the_widened_path_to_config() {
        let ws = ws();
        let tx = make_session(ws.path(), "suncw5");
        seed_unlock(&tx, make_unlock_item("u1", "write", "/tmp/a/b.txt"));

        let out = unlock(UnlockParams {
            gait_dir: ws.path().to_path_buf(),
            session_id: "suncw5".to_string(),
            scope: GrantScope::Global,
            agent: None,
            width: Width::Parent,
        })
        .unwrap();
        assert_eq!(out.persisted_grants, 1);
        let sb = reload_config(ws.path()).sandbox;
        assert!(
            sb.writable.iter().any(|p| p == "/tmp/a"),
            "the widened directory must be persisted, got {:?}",
            sb.writable
        );
    }

    #[test]
    fn width_options_are_deduplicated_and_bounded() {
        let item = make_unlock_item("u1", "write", "/tmp/a/b.txt");
        assert_eq!(
            width_options(&item),
            vec![
                "/tmp/a/b.txt".to_string(),
                "/tmp/a".to_string(),
                "/tmp".to_string()
            ]
        );
        // A top-level path stops before the filesystem root.
        let root_item = make_unlock_item("u2", "write", "/x.txt");
        assert_eq!(width_options(&root_item), vec!["/x.txt".to_string()]);
        // A non-path resource yields only itself.
        let shell_item = make_unlock_item("u3", "write", "(shell)");
        assert_eq!(width_options(&shell_item), vec!["(shell)".to_string()]);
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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
            width: Width::Exact,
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

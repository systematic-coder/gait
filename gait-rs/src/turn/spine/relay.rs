//! The relay loop: `relay_brain_turn` spawns a `gait __brain` subprocess for
//! one turn and dispatches its Nerve signals until the turn ends, then hands
//! off to `lifecycle::teardown`.

use std::path::Path;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::config::SandboxConfig;
use crate::port::output::TurnSink;
use crate::proto::events::CancelCause;
use crate::proto::gait::sandbox::v1::{signal, Notify};
use crate::tools::spawn_agent::wall_clock_secs;
use crate::turn::nerve;
use crate::turn::DiagnosticSink;

use super::checkpoint_enrich::enrich_checkpoint;
use super::handlers::{self, tool::run_tool_as_spine, TurnCtx};
use super::lifecycle::{self, brain_argv, ProfileInputs, TurnMode};
use super::preview::enrich_permissions_preview;
use super::watchdog::{SpinePhase, Watchdog};

fn attribute_cancellation(
    evt: &mut crate::proto::gait::log::v1::Event,
    cause: Option<CancelCause>,
) {
    let Some(cause) = cause else { return };
    let Some(crate::proto::gait::log::v1::event::Body::Payload(payload)) = evt.body.as_mut() else {
        return;
    };
    let Some(crate::proto::gait::log::v1::payload::Kind::CancellationSignal(signal)) =
        payload.kind.as_mut()
    else {
        return;
    };
    if *signal == Default::default() {
        if let crate::proto::gait::log::v1::event::Body::Payload(new_payload) =
            crate::proto::events::cancellation_signal(Some(&cause))
        {
            payload.kind = new_payload.kind;
        }
    }
}

fn is_cancellation_signal(evt: &crate::proto::gait::log::v1::Event) -> bool {
    matches!(
        evt.body.as_ref(),
        Some(crate::proto::gait::log::v1::event::Body::Payload(payload))
            if matches!(
                payload.kind.as_ref(),
                Some(crate::proto::gait::log::v1::payload::Kind::CancellationSignal(_))
            )
    )
}

#[cfg(feature = "telemetry")]
fn turn_outcome(
    outcome: crate::proto::gait::sandbox::v1::FinalizedTurnOutcome,
) -> gait_events::gait::events::v1::TurnOutcome {
    use crate::proto::gait::sandbox::v1::FinalizedTurnOutcome as F;
    use gait_events::gait::events::v1::TurnOutcome as T;
    match outcome {
        F::Unspecified => T::Unspecified,
        F::TextDone | F::StructuredDone => T::Done,
        F::Clarify => T::Clarify,
        F::Inform => T::Inform,
        F::Permissions => T::Permissions,
        F::SandboxUnlock => T::SandboxUnlock,
        F::Cancelled => T::Cancelled,
        F::Failed => T::Failed,
    }
}

#[cfg(feature = "telemetry")]
pub(crate) fn notify_outcome(
    outcome: &crate::session::completion::NotifyOutcome,
) -> gait_events::gait::events::v1::NotifyOutcome {
    use gait_events::gait::events::v1::NotifyOutcome as N;
    match outcome {
        crate::session::completion::NotifyOutcome::Woke(_) => N::Woke,
        crate::session::completion::NotifyOutcome::ParentBusy => N::Busy,
        crate::session::completion::NotifyOutcome::AlreadySurfaced => N::AlreadySurfaced,
        crate::session::completion::NotifyOutcome::NoParent => N::NoParent,
        // The event schema has no value for a notice that failed.
        crate::session::completion::NotifyOutcome::Failed(_) => N::Unspecified,
    }
}

/// One `AgentReported` per `notify_parent` call, emitted after it returns.
/// Both gait-core call sites (this relay and the harness) use it.
#[cfg(feature = "telemetry")]
pub(crate) fn emit_agent_reported(
    idempotency_key: &str,
    parent_session_id: &str,
    child_session_id: &str,
    status: &str,
    outcome: &crate::session::completion::NotifyOutcome,
) {
    concord_telemetry::event!(gait_events::gait::events::v1::AgentReported {
        source_record_id: idempotency_key.to_string(),
        parent_session_id: parent_session_id.to_string(),
        child_session_id: child_session_id.to_string(),
        status: status.to_string(),
        // Only a `Woke` outcome wrote (and signed) an event; the others wrote
        // nothing.
        signed: matches!(outcome, crate::session::completion::NotifyOutcome::Woke(_)),
        outcome: notify_outcome(outcome) as i32,
    });
}

#[cfg(feature = "telemetry")]
pub(crate) fn emit_turn_completed(
    session_id: &str,
    turn_id: &str,
    model: &str,
    turn: &crate::proto::gait::sandbox::v1::FinalizedTurn,
) {
    let outcome = crate::proto::gait::sandbox::v1::FinalizedTurnOutcome::try_from(turn.outcome)
        .unwrap_or(crate::proto::gait::sandbox::v1::FinalizedTurnOutcome::Failed);
    let elapsed_ms = turn
        .active_duration
        .as_ref()
        .map(|duration| {
            duration.seconds.max(0) as u64 * 1_000 + (duration.nanos.max(0) as u64 / 1_000_000)
        })
        .unwrap_or(0);
    let usage = turn.usage.unwrap_or_default();
    let event = gait_events::gait::events::v1::TurnCompleted {
        source_record_id: format!("{session_id}:{}", turn.started_ms),
        gait_session_id: session_id.to_owned(),
        outcome: turn_outcome(outcome) as i32,
        elapsed_ms,
        started_ms: turn.started_ms,
        input_tokens: usage.input,
        output_tokens: usage.output,
        cache_read_tokens: usage.cache_read,
        cache_write_tokens: usage.cache_write,
        model: model.to_owned(),
        turn_id: turn_id.to_owned(),
    };
    concord_telemetry::event!(event);
}

/// `PermissionRequested` for a logged permissions request; other events pass.
#[cfg(feature = "telemetry")]
pub(crate) fn note_permission_requested(
    session_id: &str,
    logged: &crate::proto::gait::log::v1::Event,
) {
    use crate::proto::gait::log::v1::{event::Body, payload::Kind};
    if let Some(Body::Payload(payload)) = logged.body.as_ref() {
        if let Some(Kind::Permissions(request)) = payload.kind.as_ref() {
            concord_telemetry::event!(gait_events::gait::events::v1::PermissionRequested {
                source_record_id: logged.id.clone(),
                gait_session_id: session_id.to_owned(),
                item_count: request.items.len() as u32,
            });
        }
    }
}

fn is_signin_credential(provider: &str, credential: &gait_auth::ResolvedCredential) -> bool {
    matches!(
        credential,
        gait_auth::ResolvedCredential::Subscription(subscription)
            if provider == gait_auth::signin::SIGNIN_PROVIDER_ID
                && subscription.method_id == gait_auth::signin::SIGNIN_METHOD_ID
    )
}

/// Prepare the credential at the spine boundary.  Sign-in credentials are
/// refreshed while the store lock is held, then reduced to the access-token
/// projection understood by the brain.
pub async fn prepare_credential_with(
    provider: &str,
    lease: Option<gait_auth::CredentialLease>,
    method: &dyn gait_auth::AuthMethod,
    store: &dyn gait_auth::store::CredentialStore,
) -> anyhow::Result<Option<gait_auth::ResolvedCredential>> {
    let Some(lease) = lease else { return Ok(None) };
    if provider == gait_auth::signin::SIGNIN_PROVIDER_ID
        && !matches!(&lease.credential,
            gait_auth::ResolvedCredential::Subscription(c)
                if c.method_id == gait_auth::signin::SIGNIN_METHOD_ID)
    {
        return Err(anyhow::anyhow!(
            "use `gait auth login --id openai-signin` for this provider"
        ));
    }
    if !is_signin_credential(provider, &lease.credential) {
        return Ok(Some(lease.credential));
    }
    let fresh = gait_ops::auth::ensure_fresh_with(method, store, provider).await?;
    let gait_auth::ResolvedCredential::Subscription(subscription) = fresh else {
        return Err(anyhow::anyhow!("sign-in returned an API key credential"));
    };
    Ok(Some(gait_auth::ResolvedCredential::Subscription(
        gait_auth::signin::brain_projection(&subscription)
            .map_err(|error| anyhow::anyhow!(error.to_string()))?,
    )))
}

/// File-backed convenience wrapper used by the turn spine.
pub async fn prepare_credential(
    provider: &str,
    lease: Option<gait_auth::CredentialLease>,
) -> anyhow::Result<Option<gait_auth::ResolvedCredential>> {
    if lease
        .as_ref()
        .is_none_or(|lease| !is_signin_credential(provider, &lease.credential))
    {
        return Ok(lease.map(|lease| lease.credential));
    }
    let method = gait_ops::auth::auth_method_for(provider)
        .ok_or_else(|| anyhow::anyhow!("no authentication method for provider"))?;
    let store = gait_state::auth_store::FileCredentialStore::resolve()
        .map_err(|error| anyhow::anyhow!(error.to_string()))?;
    prepare_credential_with(provider, lease, method.as_ref(), &store).await
}

/// Encode credential material exclusively for the private first BrainInit
/// frame. This must never be reused for events, diagnostics, or environment.
fn credential_to_wire_json(credential: &gait_auth::ResolvedCredential) -> anyhow::Result<String> {
    let value = match credential {
        gait_auth::ResolvedCredential::ApiKey(key) => serde_json::json!({
            "kind": "api_key", "secret": key,
        }),
        gait_auth::ResolvedCredential::Subscription(subscription) => serde_json::json!({
            "kind": "subscription", "credential": subscription,
        }),
    };
    serde_json::to_string(&value).map_err(Into::into)
}

/// What a [`SignalSlot`] holds: the current turn's cascade group, and whether a
/// stop was requested. A stop is sticky: it also applies to a brain that has
/// not been spawned yet, and to every later turn given the same slot.
#[derive(Default)]
pub struct StopSlot {
    pub(crate) stop_requested: bool,
    pub(crate) group: Option<std::sync::Arc<dyn crate::process::Containment>>,
}
pub type SignalSlot = std::sync::Arc<std::sync::Mutex<StopSlot>>;

fn stop_requested(signal_slot: Option<&SignalSlot>) -> bool {
    signal_slot.is_some_and(|slot| slot.lock().unwrap().stop_requested)
}

const CREDENTIAL_STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs `work` until it finishes or a stop has exceeded `grace`.
///
/// The caller must await a returned handle before its runtime ends.
async fn finish_unless_stopped<T: Send + 'static>(
    signal_slot: Option<&SignalSlot>,
    grace: std::time::Duration,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> anyhow::Result<Result<T, tokio::task::JoinHandle<T>>> {
    let Some(signal_slot) = signal_slot else {
        return Ok(Ok(work.await));
    };

    let mut task = tokio::spawn(crate::trace::in_current_span(work));
    loop {
        if stop_requested(Some(signal_slot)) {
            let refreshes = gait_auth::refresh_gate::RefreshGate::process();
            tokio::select! {
                result = &mut task => {
                    return Ok(Ok(result?));
                }
                _ = tokio::time::sleep(grace) => {
                    return Ok(Err(task));
                }
                _ = refreshes.held_drained() => {
                    // A held task never returns, so waiting out the grace only
                    // delays the record.
                    return Ok(Err(task));
                }
            }
        }
        tokio::select! {
            result = &mut task => {
                return Ok(Ok(result?));
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
    }
}

/// State owned exclusively by the relay loop. Handlers never touch it — they
/// receive `TurnCtx` and return values; only `relay_brain_turn` mutates it.
struct RelayState {
    finalized_turn: Option<crate::proto::gait::sandbox::v1::FinalizedTurn>,
    brain_failed: bool,
    /// In-flight ToolCall call_id → its originating tool and step, for orphan
    /// ToolResult synthesis at the exact same lifecycle coordinate.
    pending_calls: std::collections::HashMap<String, lifecycle::PendingCall>,
    /// call_id → tool_name for ToolResults from checkpoint-gated tools (shell/write/
    /// apply_patch), kept for the lifetime of the turn (never evicted) so a later
    /// Replace targeting that call_id can still be recognized as needing a checkpoint
    /// stamp — pending_calls itself is popped as soon as the ToolResult arrives.
    completed_mutations: std::collections::HashMap<String, String>,
    inflight: tokio::task::JoinSet<()>,
    spine_phase: SpinePhase,
    watchdog: Watchdog,
    /// Set on the first successfully-read signal of any kind. Distinguishes a
    /// brain that never got going (cold-start: pipe closes before it ever says
    /// anything — a benign empty turn, see `silent_brain_runs_to_process_exit_
    /// not_watchdog_kill`) from one that was genuinely mid-turn — pinged,
    /// called a tool, streamed a delta — and then vanished without a
    /// `Terminated` signal, which IS a failure worth surfacing.
    ever_active: bool,
}

impl RelayState {
    fn new() -> Self {
        Self {
            finalized_turn: None,
            brain_failed: false,
            pending_calls: std::collections::HashMap::new(),
            completed_mutations: std::collections::HashMap::new(),
            inflight: tokio::task::JoinSet::new(),
            spine_phase: SpinePhase::BrainPhase,
            watchdog: Watchdog::new(),
            ever_active: false,
        }
    }
}

/// One turn in the spine, inside a `gait.turn` span.
#[allow(clippy::too_many_arguments)]
pub async fn relay_brain_turn(
    gait_dir: &Path,
    codebase: &Path,
    session_id: &str,
    exe: &Path,
    sandbox_cfg: &SandboxConfig,
    config: &crate::config::GaitConfig,
    sandbox_on: bool,
    allow_intree: bool,
    auto: bool,
    max_iter: Option<usize>,
    profile_inputs: &ProfileInputs,
    sink: &mut dyn TurnSink,
    cascade_group_arg: Option<String>,
    signal_slot: Option<&SignalSlot>,
    repos: &crate::git::Repos,
    mode: &mut TurnMode,
    fs_delegate: Option<std::sync::Arc<dyn crate::embed::FsDelegate>>,
) -> anyhow::Result<crate::proto::gait::log::v1::RunResult> {
    let result = crate::trace::within(
        crate::trace::turn_span(session_id),
        relay_brain_turn_inner(
            gait_dir,
            codebase,
            session_id,
            exe,
            sandbox_cfg,
            config,
            sandbox_on,
            allow_intree,
            auto,
            max_iter,
            profile_inputs,
            sink,
            cascade_group_arg,
            signal_slot,
            repos,
            mode,
            fs_delegate,
        ),
    )
    .await;
    if let Err(error) = &result {
        if matches!(mode, TurnMode::Persistent { .. }) {
            close_unfinished_turn(gait_dir, codebase, session_id, repos, error);
        }
    }
    result
}

/// A turn that failed after it started but before it produced a result leaves
/// an unmatched `TurnStart`. Records it as a failed turn now, with the error's
/// code and class, so the log always says how a turn ended.
fn close_unfinished_turn(
    gait_dir: &Path,
    codebase: &Path,
    session_id: &str,
    repos: &crate::git::Repos,
    error: &anyhow::Error,
) {
    let git = crate::turn::SessionGit::for_session(repos, gait_dir, session_id);
    let closed = crate::turn::SessionLog::open(gait_dir, session_id).and_then(|log| {
        crate::turn::run_lifecycle::fail_open_turn(
            &log,
            &git,
            codebase,
            &crate::turn::run_lifecycle::FailureCause::early_failure(error),
        )
    });
    match closed {
        // The turn never reached its brain, so nothing else reports its end:
        // say it as a failed `TurnCompleted`, like any other failed turn.
        #[cfg(feature = "telemetry")]
        Ok(Some(started_ms)) => emit_turn_completed(
            session_id,
            &crate::trace::turn_id(session_id, started_ms),
            "",
            &crate::proto::gait::sandbox::v1::FinalizedTurn {
                outcome: crate::proto::gait::sandbox::v1::FinalizedTurnOutcome::Failed as i32,
                started_ms,
                ..Default::default()
            },
        ),
        Ok(_) => {}
        Err(failure) => {
            super::error::record(
                super::error::SpineError::LogRelayFailed(failure.into()),
                session_id,
            );
        }
    }
}

/// Finish what a lost supervisor left, before this turn reads its log.
fn reconcile_processes(gait_dir: &Path, session_id: &str, allow_intree: bool) {
    use crate::session::supervise_dir::{reconcile, with_signer};
    let done =
        with_signer(|signer| reconcile(gait_dir, signer)).and_then(|done| done.map_err(Into::into));
    let done = match done {
        Ok(done) => done,
        Err(e) => {
            crate::err_line!("[gait] reconcile: {e}");
            return;
        }
    };
    for wake in done.into_iter().filter_map(|run| run.wake) {
        // This turn is the wake of its own session.
        if wake.parent_session != session_id {
            crate::launch::spawn_wake(&wake, allow_intree);
        }
    }
}

/// Spawn `gait __brain` for one turn and relay its Nerve signals.
///
/// * `Impulse`       → `run_tool_as_spine` (spawned task) → `Feedback`
/// * `ArchiveOutput` → persist/bound an in-process tool result → `Feedback`
/// * `Append`        → `wire::append_with_id` (spine is sole log writer)
/// * `StreamForward` → `sink.item()` (REPL TUI rendering)
/// * `Terminated`    → parse `TurnResult`, `sink.end_turn()`, `sink.result()`, return
///
/// The spine is the sole gait-dir writer. Before spawning the brain, it performs
/// all startup disk writes (worktree, checkpoint, lock, SessionStart)
/// so the brain can run with `writable: []`. (session.json was dropped
/// per the design spec §2; SessionStart and the lock remain.) The brain's `run_turn` skips these
/// when `relay.is_some()`.
///
/// Returns `Ok(true)` if the brain signalled failure, `Ok(false)` on success.
#[allow(clippy::too_many_arguments)]
async fn relay_brain_turn_inner(
    gait_dir: &Path,
    codebase: &Path,
    session_id: &str,
    exe: &Path,
    sandbox_cfg: &SandboxConfig,
    config: &crate::config::GaitConfig,
    sandbox_on: bool,
    allow_intree: bool,
    auto: bool,
    max_iter: Option<usize>,
    profile_inputs: &ProfileInputs,
    sink: &mut dyn TurnSink,
    cascade_group_arg: Option<String>,
    // Optional shared slot: if provided, the established group is stored here
    // for the duration of the turn so an external signal handler can call
    // kill_all(). The caller must clear the slot after the turn completes.
    signal_slot: Option<&SignalSlot>,
    repos: &crate::git::Repos,
    mode: &mut TurnMode,
    fs_delegate: Option<std::sync::Arc<dyn crate::embed::FsDelegate>>,
) -> anyhow::Result<crate::proto::gait::log::v1::RunResult> {
    // ── Establish (or inherit) the cascade group for this turn ─────────────
    let group = crate::process::establish(cascade_group_arg);

    // Store the group in the signal slot (if provided) so SIGINT/SIGTERM can
    // reap it. Sequenced: establish → store → run → kill → caller clears.
    if let Some(slot) = signal_slot {
        slot.lock().unwrap().group = Some(Arc::clone(&group));
    }
    // The spine is the process entry for agent identity: read the identity dir once
    // here and hand the context down. A broken identity dir fails the turn.
    let identity = gait_identity::IdentityContext::from_env()?.map(Arc::new);
    // ── Build the turn context once ────────────────────────────────────────
    // The ctx carries every spine-side handle the turn needs (gait-dir,
    // codebase, session id, repos, exe, cascade group, sandbox flag). Building
    // it here means the persistence types can later be constructed from `&ctx`
    // and the relay loop can clone it cheaply into spawned tasks.
    let ctx = TurnCtx {
        gait_dir: gait_dir.to_path_buf(),
        codebase: codebase.to_path_buf(),
        session_id: session_id.to_string(),
        repos: repos.clone(),
        exe: exe.to_path_buf(),
        group: Arc::clone(&group),
        sandbox_on,
        allow_intree,
        diag: DiagnosticSink::new(gait_dir, session_id),
        identity: identity.clone(),
    };

    // Sole owner of diagnostic.jsonl writes for this turn. Built once after
    // TurnCtx so the three call sites can use `&diag` without rebuilding the
    // path. See src/turn/diag_sink.rs for the gating/terminal discipline.
    let diag = DiagnosticSink::new(gait_dir, session_id);

    // Session-scoped git handle — holds only traces+checkpoints Arcs (no codebase
    // repo), so codebase mixing is structurally impossible.
    // Session-scoped git handle — null in ephemeral mode (no worktree/checkpoint/commit).
    let git = match mode {
        TurnMode::Persistent { .. } => {
            crate::turn::SessionGit::for_session(repos, gait_dir, session_id)
        }
        TurnMode::Ephemeral { .. } => crate::turn::SessionGit::null(),
    };

    // Persistent: worktree + checkpoint init + lock + SessionStart, exactly as before.
    // Ephemeral: an in-memory log seeded with the one-off input; no FS writes at all.
    let log = match mode {
        TurnMode::Persistent { .. } => {
            git.ensure_worktree()?;
            git.checkpoint_init(codebase)?;
            reconcile_processes(gait_dir, session_id, allow_intree);
            let log = crate::turn::SessionLog::open(gait_dir, session_id)?;
            // SessionStart — write once per session (idempotent via event check).
            {
                use crate::proto::gait::log::v1::{event, payload};
                let ingestor = crate::session::Ingestor::from_session(gait_dir, session_id);
                let has_start = ingestor.events().unwrap_or_default().iter().any(|e| {
                    matches!(
                        e.body.as_ref().and_then(|b| match b {
                            event::Body::Payload(p) => p.kind.as_ref(),
                            _ => None,
                        }),
                        Some(payload::Kind::SessionStart(_))
                    )
                });
                if !has_start {
                    let codebase_hash = repos.codebase.head_hash(codebase).unwrap_or_default();
                    let dirty_files = repos.codebase.dirty_files(codebase);
                    let codebase_dirty = !dirty_files.is_empty();
                    let tx_path = log
                        .log_path()
                        .expect("persistent log has a path")
                        .to_path_buf();
                    crate::session::log::init_session(crate::session::log::InitSessionOpts {
                        log_path: tx_path,
                        id: session_id.to_string(),
                        model: String::new(),
                        codebase_hash,
                        codebase_dirty,
                        assigned_by: None,
                        codebase_path: Some(codebase.to_string_lossy().into_owned()),
                        notify_done: false,
                    })?;
                }
            }
            log
        }
        TurnMode::Ephemeral { .. } => crate::turn::SessionLog::ephemeral(Vec::new()),
    };
    let (trigger, on_durable) = match mode {
        TurnMode::Persistent {
            trigger,
            on_durable,
        } => (trigger.clone(), on_durable.take()),
        TurnMode::Ephemeral { input } => (
            input
                .iter()
                .filter_map(|event| event.body.clone())
                .map(|body| (body, None).into())
                .collect(),
            None,
        ),
    };
    let started =
        crate::turn::run_lifecycle::begin_turn(&log, &git, codebase, trigger, on_durable)?;
    // Fold the durable selected inference before provider/credential binding.
    let events = log.events();
    // Same computation teardown (lifecycle.rs) does post-turn with its own
    // `events` snapshot — here it's pre-turn, so it names *this* turn's
    // number. It cannot change mid-turn (no RunComplete for this turn has
    // been logged yet), so compute it once and reuse it for every checkpoint
    // enrichment below rather than re-reading the log per ToolResult.
    let turn_n = started.turn_index;
    let mut profile = lifecycle::build_turn_profile(gait_dir, codebase, config, profile_inputs);
    {
        use crate::session::retrace::{active_inference, active_mutations, apply_cascade};
        let mut muts = active_mutations(&events);
        apply_cascade(&mut muts, &events);
        if !profile_inputs.explicit_inference_override {
            if let Some(inference) = active_inference(&events, &muts) {
                profile.overlay_inference(&inference)?;
            }
        }
    }
    let turn_id = crate::trace::turn_id(session_id, started.started_ms);
    let model = profile.model.clone();
    crate::trace::note_turn(&turn_id, &model);
    let provider = profile
        .model
        .split_once('/')
        .map(|(provider, _)| provider)
        .unwrap_or("");
    if stop_requested(signal_slot) {
        return lifecycle::record_stopped_before_brain(
            sink, &git, codebase, session_id, &turn_id, &model, &log, &started,
        );
    }
    let credential = match crate::auth::resolve_credential_lease_result(provider) {
        Ok(lease) => {
            let provider = provider.to_owned();
            let finished = finish_unless_stopped(signal_slot, CREDENTIAL_STOP_GRACE, async move {
                prepare_credential(&provider, lease).await
            })
            .await?;
            match finished {
                Ok(credential) => Some(credential),
                Err(handle) => {
                    let stopped = lifecycle::record_stopped_before_brain(
                        sink, &git, codebase, session_id, &turn_id, &model, &log, &started,
                    );
                    // The server may already have rotated the refresh token.
                    let refreshes = gait_auth::refresh_gate::RefreshGate::process();
                    tokio::select! {
                        result = handle => {
                            if result.is_err() {
                                diag.debug(
                                    &crate::diagnostic::DiagRecord::lifecycle(
                                        session_id,
                                        crate::diagnostic::Phase::TurnBegin,
                                        crate::diagnostic::PhaseEvent::Error,
                                        "credential refresh task failed after a stop",
                                    )
                                    .to_json_line(),
                                );
                            }
                        }
                        _ = refreshes.held_drained() => {
                            // The host is exiting and holds this refresh; it is saved,
                            // and the task never returns.
                        }
                    }
                    return stopped;
                }
            }
        }
        // The auth method's own code, not the store's wrapper around it.
        Err(gait_state::auth::AuthError::Source(error)) => {
            Some(Err(coded_error::into_anyhow(error)))
        }
        Err(error) => Some(Err(coded_error::into_anyhow(error))),
    };
    let credential = match credential {
        Some(credential) if !stop_requested(signal_slot) => credential?,
        _ => {
            return lifecycle::record_stopped_before_brain(
                sink, &git, codebase, session_id, &turn_id, &model, &log, &started,
            )
        }
    };

    // ── Spawn brain (enrolled as cascade group leader) ──────────────────────
    let mut child = {
        let slot_guard = signal_slot.map(|slot| slot.lock().unwrap());
        if slot_guard.as_ref().is_some_and(|slot| slot.stop_requested) {
            drop(slot_guard);
            return lifecycle::record_stopped_before_brain(
                sink, &git, codebase, session_id, &turn_id, &model, &log, &started,
            );
        }
        use tokio::process::Command as TokioCommand;
        let brain_args = brain_argv(
            gait_dir,
            codebase,
            session_id,
            auto,
            max_iter,
            sandbox_on,
            profile_inputs,
        );
        let mut std_cmd = std::process::Command::new(exe);
        std_cmd
            .arg("__brain")
            .args(&brain_args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // The brain continues this turn's trace (TRACEPARENT/BAGGAGE).
        crate::launch::with_trace_env(&mut std_cmd);
        std_cmd.env(crate::trace::TURN_ID_ENV, &turn_id);
        // Only a spine with a stop signal slot can record a stop after the
        // brain handles SIGINT. Other spines leave the default disposition so
        // Ctrl-C terminates their brain normally.
        if signal_slot.is_some() {
            crate::process::ignore_interrupt_until_handled(&mut std_cmd);
        }
        // Set up cascade group enrollment hooks (setsid for brain = first call).
        group
            .configure_enrolled(&mut std_cmd)
            .map_err(|e| anyhow::anyhow!("failed to configure brain enrollment: {e}"))?;
        // Convert to tokio Command (keeps all pre_exec hooks) and spawn async.
        let mut tokio_cmd = TokioCommand::from(std_cmd);
        let child = tokio_cmd.spawn().map_err(|e| {
            super::error::raise(super::error::SpineError::BrainSpawnFailed(e), session_id)
        })?;
        #[cfg(feature = "telemetry")]
        concord_telemetry::event!(gait_events::gait::events::v1::BrainSpawned {
            source_record_id: format!("{session_id}:{turn_id}"),
            gait_session_id: session_id.to_owned(),
            turn_id: turn_id.clone(),
            pid: child.id().unwrap_or(0),
        });
        let rec = crate::diagnostic::DiagRecord::lifecycle(
            session_id,
            crate::diagnostic::Phase::TurnBegin,
            crate::diagnostic::PhaseEvent::Start,
            &format!(
                "brain_spawned pid={} sandbox_on={} stdout=nerve stderr=forwarded",
                child.id().unwrap_or(0),
                sandbox_on
            ),
        );
        diag.debug(&rec.to_json_line());
        // Register brain pid so group can reap it and knows its pgid.
        group.register_pid(child.id().unwrap_or(0) as i32);
        child
    };
    let brain_pid = child.id().unwrap_or(0);
    // Capture the group handle now that the brain (leader) is realized.
    let _group_handle = group.handle(); // Future: pass to blocking subagents (Plan 4).

    let child_stdin = Arc::new(Mutex::new(child.stdin.take().expect("piped stdin")));
    let child_stdout = child.stdout.take().expect("piped stdout");
    // Forward the brain's stderr to our stderr while keeping its tail for the
    // nerve-read-error diagnostic.
    let stderr_tail = super::brain_exit::StderrTail::default();
    let mut stderr_copy = child.stderr.take().map(|stderr| {
        let tail = stderr_tail.clone();
        tokio::spawn(async move {
            super::brain_exit::copy_keeping_tail(stderr, tokio::io::stderr(), &tail).await;
        })
    });
    let mut nerve_reader = nerve::NerveReader::new(child_stdout);

    // ── BrainInit: push config + full log + git so the brain reads zero disk. ──
    // The caller appended this turn's user input before relay_brain_turn, and the
    // SessionStart write above ran, so `events` is complete.
    let sent = async {
        use crate::proto::gait::sandbox::v1::{signal, BrainInit, GitStatus, Signal};
        let config_json = serde_json::to_string(config).unwrap_or_else(|_| "{}".to_string());
        let head_hash = repos.codebase.head_hash(codebase).unwrap_or_default();
        let dirty_files = repos.codebase.dirty_files(codebase);
        let profile_json = serde_json::to_string(&profile).unwrap_or_else(|_| "null".to_string());
        let processes = running_processes(gait_dir);
        let init = BrainInit {
            config_json,
            events,
            git: Some(GitStatus {
                head_hash,
                dirty_files,
            }),
            profile_json,
            processes,
            credential_json: credential
                .as_ref()
                .map(credential_to_wire_json)
                .transpose()?
                .unwrap_or_default(),
        };
        let sig = Signal {
            corr_id: 0,
            body: Some(signal::Body::BrainInit(init)),
        };
        let mut w = child_stdin.lock().await;
        nerve::write_signal(&mut *w, &sig).await?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    // A brain that died starting up explains itself on stderr: forward that first.
    if let Err(error) = sent {
        if group.stop_requested() {
            // The stop closes the brain's pipe shortly after terminating it;
            // let the read loop classify that EOF as a cancellation.
        } else {
            let brain_exit = super::brain_exit::name_early_exit(
                &mut child,
                &mut stderr_copy,
                &stderr_tail,
                &diag,
                brain_pid,
            )
            .await;
            return Err(error.context(format!(
                "the brain did not take its init (brain_exit={brain_exit})"
            )));
        }
    }

    let mut state = RelayState::new();

    sink.begin_turn();
    let mut early_exit: Option<String> = None;
    loop {
        let read = nerve_reader.read_signal();
        let timed = tokio::time::timeout(
            std::time::Duration::from_millis(state.watchdog.ping_ms()),
            read,
        )
        .await;
        let signal = match timed {
            Ok(Ok(s)) => {
                state.ever_active = true;
                state.watchdog.alive();
                s
            }
            Ok(Err(e)) => {
                // Pipe closed without a Terminated signal. If the brain never got
                // going at all (cold start — see `silent_brain_runs_to_process_
                // exit_not_watchdog_kill`), only its exit is named (`else`
                // below) and teardown closes the turn as aborted. But if
                // it was genuinely mid-turn (pinged, called a tool, streamed
                // something) and then vanished — crash, OOM-kill, any other
                // unexpected exit — that must go through emit_terminal_failure
                // (not a bare `break`) so brain_failed=true and teardown's
                // synthesize_aborted_if_missing has something to synthesize
                // from; otherwise a real failure silently vanishes as a false
                // "success".
                if group.stop_requested() {
                    let _ = super::brain_exit::name_stopped_exit(
                        &mut child,
                        &mut stderr_copy,
                        &stderr_tail,
                        &diag,
                        brain_pid,
                        state.watchdog.phase(),
                    )
                    .await;
                } else if state.ever_active {
                    let brain_exit = super::brain_exit::describe_exit(&mut child).await;
                    super::brain_exit::settle(&mut stderr_copy).await;
                    let error = e.to_string();
                    let class = if error.contains("nerve: unsupported version") {
                        "nerve_protocol_error"
                    } else if error.contains("read version")
                        || error.contains("read len")
                        || error.contains("read signal bytes")
                        || error.contains("decode Signal")
                    {
                        "nerve_read_error"
                    } else {
                        "brain_pipe_error"
                    };
                    lifecycle::emit_terminal_failure(
                        &log,
                        &diag,
                        &mut state.brain_failed,
                        state.watchdog.phase(),
                        &format!(
                            "{class} brain_pid={brain_pid} phase={:?} error={error} brain_exit={brain_exit}",
                            state.watchdog.phase()
                        ),
                        &format!(" stderr_tail={:?}", stderr_tail.text()),
                    );
                } else {
                    early_exit = Some(
                        super::brain_exit::name_early_exit(
                            &mut child,
                            &mut stderr_copy,
                            &stderr_tail,
                            &diag,
                            brain_pid,
                        )
                        .await,
                    );
                }
                break;
            }
            Err(_) => {
                // read timed out → fall through to the watchdog check
                if let Some(reason) = state.watchdog.breach(state.spine_phase) {
                    lifecycle::emit_terminal_failure(
                        &log,
                        &diag,
                        &mut state.brain_failed,
                        state.watchdog.phase(),
                        reason,
                        "",
                    );
                    let _ = group.kill_all();
                    break;
                }
                continue;
            }
        };
        let corr_id = signal.corr_id;
        match signal.body {
            Some(signal::Body::Impulse(impulse)) => {
                let caller = crate::turn::tool_failure::caller_of(impulse.output_presentation);
                let stdin_writer = Arc::clone(&child_stdin);
                if stop_requested(signal_slot) || group.stop_requested() {
                    state.inflight.spawn(async move {
                        handlers::reply_feedback(
                            stdin_writer,
                            corr_id,
                            handlers::error_feedback(handlers::STOPPING_MESSAGE, caller),
                        )
                        .await;
                    });
                } else if impulse.tool == "spawn_agent" {
                    let ctx = ctx.clone();
                    let gd = gait_dir.to_path_buf();
                    let sid = session_id.to_string();
                    // In the turn's span, so the child it starts continues this trace.
                    state
                        .inflight
                        .spawn(crate::trace::in_current_span(async move {
                            let args = handlers::agent::parse_spawn_args(&impulse);
                            let feedback =
                                handlers::agent::handle_spawn_agent(args, ctx, caller).await;
                            let feedback = handlers::output::finalize_feedback(
                                feedback,
                                &gd,
                                &sid,
                                "spawn_agent",
                                None,
                                crate::types::OutputPresentation::ModelPreview,
                                caller,
                            );
                            handlers::reply_feedback(stdin_writer, corr_id, feedback).await;
                        }));
                } else if impulse.tool == message_attestation::SEND_MESSAGE_TOOL
                    && crate::send::config().is_some()
                {
                    let ctx = ctx.clone();
                    let gd = gait_dir.to_path_buf();
                    let sid = session_id.to_string();
                    state
                        .inflight
                        .spawn(crate::trace::in_current_span(async move {
                            let input = handlers::send_message::parse_send_input(&impulse);
                            let feedback =
                                handlers::send_message::handle_send_message(input, ctx, caller)
                                    .await;
                            let feedback = handlers::output::finalize_feedback(
                                feedback,
                                &gd,
                                &sid,
                                "send_message",
                                None,
                                crate::types::OutputPresentation::ModelPreview,
                                caller,
                            );
                            handlers::reply_feedback(stdin_writer, corr_id, feedback).await;
                        }));
                } else {
                    let cfg = sandbox_cfg.clone();
                    let configured_c = handlers::tool::configured_commands(config);
                    let gd = gait_dir.to_path_buf();
                    let cb = codebase.to_path_buf();
                    let sid = session_id.to_string();
                    let exe_c = exe.to_path_buf();
                    let grp = Arc::clone(&group);
                    let del = fs_delegate.clone();
                    let span = crate::trace::tool_span(&impulse.tool, session_id, &turn_id);
                    state.inflight.spawn(crate::trace::within(span, async move {
                        let feedback = run_tool_as_spine(
                            impulse,
                            &cfg,
                            &configured_c,
                            &gd,
                            &cb,
                            &sid,
                            sandbox_on,
                            allow_intree,
                            &exe_c,
                            grp,
                            del,
                        )
                        .await;
                        crate::trace::note_tool_outcome(crate::trace::tool_outcome_code(&feedback));
                        handlers::reply_feedback(stdin_writer, corr_id, feedback).await;
                    }));
                }
            }
            Some(signal::Body::ArchiveOutput(request)) => {
                let stdin_writer = Arc::clone(&child_stdin);
                let gd = gait_dir.to_path_buf();
                let sid = session_id.to_string();
                state.inflight.spawn(async move {
                    let feedback = handlers::output::archive_output_feedback(request, &gd, &sid);
                    handlers::reply_feedback(stdin_writer, corr_id, feedback).await;
                });
            }
            Some(signal::Body::Append(append)) => {
                if let Some(mut evt) = append.event {
                    if gait_auth::refresh_gate::RefreshGate::process().is_holding()
                        && !group.stop_requested()
                        && is_cancellation_signal(&evt)
                    {
                        // The host is exiting, and this brain was signalled along with it.
                        // Its turn was not asked to stop: leave it retryable.
                        continue;
                    }
                    if group.stop_requested() {
                        attribute_cancellation(&mut evt, sink.cancel_cause());
                    }
                    // Track in-flight ToolCall / ToolResult pairs by call_id.
                    // On cancel, any remaining pending_calls are orphans that need
                    // a synthesized ToolResult so retrace reconstructs cleanly.
                    use crate::proto::gait::log::v1::{event, payload};
                    if let Some(event::Body::Payload(ref p)) = evt.body {
                        match p.kind.as_ref() {
                            Some(payload::Kind::ToolCall(tc)) => {
                                state.pending_calls.insert(
                                    tc.call_id.clone(),
                                    lifecycle::PendingCall {
                                        tool_name: tc.name.clone(),
                                        step: evt.step,
                                    },
                                );
                                if state.pending_calls.len() == 1 {
                                    state.spine_phase = SpinePhase::HandsPhase;
                                }
                            }
                            Some(payload::Kind::ToolResult(tr)) => {
                                if let Some(pending) = state.pending_calls.remove(&tr.call_id) {
                                    if matches!(
                                        pending.tool_name.as_str(),
                                        "shell" | "write" | "apply_patch"
                                    ) {
                                        state
                                            .completed_mutations
                                            .insert(tr.call_id.clone(), pending.tool_name);
                                    }
                                }
                                if state.pending_calls.is_empty() {
                                    state.spine_phase = SpinePhase::BrainPhase;
                                }
                            }
                            _ => {}
                        }
                    }
                    // Stamp a shadow-git checkpoint SHA onto ToolResults (direct or
                    // Replace-wrapped) from shell/write/apply_patch. For a direct
                    // ToolResult, pending_calls already had this call_id removed by
                    // the match arm above, but completed_mutations was just
                    // populated with it in that same arm — the `.or_else` fallback
                    // covers it. For a Replace (apply_output_filter's rewrite of an
                    // earlier ToolResult), pending_calls never had this event's
                    // call_id (a Replace carries no ToolCall/ToolResult kind of its
                    // own to trigger that bookkeeping) — only completed_mutations,
                    // populated when the original ToolResult came through earlier
                    // in the turn, has it.
                    enrich_checkpoint(
                        &mut evt,
                        |call_id| {
                            state
                                .pending_calls
                                .get(call_id)
                                .map(|pending| pending.tool_name.clone())
                                .or_else(|| state.completed_mutations.get(call_id).cloned())
                        },
                        &git,
                        codebase,
                        started.run.index,
                        turn_n,
                    );
                    enrich_permissions_preview(
                        &mut evt,
                        codebase,
                        gait_dir,
                        session_id,
                        sandbox_cfg,
                    );
                    match log.relay_event(&evt) {
                        Ok(logged) => {
                            #[cfg(feature = "telemetry")]
                            note_permission_requested(session_id, &logged);
                            #[cfg(not(feature = "telemetry"))]
                            let _ = logged;
                        }
                        Err(error) => {
                            // The transcript lost a brain-minted event. Say so; the turn
                            // goes on (the spine cannot repair the brain's event).
                            super::error::record(
                                super::error::SpineError::LogRelayFailed(error.into()),
                                session_id,
                            );
                        }
                    }
                }
            }
            Some(signal::Body::StreamForward(fwd)) => {
                if let Some(mut item) = fwd.item {
                    if let Some(crate::proto::gait::log::v1::stream_item::Item::Event(
                        ref mut evt,
                    )) = item.item
                    {
                        enrich_permissions_preview(
                            evt,
                            codebase,
                            gait_dir,
                            session_id,
                            sandbox_cfg,
                        );
                    }
                    sink.item(&item);
                }
            }
            Some(signal::Body::Terminated(t)) => {
                state.brain_failed = t.failed;
                // Brain-reported failure: the brain already appended its own Error
                // event to log.jsonl via Signal::Append before sending Terminated,
                // so we must NOT double-write the event here. We do write a
                // diagnostic record when GAIT_DEBUG is enabled.
                if t.failed {
                    #[cfg(feature = "telemetry")]
                    if let Some(turn) = t.turn.as_ref() {
                        record_terminal_failure(turn, session_id);
                        sink.failure_recorded();
                    }
                    let rec = crate::diagnostic::DiagRecord::terminal(
                        session_id,
                        state.watchdog.phase(),
                        "brain reported failure via Terminated signal",
                    );
                    diag.terminal(&rec.to_json_line());
                }
                state.finalized_turn = t.turn;
                break;
            }
            Some(signal::Body::Notify(Notify {
                target_session,
                from_session,
                status,
                summary,
                idempotency_key,
            })) => {
                // Route subagent completion through notify_parent (one-shot lock acquire,
                // dedup, write, commit, spawn_wake). Replaces the 20-retry open_retrying
                // path. ParentBusy → the live turn's per-step poll surfaces it next step.
                let c = crate::session::completion::Completion {
                    payload: crate::proto::events::agent_update(
                        from_session.clone(),
                        &status,
                        summary.clone(),
                        None,
                        idempotency_key.clone(),
                    ),
                    idempotency_key: idempotency_key.clone(),
                };
                let notify_result = crate::session::completion::notify_parent(
                    gait_dir,
                    repos,
                    &target_session,
                    &c,
                    identity.as_deref(),
                    &wall_clock_secs,
                );
                #[cfg(feature = "telemetry")]
                emit_agent_reported(
                    &idempotency_key,
                    &target_session,
                    &from_session,
                    &status,
                    &notify_result,
                );
                match notify_result {
                    crate::session::completion::NotifyOutcome::Woke(req) => {
                        crate::launch::spawn_wake(&req, allow_intree);
                    }
                    crate::session::completion::NotifyOutcome::ParentBusy => {}
                    crate::session::completion::NotifyOutcome::AlreadySurfaced => {}
                    crate::session::completion::NotifyOutcome::Failed(why) => {
                        #[allow(clippy::print_stderr)]
                        // tracked debt: as for the arm below
                        {
                            crate::err_line!(
                                "[spine] warning: notify of parent session {target_session} failed: {why}"
                            );
                        }
                    }
                    crate::session::completion::NotifyOutcome::NoParent => {
                        #[allow(clippy::print_stderr)]
                        // tracked debt: sealed-brain stderr bypasses the Nerve/event channel — see docs/superpowers/plans/2026-07-05-repl-stderr-race-fix.md
                        {
                            crate::err_line!(
                                "[spine] warning: parent session {target_session} not found for notify"
                            );
                        }
                    }
                }
                // No Feedback needed — one-way signal like Append.
            }
            Some(signal::Body::Diagnostic(diag_msg)) => {
                state.watchdog.observe(
                    crate::diagnostic::phase_from_str(&diag_msg.phase),
                    diag_msg.elapsed_ms,
                );
                diag.ping(&diag_msg.record_json);
            }
            _ => {}
        }

        // Watchdog: runs after every signal (in addition to every read-timeout).
        if let Some(reason) = state.watchdog.breach(state.spine_phase) {
            lifecycle::emit_terminal_failure(
                &log,
                &diag,
                &mut state.brain_failed,
                state.watchdog.phase(),
                reason,
                "",
            );
            let _ = group.kill_all();
            break;
        }
    }
    let result = lifecycle::teardown(
        sink,
        state.inflight,
        state.pending_calls,
        child_stdin,
        group,
        child,
        brain_pid,
        git,
        codebase,
        session_id,
        &turn_id,
        &model,
        &log,
        &started,
        state.finalized_turn,
        state.brain_failed,
        early_exit,
    )
    .await;
    super::brain_exit::settle(&mut stderr_copy).await;
    result
}

#[cfg(feature = "telemetry")]
fn record_terminal_failure(
    turn: &crate::proto::gait::sandbox::v1::FinalizedTurn,
    session_id: &str,
) {
    let err = if let Some(code) = turn.error_code.as_deref() {
        let class = turn
            .error_class
            .as_deref()
            .and_then(|value| value.parse().ok());
        coded_error::from_remote(Some(code), class, turn.message.clone())
    } else {
        // The brain sent no code: record it under the spine's own code so the
        // failure is still counted.
        coded_error::into_anyhow(super::error::SpineError::TurnFailedUncoded(
            turn.message.clone(),
        ))
    };
    concord_telemetry::error_anyhow!(&err, source = "gait.turn", gait_session_id = %session_id);
}

/// Processes to show the model in `<status>`. Only live ones: a process that has
/// died is reported once through the completion poll, and listing every dead
/// registry entry on each call only grows the prompt.
fn running_processes(
    gait_dir: &std::path::Path,
) -> Vec<crate::proto::gait::sandbox::v1::ProcessStatus> {
    use crate::session::processes::{active, is_alive};
    active(gait_dir)
        .unwrap_or_default()
        .into_iter()
        .filter(is_alive)
        .map(|r| crate::proto::gait::sandbox::v1::ProcessStatus {
            alive: true,
            name: r.name,
            pid: r.pid,
            log_path: r.log_path,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn dead_processes_are_not_listed_in_the_status() {
        let dir = tempfile::tempdir().unwrap();
        let start = crate::proto::gait::log::v1::ProcessStart {
            name: "gone".into(),
            pid: i32::MAX,
            pgid: i32::MAX,
            started_at: 1,
            cmd: "x".into(),
            cwd: "/tmp".into(),
            log_path: "/tmp/gone.log".into(),
            ..Default::default()
        };
        crate::session::processes::append_start(dir.path(), &start).unwrap();
        assert!(running_processes(dir.path()).is_empty());
    }

    use super::*;
    use crate::proto::envelope::{self, EventScope};
    use crate::proto::events;
    use crate::proto::gait::log::v1::ToolResult;

    #[tokio::test]
    async fn a_stop_does_not_wait_for_slow_work() {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(StopSlot {
            stop_requested: true,
            ..Default::default()
        }));
        let started = Instant::now();
        let result = finish_unless_stopped(Some(&slot), Duration::from_millis(100), async {
            tokio::time::sleep(Duration::from_secs(10)).await;
        })
        .await
        .unwrap();
        let Err(handle) = result else {
            panic!("slow work was not abandoned after the grace period");
        };
        assert!(started.elapsed() < Duration::from_secs(2));
        handle.abort();
    }

    #[tokio::test]
    async fn abandoned_work_can_be_awaited_to_the_end() {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(StopSlot {
            stop_requested: true,
            ..Default::default()
        }));
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let work_finished = std::sync::Arc::clone(&finished);
        let result = finish_unless_stopped(Some(&slot), Duration::from_millis(100), async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            work_finished.store(true, Ordering::SeqCst);
            7
        })
        .await
        .unwrap();
        let Err(handle) = result else {
            panic!("work was not abandoned after the grace period");
        };
        assert_eq!(handle.await.unwrap(), 7);
        assert!(finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn work_that_finishes_within_the_grace_is_returned() {
        let slot = std::sync::Arc::new(std::sync::Mutex::new(StopSlot::default()));
        let stop_slot = std::sync::Arc::clone(&slot);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_slot.lock().unwrap().stop_requested = true;
        });
        let result = finish_unless_stopped(Some(&slot), Duration::from_secs(5), async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            42
        })
        .await
        .unwrap();
        assert!(matches!(result, Ok(42)));
    }

    #[tokio::test]
    async fn work_without_a_slot_is_awaited() {
        let result = finish_unless_stopped(None, Duration::from_millis(1), async {
            tokio::time::sleep(Duration::from_millis(25)).await;
            42
        })
        .await
        .unwrap();
        assert!(matches!(result, Ok(42)));
    }

    fn cancellation_event(
        signal: crate::proto::gait::log::v1::CancellationSignal,
    ) -> crate::proto::gait::log::v1::Event {
        envelope::mint(
            crate::proto::gait::log::v1::event::Body::Payload(
                crate::proto::gait::log::v1::Payload {
                    kind: Some(
                        crate::proto::gait::log::v1::payload::Kind::CancellationSignal(signal),
                    ),
                },
            ),
            None,
            EventScope::Session,
        )
    }

    fn cancel_cause() -> CancelCause {
        CancelCause {
            kind: crate::proto::gait::log::v1::CancelActorKind::Orchestrator,
            id: "svc".into(),
            reason: Some("why".into()),
        }
    }

    #[test]
    fn attribute_cancellation_default_signal_gets_cause() {
        let mut event = cancellation_event(Default::default());
        attribute_cancellation(&mut event, Some(cancel_cause()));
        assert_eq!(
            crate::turn::event_kind(&event),
            crate::turn::event_kind(&cancellation_event(
                match events::cancellation_signal(Some(&cancel_cause())) {
                    crate::proto::gait::log::v1::event::Body::Payload(payload) => {
                        match payload.kind.unwrap() {
                            crate::proto::gait::log::v1::payload::Kind::CancellationSignal(
                                signal,
                            ) => signal,
                            _ => unreachable!(),
                        }
                    }
                    _ => unreachable!(),
                }
            ))
        );
    }

    #[test]
    fn attribute_cancellation_existing_cause_is_kept() {
        let signal = crate::proto::gait::log::v1::CancellationSignal {
            actor_kind: crate::proto::gait::log::v1::CancelActorKind::User as i32,
            actor_id: "user".into(),
            reason: Some("stop".into()),
        };
        let mut event = cancellation_event(signal.clone());
        attribute_cancellation(&mut event, Some(cancel_cause()));
        assert!(matches!(
            crate::turn::event_kind(&event),
            Some(crate::proto::gait::log::v1::payload::Kind::CancellationSignal(actual))
                if actual == signal
        ));
    }

    #[test]
    fn attribute_cancellation_without_cause_leaves_default() {
        let mut event = cancellation_event(Default::default());
        attribute_cancellation(&mut event, None);
        assert!(matches!(
            crate::turn::event_kind(&event),
            Some(crate::proto::gait::log::v1::payload::Kind::CancellationSignal(signal))
                if signal == Default::default()
        ));
    }

    #[test]
    fn attribute_cancellation_other_event_is_untouched() {
        let mut event = envelope::mint(
            events::tool_call("call".into(), "read".into(), &serde_json::json!({})),
            None,
            EventScope::Session,
        );
        let original = event.clone();
        attribute_cancellation(&mut event, Some(cancel_cause()));
        assert_eq!(event, original);
    }

    /// Mirrors the bookkeeping done in the `Append` arm's `ToolResult` match: pops
    /// the originating tool name from `pending_calls` and, if it is one of the
    /// checkpoint-gated tools (shell/write/apply_patch), records it in
    /// `completed_mutations` so a later `Replace` targeting that call_id can still
    /// be recognized. Also updates `spine_phase` based on whether any in-flight
    /// ToolCalls remain — identical to the inline behavior in the handler.
    fn record_tool_result(state: &mut RelayState, tr: &ToolResult) {
        if let Some(pending) = state.pending_calls.remove(&tr.call_id) {
            if matches!(
                pending.tool_name.as_str(),
                "shell" | "write" | "apply_patch"
            ) {
                state
                    .completed_mutations
                    .insert(tr.call_id.clone(), pending.tool_name);
            }
        }
        if state.pending_calls.is_empty() {
            state.spine_phase = SpinePhase::BrainPhase;
        }
    }

    #[test]
    fn tool_result_for_mutating_tool_is_tracked() {
        let mut state = RelayState::new();
        state.pending_calls.insert(
            "call-1".to_string(),
            lifecycle::PendingCall {
                tool_name: "shell".to_string(),
                step: Some(3),
            },
        );
        let tr = ToolResult {
            call_id: "call-1".to_string(),
            ..Default::default()
        };
        record_tool_result(&mut state, &tr);
        assert_eq!(
            state.completed_mutations.get("call-1"),
            Some(&"shell".to_string())
        );
    }

    #[test]
    fn tool_result_for_read_tool_is_not_tracked() {
        let mut state = RelayState::new();
        state.pending_calls.insert(
            "call-2".to_string(),
            lifecycle::PendingCall {
                tool_name: "read".to_string(),
                step: Some(4),
            },
        );
        let tr = ToolResult {
            call_id: "call-2".to_string(),
            ..Default::default()
        };
        record_tool_result(&mut state, &tr);
        assert!(!state.completed_mutations.contains_key("call-2"));
    }

    #[tokio::test]
    async fn prepare_credential_is_noop_for_api_keys_and_codex() {
        let store = gait_state::auth_store::FileCredentialStore::new(
            tempfile::tempdir().unwrap().path().join("auth.json"),
        );
        let method = gait_auth::signin::ChatGptSignIn::new();
        let api = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::ApiKey("api-secret".into()),
            source_id: "test".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        let codex = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::Subscription(
                gait_auth::SubscriptionCredential {
                    provider_id: "openai-codex".into(),
                    method_id: "codex-subscription".into(),
                    version: 1,
                    expires_at_unix_s: Some(u64::MAX / 2),
                    account_label: Some("account".into()),
                    secret: serde_json::json!({"opaque":"value"}),
                },
            ),
            source_id: "test".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        assert_eq!(
            prepare_credential_with("openai", Some(api.clone()), &method, &store)
                .await
                .unwrap(),
            Some(api.credential)
        );
        assert_eq!(
            prepare_credential_with("openai-codex", Some(codex.clone()), &method, &store)
                .await
                .unwrap(),
            Some(codex.credential)
        );
    }

    fn codex_lease(source_id: &str, expires_at_unix_s: Option<u64>) -> gait_auth::CredentialLease {
        gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::Subscription(
                gait_auth::SubscriptionCredential {
                    provider_id: "openai-codex".into(),
                    method_id: "codex-subscription".into(),
                    version: 1,
                    expires_at_unix_s,
                    account_label: None,
                    secret: serde_json::json!({"opaque":"value"}),
                },
            ),
            source_id: source_id.into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        }
    }

    #[tokio::test]
    async fn prepare_credential_passes_a_codex_lease_without_expiry() {
        let store = gait_state::auth_store::FileCredentialStore::new(
            tempfile::tempdir().unwrap().path().join("auth.json"),
        );
        let method = gait_auth::signin::ChatGptSignIn::new();
        let lease = codex_lease("codex", None);
        assert_eq!(
            prepare_credential_with("openai-codex", Some(lease.clone()), &method, &store)
                .await
                .unwrap(),
            Some(lease.credential)
        );
    }

    #[tokio::test]
    async fn prepare_credential_passes_a_codex_lease_whose_id_token_expiry_is_past() {
        let store = gait_state::auth_store::FileCredentialStore::new(
            tempfile::tempdir().unwrap().path().join("auth.json"),
        );
        let method = gait_auth::signin::ChatGptSignIn::new();
        let lease = codex_lease("codex", Some(10));
        assert_eq!(
            prepare_credential_with("openai-codex", Some(lease.clone()), &method, &store)
                .await
                .unwrap(),
            Some(lease.credential)
        );
    }

    #[tokio::test]
    async fn prepare_credential_rejects_non_signin_credential_for_signin_provider() {
        let store = gait_state::auth_store::FileCredentialStore::new(
            tempfile::tempdir().unwrap().path().join("auth.json"),
        );
        let method = gait_auth::signin::ChatGptSignIn::new();
        let lease = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::ApiKey("api-secret".into()),
            source_id: "test".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        let error = prepare_credential_with("openai-signin", Some(lease), &method, &store)
            .await
            .expect_err("non-sign-in credentials must not reach the provider");
        let text = error.to_string();
        assert!(text.contains("gait auth login --id openai-signin"));
        assert!(!text.contains("api-secret"));
    }

    #[tokio::test]
    async fn prepare_credential_refreshes_and_strips_secrets() {
        use gait_auth::signin::{ChatGptSignIn, Endpoints, SignInSecret, SignInTokens};
        use gait_auth::store::CredentialStore;
        use gait_auth::testing::{MemoryStore, StubServer};
        use std::sync::Arc;

        let server = StubServer::new().await;
        server.respond(
            "/token",
            200,
            r#"{"access_token":"new-access","refresh_token":"new-refresh","expires_in":3600,"scope":"openid chatgpt.tokens.use.direct"}"#,
        );
        let endpoints = Endpoints {
            authorize: format!("{}/authorize", server.base_url()),
            token: format!("{}/token", server.base_url()),
            revoke: format!("{}/revoke", server.base_url()),
        };
        let method = ChatGptSignIn::for_tests(endpoints, Arc::new(|| 100));
        let store = MemoryStore::new();
        let old = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(1000),
            account_label: Some("person@example.test".into()),
            secret: serde_json::to_value(SignInSecret {
                client_id: Some("client-id".into()),
                host_id: "host-id".into(),
                subject: Some("subject-id".into()),
                tokens: Some(SignInTokens {
                    access_token: "old-access".into(),
                    refresh_token: "old-refresh".into(),
                    id_token: "old-id-token".into(),
                    scopes: vec!["openid".into()],
                    expires_at_unix_s: 1000,
                    earliest_refresh_at_unix_s: None,
                }),
            })
            .unwrap(),
        };
        let mut guard = store.lock().await.unwrap();
        guard.write("openai-signin", &old).unwrap();
        drop(guard);
        let lease = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::Subscription(old),
            source_id: "gait".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        let result = prepare_credential_with("openai-signin", Some(lease), &method, &store)
            .await
            .unwrap()
            .unwrap();
        let wire = credential_to_wire_json(&result).unwrap();
        assert!(wire.contains("new-access"));
        for secret in [
            "old-refresh",
            "new-refresh",
            "old-id-token",
            "person@example.test",
            "host-id",
            "client-id",
            "subject-id",
        ] {
            assert!(!wire.contains(secret), "wire leaked {secret}");
        }
    }

    #[tokio::test]
    async fn logged_out_entry_is_login_required() {
        let dir = tempfile::tempdir().unwrap();
        // the auth state refuses a directory looser than 0700 (umask-dependent)
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let path = dir.path().join("auth.json");
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: Some("person@example.test".into()),
            secret: serde_json::json!({
                "client_id":"client", "host_id":"host", "subject":"subject", "tokens":null
            }),
        };
        gait_state::auth::write_subscription_credential_to(&path, "openai-signin", &credential)
            .unwrap();
        let store = gait_state::auth_store::FileCredentialStore::new(path);
        let method = gait_auth::signin::ChatGptSignIn::new();
        let lease = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::Subscription(credential),
            source_id: "gait".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        let error = prepare_credential_with("openai-signin", Some(lease), &method, &store)
            .await
            .expect_err("logged-out entries must stop the turn before brain spawn");
        assert!(error
            .to_string()
            .contains("gait auth login --id openai-signin"));
    }

    #[tokio::test]
    async fn prepare_credential_logged_out_error_does_not_leak_secrets() {
        let dir = tempfile::tempdir().unwrap();
        // the auth state refuses a directory looser than 0700 (umask-dependent)
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let path = dir.path().join("auth.json");
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: None,
            account_label: Some("private@example.test".into()),
            secret: serde_json::json!({
                "client_id":"private-client-id", "host_id":"private-host-id",
                "subject":"private-subject", "tokens":null
            }),
        };
        gait_state::auth::write_subscription_credential_to(&path, "openai-signin", &credential)
            .unwrap();
        let lease = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::Subscription(credential),
            source_id: "gait".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        let method = gait_auth::signin::ChatGptSignIn::new();
        let store = gait_state::auth_store::FileCredentialStore::new(path);
        let error = prepare_credential_with("openai-signin", Some(lease), &method, &store)
            .await
            .expect_err("logged-out credential must require login");
        let text = error.to_string();
        assert!(text.contains("gait auth login --id openai-signin"));
        for secret in ["private-client-id", "private-host-id", "private-subject"] {
            assert!(!text.contains(secret), "error leaked {secret}");
        }
    }

    #[tokio::test]
    async fn prepare_credential_propagates_retryable_without_spawning() {
        use gait_auth::signin::{ChatGptSignIn, Endpoints, SignInSecret, SignInTokens};
        use gait_auth::store::CredentialStore;
        use gait_auth::testing::{MemoryStore, StubServer};
        use std::sync::Arc;

        let server = StubServer::new().await;
        server.respond("/token", 503, "temporarily unavailable");
        let method = ChatGptSignIn::for_tests(
            Endpoints {
                authorize: format!("{}/authorize", server.base_url()),
                token: format!("{}/token", server.base_url()),
                revoke: format!("{}/revoke", server.base_url()),
            },
            Arc::new(|| 100),
        );
        let store = MemoryStore::new();
        let credential = gait_auth::SubscriptionCredential {
            provider_id: "openai-signin".into(),
            method_id: "chatgpt-signin".into(),
            version: 1,
            expires_at_unix_s: Some(101),
            account_label: Some("private@example.test".into()),
            secret: serde_json::to_value(SignInSecret {
                client_id: Some("private-client-id".into()),
                host_id: "private-host-id".into(),
                subject: Some("private-subject".into()),
                tokens: Some(SignInTokens {
                    access_token: "private-access-token".into(),
                    refresh_token: "private-refresh-token".into(),
                    id_token: "private-id-token".into(),
                    scopes: vec!["openid".into()],
                    expires_at_unix_s: 101,
                    earliest_refresh_at_unix_s: None,
                }),
            })
            .unwrap(),
        };
        let mut guard = store.lock().await.unwrap();
        guard.write("openai-signin", &credential).unwrap();
        drop(guard);
        let lease = gait_auth::CredentialLease {
            credential: gait_auth::ResolvedCredential::Subscription(credential),
            source_id: "gait".into(),
            location: gait_auth::AuthLocation::Synthetic,
            revision: None,
        };
        let error = prepare_credential_with("openai-signin", Some(lease), &method, &store)
            .await
            .expect_err("503 refresh must remain an error");
        let text = error.to_string();
        assert!(!text.contains("private-access-token"));
        assert!(!text.contains("private-refresh-token"));
    }
}

#[cfg(all(test, feature = "telemetry"))]
mod telemetry_tests {
    use super::*;
    use crate::proto::gait::sandbox::v1::FinalizedTurn;

    #[test]
    fn turn_completed_maps_every_outcome() {
        use crate::proto::gait::sandbox::v1::FinalizedTurnOutcome as F;
        use gait_events::gait::events::v1::TurnOutcome as T;
        let cases = [
            (F::Unspecified, T::Unspecified),
            (F::TextDone, T::Done),
            (F::StructuredDone, T::Done),
            (F::Clarify, T::Clarify),
            (F::Inform, T::Inform),
            (F::Permissions, T::Permissions),
            (F::SandboxUnlock, T::SandboxUnlock),
            (F::Cancelled, T::Cancelled),
            (F::Failed, T::Failed),
        ];
        for (input, expected) in cases {
            assert_eq!(turn_outcome(input), expected);
        }
    }

    #[test]
    fn turn_completed_emits_once_with_outcome() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let id = format!("turn-test-{}", std::process::id());
        emit_turn_completed(
            &id,
            "turn-7",
            "openai/gpt-test",
            &FinalizedTurn {
                outcome: crate::proto::gait::sandbox::v1::FinalizedTurnOutcome::StructuredDone
                    as i32,
                started_ms: 42,
                active_duration: Some(pbjson_types::Duration {
                    seconds: 1,
                    nanos: 2_000_000,
                }),
                usage: Some(crate::proto::gait::log::v1::TurnTokenUsage {
                    input: 11,
                    output: 22,
                    cache_read: 33,
                    cache_write: 44,
                }),
                ..Default::default()
            },
        );
        let event =
            capture.single_event_where::<gait_events::gait::events::v1::TurnCompleted>(|value| {
                value.gait_session_id == id
            });
        assert_eq!(event.source_record_id, format!("{id}:42"));
        assert_eq!(
            event.outcome,
            gait_events::gait::events::v1::TurnOutcome::Done as i32
        );
        assert_eq!(event.elapsed_ms, 1002);
        assert_eq!(event.started_ms, 42);
        assert_eq!(
            (
                event.input_tokens,
                event.output_tokens,
                event.cache_read_tokens,
                event.cache_write_tokens
            ),
            (11, 22, 33, 44)
        );
        assert_eq!(event.model, "openai/gpt-test");
        assert_eq!(event.turn_id, "turn-7");
    }

    #[test]
    fn agent_reported_maps_every_notify_outcome() {
        use crate::session::completion::{NotifyError, NotifyOutcome, WakeRequest};
        use gait_events::gait::events::v1::NotifyOutcome as N;
        let cases = [
            (
                NotifyOutcome::Woke(WakeRequest {
                    gait_dir: "/tmp".into(),
                    parent_session: "p".into(),
                }),
                N::Woke,
            ),
            (NotifyOutcome::ParentBusy, N::Busy),
            (NotifyOutcome::AlreadySurfaced, N::AlreadySurfaced),
            (NotifyOutcome::NoParent, N::NoParent),
            (
                NotifyOutcome::Failed(NotifyError::NoIdentity),
                N::Unspecified,
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(notify_outcome(&input), expected);
        }
    }

    #[test]
    fn agent_reported_emits_once_and_signed_only_when_an_event_was_written() {
        use crate::session::completion::{NotifyError, NotifyOutcome, WakeRequest};
        use gait_events::gait::events::v1::{AgentReported, NotifyOutcome as N};
        let capture = concord_telemetry::testing::capture_exclusive();
        let cases = [
            (
                NotifyOutcome::Woke(WakeRequest {
                    gait_dir: "/tmp".into(),
                    parent_session: "p".into(),
                }),
                N::Woke,
                true,
            ),
            (NotifyOutcome::ParentBusy, N::Busy, false),
            (NotifyOutcome::AlreadySurfaced, N::AlreadySurfaced, false),
            (NotifyOutcome::NoParent, N::NoParent, false),
            (
                NotifyOutcome::Failed(NotifyError::NoIdentity),
                N::Unspecified,
                false,
            ),
        ];
        for (index, (outcome, expected, signed)) in cases.into_iter().enumerate() {
            let id = format!("report-test-{}-{index}", std::process::id());
            emit_agent_reported(&id, "parent", "child", "done", &outcome);
            let got =
                capture.single_event_where::<AgentReported>(|value| value.source_record_id == id);
            assert_eq!(got.signed, signed, "{expected:?}");
            assert_eq!(got.status, "done");
            assert_eq!(got.parent_session_id, "parent");
            assert_eq!(got.child_session_id, "child");
            assert_eq!(got.outcome, expected as i32);
        }
    }

    #[test]
    fn spine_records_a_coded_brain_failure_as_one_error_record_with_its_text() {
        let capture = concord_telemetry::testing::capture_exclusive();
        let session_id = "task10-spine-coded-failure";
        record_terminal_failure(
            &FinalizedTurn {
                outcome: crate::proto::gait::sandbox::v1::FinalizedTurnOutcome::Failed as i32,
                message: "secret provider details".into(),
                error_code: Some("gait.provider.timeout".into()),
                error_class: Some("transient".into()),
                ..Default::default()
            },
            session_id,
        );
        let records = capture.errors_where(|record| {
            record
                .fields
                .get("gait_session_id")
                .map(|value| {
                    matches!(value, concord_telemetry::AttrValue::Str(value) if value == session_id)
                })
                .unwrap_or(false)
        });
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].code, "gait.provider.timeout");
        assert_eq!(records[0].class, "transient");
        // CONCORD_ERROR_TEXT defaults to full: the message text is recorded.
        assert!(records[0]
            .fields
            .values()
            .any(|value| {
                matches!(value, concord_telemetry::AttrValue::Str(value) if value.contains("secret provider details"))
            }));
    }
}

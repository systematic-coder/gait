//! Process ops: the background processes a session started. Thin over
//! `gait_ops::process`.
use super::{infra, off_runtime, GaitContext};
use gait_state::session::supervise_dir::{with_signer, Notice, Reconciled};
use op_registry::{CallOptions, OpParams, Ref};

output! {
    /// A tracked background process.
    pub struct TrackedProcessItem {
        pub name: String,
        pub pid: i32,
        /// `running`, `kill pending`, `ended-unreported`, `done`, `killed` or
        /// `ended, exit unknown`.
        pub status: String,
        /// Where its output is logged.
        pub log_path: String,
    }
}

output! {
    /// What `processes stop` did.
    pub struct ProcessStopped {
        /// The process name.
        pub id: String,
        pub pid: i32,
        /// Whether it was still running when asked to stop.
        pub was_alive: bool,
        /// Whether it was sent SIGTERM; true only when it was running.
        pub signalled: bool,
    }
}

#[derive(Debug, Clone, OpParams)]
pub struct ProcessListParams {
    /// Widen the set: for `processes list`, also the last finished run of each name; for `persist` and `discard`, every idle session (needs `--yes`; `discard` of more than one also needs `--force`).
    pub all: bool,
}

#[derive(Debug, Clone, OpParams)]
pub struct ProcessStopParams {
    /// The object to act on: a session id, or the name of an inference, mode, extension, provider, config key or process.
    #[op(subject = "process")]
    pub id: Ref,
}

output! {
    /// A process that `processes reconcile` had something to do for.
    pub struct ReconciledProcess {
        pub name: String,
        /// The parent session.
        pub session: String,
        /// How the command ended: `done`, `killed` or `ended, exit unknown`.
        pub status: String,
        /// `sent`, `no_parent`, `pending` (the parent is busy and records it
        /// itself) or `failed`.
        pub notice: String,
    }
}

/// What `processes reconcile` did; exits 3 when a notice failed.
#[derive(Debug, serde::Serialize)]
#[cfg_attr(feature = "schema", derive(schemars_v1::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(crate = "schemars_v1"))]
#[serde(transparent)]
pub struct ReconciledProcesses(pub Vec<ReconciledProcess>);

impl op_registry::OkExit for ReconciledProcesses {
    fn exit_code(&self) -> u8 {
        if self.0.iter().any(|p| p.notice == Notice::Failed.as_str()) {
            3
        } else {
            0
        }
    }
}

fn wake(run: &Reconciled) {
    if let Some(wake) = &run.wake {
        gait_core::launch::spawn_wake(wake, false);
    }
}

#[derive(Debug, Clone, OpParams)]
pub struct ProcessReconcileParams {}

/// List the processes that are running or not yet reported; with `--all`, also
/// the last finished run of each name.
pub async fn list(
    ctx: &GaitContext,
    params: ProcessListParams,
    _opts: CallOptions,
) -> anyhow::Result<Vec<TrackedProcessItem>> {
    let out = gait_ops::processes::list(&ctx.gait_dir()?, params.all).map_err(infra)?;
    Ok(out
        .rows
        .into_iter()
        .map(|row| TrackedProcessItem {
            name: row.name,
            pid: row.pid,
            status: row.status,
            log_path: row.log_path,
        })
        .collect())
}

/// Ask a running process to stop.
pub async fn stop(
    ctx: &GaitContext,
    params: ProcessStopParams,
    _opts: CallOptions,
) -> anyhow::Result<ProcessStopped> {
    let gait_dir = ctx.gait_dir()?;
    let name = params.id.as_raw().to_owned();
    off_runtime(move || {
        let out = with_signer(|signer| gait_ops::processes::stop(&gait_dir, &name, signer))
            .and_then(|out| out)
            .map_err(infra)?;
        if let Some(run) = &out.reconciled {
            wake(run);
        }
        Ok(ProcessStopped {
            id: out.id,
            pid: out.pid,
            was_alive: out.was_alive,
            signalled: out.signalled,
        })
    })
    .await
}

/// Finish what lost supervisors left and send the notices still owed.
pub async fn reconcile(
    ctx: &GaitContext,
    _params: ProcessReconcileParams,
    _opts: CallOptions,
) -> anyhow::Result<ReconciledProcesses> {
    let gait_dir = ctx.gait_dir()?;
    off_runtime(move || {
        let done = with_signer(|signer| gait_ops::processes::reconcile(&gait_dir, signer))
            .and_then(|done| done)
            .map_err(infra)?;
        done.iter().for_each(wake);
        Ok(ReconciledProcesses(
            done.into_iter()
                .map(|run| ReconciledProcess {
                    name: run.name,
                    session: run.session,
                    status: run.status.to_owned(),
                    notice: run.notice.as_str().to_owned(),
                })
                .collect(),
        ))
    })
    .await
}

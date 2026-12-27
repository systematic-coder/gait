//! Start a detached shell command the spine has already decided: write its
//! request record, start its supervisor outside the turn and read the reply.
//! What the command may do is decided with the foreground call, before this.

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use prost::Message as _;

use crate::proto::gait::sandbox::v1::{Feedback, Impulse};
use crate::sandbox::SandboxScope;
use crate::session::supervise_dir::{
    supervise_dir, validate_process_name, NameError, SuperviseRequest, IMPULSE_FILE, LOG_FILE,
    REQUEST_FILE, RESPONSE_FILE, SUPERVISOR_ERR_FILE,
};
use crate::tools::shell::CwdError;
use gait_proto::gait::sandbox::v1::{hand_response, HandResponse};

/// A decided detached call, with everything the spine would have given a
/// foreground hand.
pub(super) struct DetachedCall<'a> {
    pub impulse: &'a Impulse,
    pub scope: &'a SandboxScope,
    pub gait_dir: &'a Path,
    pub codebase: &'a Path,
    pub session_id: &'a str,
    pub exe: &'a Path,
    pub seal: bool,
    pub unix_connect: bool,
    pub tmpdir: &'a Path,
    pub deny_paths: String,
    pub allow_intree: bool,
}

/// Whether a shell call asks not to be waited for, reading its arguments as the
/// hand does.
pub(super) fn asks_detached(args: Option<&pbjson_types::Struct>) -> bool {
    let Some(args) = args.and_then(|args| serde_json::to_value(args).ok()) else {
        return false;
    };
    let schema = crate::tools::make_schema::<crate::tools::shell::ShellParams>();
    crate::tools::coerce_scalar_params(args, &schema)
        .get("detached")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn string_arg<'a>(impulse: &'a Impulse, key: &str) -> Option<&'a str> {
    match impulse.args.as_ref()?.fields.get(key)?.kind.as_ref()? {
        pbjson_types::value::Kind::StringValue(value) => Some(value),
        _ => None,
    }
}

/// What the hand said before it became the command, and the line that tells
/// the model where the command is.
pub(super) struct Started {
    pub feedback: Feedback,
    pub message: String,
}

/// Why a detached command was not started. The model sees the message.
#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.detached")]
pub(super) enum DetachedError {
    #[error("a detached shell call needs `cmd`")]
    #[coded(code = "missing_cmd", class = Logical)]
    MissingCmd,
    #[error("{0}")]
    #[coded(code = "bad_name", class = Logical)]
    Name(#[from] NameError),
    #[error("cannot resolve {}: {source}", path.display())]
    #[coded(code = "path_unresolved", class = Infrastructure)]
    Resolve {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot read the process registry: {0}")]
    #[coded(code = "registry_read_failed", class = Infrastructure)]
    ReadRegistry(#[source] std::io::Error),
    #[error("process '{name}' is already registered")]
    #[coded(code = "name_taken", class = Logical)]
    NameTaken { name: String },
    #[error("{0}")]
    #[coded(code = "bad_cwd", class = Logical)]
    Cwd(#[from] CwdError),
    #[error("failed to write the process request: {0}")]
    #[coded(code = "request_write_failed", class = Infrastructure)]
    WriteRequest(#[source] std::io::Error),
    #[error("{}", super::STOPPING_MESSAGE)]
    #[coded(code = "run_stopping", class = Logical)]
    Stopping,
    #[error("failed to start the supervisor: {0}")]
    #[coded(code = "supervisor_spawn_failed", class = Infrastructure)]
    Spawn(#[source] std::io::Error),
    #[error("no stdout on the supervisor")]
    #[coded(code = "supervisor_no_stdout", class = Infrastructure)]
    NoStdout,
    #[error("read the supervisor's reply: {0}")]
    #[coded(code = "reply_task_failed", class = Infrastructure)]
    ReplyTask(#[source] tokio::task::JoinError),
    #[error("read the supervisor's reply: {0}")]
    #[coded(code = "reply_read_failed", class = Infrastructure)]
    ReplyRead(#[source] std::io::Error),
    #[error("the supervisor gave no reply: {errors}")]
    #[coded(code = "no_reply", class = Infrastructure)]
    NoReply { errors: String },
    #[error("failed to start process {name}: {reason}")]
    #[coded(code = "start_failed", class = Infrastructure)]
    StartFailed { name: String, reason: String },
}

/// Start the command. Nothing runs on an `Err`.
/// `stop_requested` is asked just before the supervisor is started.
pub(super) async fn start(
    call: DetachedCall<'_>,
    group: &dyn crate::process::Containment,
) -> Result<Started, DetachedError> {
    let cmd = string_arg(call.impulse, "cmd").ok_or(DetachedError::MissingCmd)?;
    let name = match string_arg(call.impulse, "name") {
        Some(name) => name.to_owned(),
        None => {
            let id = uuid::Uuid::new_v4().simple().to_string();
            format!("process-{}", &id[..8])
        }
    };
    validate_process_name(&name)?;
    let gait_dir = absolute(call.gait_dir)?;
    let codebase = absolute(call.codebase)?;
    let active =
        crate::session::processes::active(&gait_dir).map_err(DetachedError::ReadRegistry)?;
    if active.iter().any(|record| record.name == name) {
        return Err(DetachedError::NameTaken { name });
    }
    // The hand records the directory it runs in; this one only fills the record.
    let cwd = crate::tools::shell::resolve_cwd(
        &codebase,
        string_arg(call.impulse, "cwd"),
        Some(call.scope),
        &crate::proto::Recorder::buffering(),
    )?;

    let id = uuid::Uuid::new_v4().simple().to_string();
    let run_dir = supervise_dir(&gait_dir, call.session_id, &id);
    let carrier = crate::trace::with_start_carrier(Default::default());
    let request = SuperviseRequest {
        name: name.clone(),
        cwd: cwd.clone(),
        cmd: cmd.to_owned(),
        seal: call.seal,
        unix_connect: call.unix_connect,
        traceparent: carrier.traceparent,
        tracestate: carrier.tracestate,
        baggage: carrier.baggage,
        tmpdir: call.tmpdir.to_path_buf(),
        deny_paths: call.deny_paths,
    };
    let write = || -> std::io::Result<std::fs::File> {
        std::fs::create_dir_all(&run_dir)?;
        std::fs::write(run_dir.join(IMPULSE_FILE), call.impulse.encode_to_vec())?;
        std::fs::write(run_dir.join(REQUEST_FILE), serde_json::to_vec(&request)?)?;
        std::fs::File::create(run_dir.join(SUPERVISOR_ERR_FILE))
    };
    let errors = write().map_err(DetachedError::WriteRequest)?;

    let argv = crate::launch::SuperviseLaunch {
        gait_dir: gait_dir.clone(),
        codebase,
        session: call.session_id.to_owned(),
        id,
        allow_intree: call.allow_intree,
    }
    .to_process_argv();
    // The supervisor keeps the spine's environment for the wake it starts; it
    // filters what its hand and the command get.
    let mut supervisor = Command::new(call.exe);
    crate::launch::with_trace_env(&mut supervisor);
    supervisor
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(errors);
    if group.stop_requested() {
        return Err(DetachedError::Stopping);
    }
    let (child, _) = group
        .spawn_detached(supervisor)
        .map_err(DetachedError::Spawn)?;
    let line = read_reply(child).await?;
    let reply: serde_json::Value = serde_json::from_str(&line).map_err(|_| {
        let errors = std::fs::read_to_string(run_dir.join(SUPERVISOR_ERR_FILE)).unwrap_or_default();
        DetachedError::NoReply {
            errors: errors.trim().to_owned(),
        }
    })?;
    let Some(pid) = reply.get("pid").and_then(serde_json::Value::as_i64) else {
        let error = reply.get("error").and_then(serde_json::Value::as_str);
        return Err(DetachedError::StartFailed {
            name,
            reason: error.unwrap_or("unknown error").to_owned(),
        });
    };

    let log = run_dir.join(LOG_FILE);
    let message = format!(
        "started process {name} (pid {pid}) — log: {} [cwd: {}]",
        log.display(),
        cwd.display()
    );
    // The command is running, so an unreadable response loses only its events.
    let feedback = std::fs::read(run_dir.join(RESPONSE_FILE))
        .ok()
        .and_then(|bytes| HandResponse::decode(bytes.as_slice()).ok())
        .and_then(|response| match response.outcome {
            Some(hand_response::Outcome::Feedback(feedback)) => Some(feedback),
            _ => None,
        })
        .unwrap_or_default();
    Ok(Started { feedback, message })
}

fn absolute(path: &Path) -> Result<PathBuf, DetachedError> {
    std::path::absolute(path).map_err(|source| DetachedError::Resolve {
        path: path.to_path_buf(),
        source,
    })
}

/// The supervisor's one line. It goes on running; a thread reaps it if it ends
/// while this process is still here.
async fn read_reply(mut child: std::process::Child) -> Result<String, DetachedError> {
    let stdout = child.stdout.take().ok_or(DetachedError::NoStdout)?;
    let line = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).map(|_| line)
    })
    .await;
    std::thread::spawn(move || {
        if let Err(e) = child.wait() {
            crate::err_line!("[gait] wait for a supervisor: {e}");
        }
    });
    line.map_err(DetachedError::ReplyTask)?
        .map_err(DetachedError::ReplyRead)
}

#[cfg(test)]
mod tests {
    #[test]
    fn detached_error_codes_are_unique() {
        coded_error::check_codes("gait.detached.", &[super::DetachedError::ALL_CODES]).unwrap();
    }
}

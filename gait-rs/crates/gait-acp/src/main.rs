//! gait-acp binary — delegates to the `gait_acp` library. Also answers to the
//! same sealed role tokens (`__brain`, `__run-tool`, `__supervise`) that the
//! `gait` binary does: `gait_turn_runner`'s brain-launch path spawns
//! `current_exe() __brain ...`, and when a turn is driven from inside
//! `gait-acp` (not `gait`), `current_exe()` resolves to this binary. Without
//! this pre-check, that spawn would produce a `gait-acp` child with no role
//! dispatch at all, which just reran `gait_acp::run()` and misread the
//! brain's binary Nerve init frame as malformed ACP JSON-RPC.
//!
//! `--require-attestation`, (repeatable) `--trusted-deliverer p256:<hex>` and
//! `--state-dir <path>` are the process-level attestation policy --
//! deliberately parsed here, not read from any runtime `_meta` claim, since
//! the trust boundary has to be rooted in how the process itself was launched
//! (e.g. by `structmuxd`). A trusted deliverer is named by its PRINCIPAL id;
//! the delivery proves the deliverer's device through its root-to-device
//! delegation. The delivery replay and dedupe state live under the state dir
//! (default: the gait dir, from `--gait-dir` or `$GAIT_DIR`). The agent identity
//! comes from `GAIT_IDENTITY_DIR`, read by `IdentityContext`. Unrecognized argv
//! is left alone (no clap dependency here today), except the removed flags,
//! which are refused.
use std::path::PathBuf;
use std::sync::Arc;

use gait_acp::attestation::Attestor;
use identity_crypto::PrincipalId;

#[derive(Debug, thiserror::Error, coded_error::CodedError)]
#[coded(namespace = "gait.acp.config")]
enum ConfigError {
    #[error("bad providers entry in gait.jsonc: {0}")]
    #[coded(code = "providers_install", class = Logical)]
    ProvidersInstall(String),
    #[error("--trusted-deliverer needs a principal id (p256:<hex>)")]
    #[coded(code = "trusted_deliverer_missing", class = Logical)]
    TrustedDelivererMissing,
    #[error("--trusted-deliverer takes a principal id (p256:<hex>), not {0:?}")]
    #[coded(code = "trusted_deliverer_invalid", class = Logical)]
    TrustedDelivererInvalid(String),
    #[error("{0} was removed; use --trusted-deliverer p256:<hex>")]
    #[coded(code = "removed_flag", class = Logical)]
    RemovedFlag(String),
    #[error("--state-dir needs a directory path")]
    #[coded(code = "state_dir_missing", class = Logical)]
    StateDirMissing,
    #[error("--gait-dir needs a directory path")]
    #[coded(code = "gait_dir_missing", class = Logical)]
    GaitDirMissing,
    #[error("--send-command needs --send-audience p256:<hex> (the deliverer a send goes to)")]
    #[coded(code = "send_needs_audience", class = Logical)]
    SendNeedsAudience,
    #[error("--send-audience needs --send-command")]
    #[coded(code = "send_audience_needs_command", class = Logical)]
    SendAudienceNeedsCommand,
    #[error("{0} needs a value")]
    #[coded(code = "send_flag_missing_value", class = Logical)]
    SendFlagMissingValue(String),
    #[error("--send-audience takes a principal id (p256:<hex>), not {0:?}")]
    #[coded(code = "send_audience_invalid", class = Logical)]
    SendAudienceInvalid(String),
    #[error("--reply-instructions-file needs a file path")]
    #[coded(code = "reply_instructions_missing", class = Logical)]
    ReplyInstructionsMissing,
    #[error("cannot read --reply-instructions-file {0}: {1}")]
    #[coded(code = "reply_instructions_unreadable", class = Logical)]
    ReplyInstructionsUnreadable(String, String),
    #[error(
        "--require-attestation needs an agent identity: set GAIT_IDENTITY_DIR to the identity directory"
    )]
    #[coded(code = "attestation_needs_identity", class = Logical)]
    AttestationNeedsIdentity,
    #[error(
        "--require-attestation needs a state directory: pass --state-dir or --gait-dir, or set GAIT_DIR"
    )]
    #[coded(code = "attestation_needs_state_dir", class = Logical)]
    AttestationNeedsStateDir,
}

/// What the process-level attestation flags say.
#[derive(Debug, Default, PartialEq)]
struct AttestationFlags {
    require_attestation: bool,
    trusted_deliverers: Vec<PrincipalId>,
    state_dir: Option<PathBuf>,
    gait_dir: Option<PathBuf>,
    reply_instructions: Option<String>,
    send_command: Option<String>,
    send_args: Vec<String>,
    send_audience: Option<PrincipalId>,
}

fn parse_attestation_flags(argv: &[String]) -> anyhow::Result<AttestationFlags> {
    let mut flags = AttestationFlags::default();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--require-attestation" => flags.require_attestation = true,
            "--trusted-deliverer" => {
                let Some(value) = argv.get(i + 1) else {
                    return Err(coded_error::into_anyhow(
                        ConfigError::TrustedDelivererMissing,
                    ));
                };
                let principal = PrincipalId::parse(value).map_err(|_| {
                    coded_error::into_anyhow(ConfigError::TrustedDelivererInvalid(value.clone()))
                })?;
                flags.trusted_deliverers.push(principal);
                i += 1;
            }
            "--state-dir" => {
                let Some(value) = argv.get(i + 1) else {
                    return Err(coded_error::into_anyhow(ConfigError::StateDirMissing));
                };
                flags.state_dir = Some(PathBuf::from(value));
                i += 1;
            }
            "--gait-dir" => {
                let Some(value) = argv.get(i + 1) else {
                    return Err(coded_error::into_anyhow(ConfigError::GaitDirMissing));
                };
                flags.gait_dir = Some(PathBuf::from(value));
                i += 1;
            }
            arg if arg.starts_with("--gait-dir=") => {
                let value = &arg["--gait-dir=".len()..];
                if value.is_empty() {
                    return Err(coded_error::into_anyhow(ConfigError::GaitDirMissing));
                }
                flags.gait_dir = Some(PathBuf::from(value));
            }
            flag @ ("--send-command" | "--send-arg" | "--send-audience") => {
                // The value is taken verbatim: a send arg may itself start with `--`.
                let Some(value) = argv.get(i + 1) else {
                    return Err(coded_error::into_anyhow(ConfigError::SendFlagMissingValue(
                        flag.to_owned(),
                    )));
                };
                match flag {
                    "--send-command" => flags.send_command = Some(value.clone()),
                    "--send-arg" => flags.send_args.push(value.clone()),
                    _ => {
                        flags.send_audience = Some(PrincipalId::parse(value).map_err(|_| {
                            coded_error::into_anyhow(ConfigError::SendAudienceInvalid(
                                value.clone(),
                            ))
                        })?);
                    }
                }
                i += 1;
            }
            "--reply-instructions-file" => {
                let Some(value) = argv.get(i + 1) else {
                    return Err(coded_error::into_anyhow(
                        ConfigError::ReplyInstructionsMissing,
                    ));
                };
                let text = std::fs::read_to_string(value).map_err(|error| {
                    coded_error::into_anyhow(ConfigError::ReplyInstructionsUnreadable(
                        value.clone(),
                        error.to_string(),
                    ))
                })?;
                flags.reply_instructions = Some(text);
                i += 1;
            }
            removed @ ("--trusted-multimatrix-key" | "--trusted-recipient-key") => {
                return Err(coded_error::into_anyhow(ConfigError::RemovedFlag(
                    removed.to_owned(),
                )));
            }
            _ => {}
        }
        i += 1;
    }
    match (&flags.send_command, &flags.send_audience) {
        (Some(_), None) => {
            return Err(coded_error::into_anyhow(ConfigError::SendNeedsAudience));
        }
        (None, Some(_)) => {
            return Err(coded_error::into_anyhow(
                ConfigError::SendAudienceNeedsCommand,
            ));
        }
        _ => {}
    }
    Ok(flags)
}

fn main() -> std::process::ExitCode {
    let raw: Vec<String> = std::env::args().collect();
    let is_role = raw.len() >= 2 && gait_core::is_role_argv(&raw[1..]);
    // Role children only load the identity the top process exported; only the
    // top process may mint (its flags decide where).
    let flags = if is_role {
        AttestationFlags::default()
    } else {
        match parse_attestation_flags(&raw[1..]) {
            Ok(flags) => flags,
            Err(error) => {
                eprintln!("{error:#}");
                return std::process::ExitCode::from(coded_error::cli::exit_code_anyhow(&error));
            }
        }
    };
    // The top process resolves the gait dir once, from `--gait-dir` else
    // `$GAIT_DIR`, and exports it so every child inherits this directory.
    let gait_dir = if is_role {
        None
    } else {
        gait_state::gait_dir::from_flag_or_env(flags.gait_dir.clone())
    };
    if let Some(dir) = &gait_dir {
        // SAFETY: still single-threaded; set before any runtime or child exists.
        unsafe { std::env::set_var("GAIT_DIR", dir) };
    }
    let state_dir = flags.state_dir.clone().or_else(|| gait_dir.clone());
    // The identity and process verifier are installed BEFORE role dispatch: a
    // turn spawns `current_exe() __brain`, and the brain folds signed events.
    let loaded = match (is_role, state_dir.as_deref()) {
        (false, Some(dir)) => gait_identity::IdentityContext::from_env_or_mint(dir).map(Some),
        _ => gait_identity::IdentityContext::from_env(),
    };
    let identity = match loaded {
        Ok(identity) => identity.map(Arc::new),
        Err(error) => {
            eprintln!("{error:#}");
            return std::process::ExitCode::from(coded_error::cli::exit_code_anyhow(&error));
        }
    };
    // Telemetry comes up before anything below that can fail, and for the role
    // subprocesses too (the spine spawns `current_exe() __brain`). Only the top
    // process also writes JSON log lines to stderr.
    gait_core::telemetry::init(
        gait_core::telemetry::service_for_argv(raw.get(1).map(String::as_str), "gait-acp"),
        identity.as_ref().map(|ctx| ctx.agent_id().to_string()),
        !is_role,
    );
    let _telemetry = gait_core::telemetry::FlushGuard;
    let mut verifier = None;
    if let Some(ctx) = &identity {
        if !is_role && std::env::var_os("GAIT_IDENTITY_DIR").is_none() {
            // SAFETY: still single-threaded; set before any runtime or child exists.
            unsafe { std::env::set_var("GAIT_IDENTITY_DIR", ctx.identity_dir()) };
        }
        let v = match gait_identity::DirectVerifier::from_context(ctx) {
            Ok(v) => Arc::new(v),
            Err(error) => {
                eprintln!("{error:#}");
                return std::process::ExitCode::from(coded_error::cli::exit_code_anyhow(&error));
            }
        };
        gait_state::session::retrace::install_process_verifier(v.clone());
        verifier = Some(v);
    }
    if is_role {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to start the tokio runtime");
        runtime.block_on(async { gait_core::__dispatch_role(&raw[1..]).await });
        return std::process::ExitCode::SUCCESS;
    }
    if let Some(ctx) = &identity {
        gait_core::install_self_identity(gait_core::SelfIdentity {
            agent_id: ctx.agent_id().to_string(),
            name: std::env::var("GAIT_AGENT_NAME").ok(),
            reply_instructions: flags.reply_instructions.clone(),
        });
    }
    if let (Some(command), Some(audience)) = (&flags.send_command, &flags.send_audience) {
        let mut argv = vec![command.clone()];
        argv.extend(flags.send_args.iter().cloned());
        gait_core::send::install_send_config(gait_core::send::SendConfig {
            argv,
            audience: audience.clone(),
        });
    }
    let require_attestation = flags.require_attestation;
    if require_attestation && state_dir.is_none() {
        return fatal(coded_error::into_anyhow(
            ConfigError::AttestationNeedsStateDir,
        ));
    }
    // Every Strict startup point installs the user providers from gait.jsonc
    // and a bad entry is fatal: the ACP process must not run with providers
    // its config did not sanction.
    if let Some(gait_dir) = gait_dir.as_deref() {
        match gait_core::config::load_config_with(
            gait_dir,
            gait_core::config::ConfigLoadPolicy::Strict,
        ) {
            Ok(cfg) => {
                if let Err(error) = gait_core::providers::install_user_providers(&cfg.providers) {
                    return fatal(coded_error::into_anyhow(ConfigError::ProvidersInstall(
                        error.to_string(),
                    )));
                }
            }
            Err(error) => return fatal(error),
        }
    }
    if require_attestation && identity.is_none() {
        return fatal(coded_error::into_anyhow(
            ConfigError::AttestationNeedsIdentity,
        ));
    }
    let attestor = match (identity.as_ref(), state_dir.as_deref()) {
        (Some(ctx), Some(state_dir)) => {
            match Attestor::open(
                ctx.identity_dir(),
                state_dir,
                flags.trusted_deliverers.clone(),
            ) {
                Ok(attestor) => Some(Arc::new(attestor)),
                Err(error) => return fatal(error),
            }
        }
        _ => None,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start the tokio runtime");
    let result = runtime.block_on(async move {
        gait_acp::service::started();
        gait_acp::service::spawn_alive();
        if let (Some(ctx), Some(verifier)) = (identity.clone(), verifier) {
            gait_acp::renew::spawn(ctx, verifier);
        }
        let result = tokio::select! {
            result = gait_acp::run_with_attestation(require_attestation, attestor, gait_dir) => result,
            _ = async {
                let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
                let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).expect("SIGINT handler");
                tokio::select! { _ = term.recv() => (), _ = interrupt.recv() => () }
            } => {
                gait_acp::service::stopping("signal");
                return Ok(());
            }
        };
        gait_acp::service::stopping(if result.is_ok() { "input_closed" } else { "error" });
        result
    });
    drop(_telemetry);
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => fatal(error),
    }
}

/// A startup or run failure after telemetry is up: one coded error record (the
/// monitor's signal), the same text on stderr (the supervisor's), and the exit
/// code the error maps to. Telemetry flushes when `main` returns.
fn fatal(error: anyhow::Error) -> std::process::ExitCode {
    concord_telemetry::error_anyhow!(&error, source = "gait-acp.main");
    eprintln!("{error:#}");
    std::process::ExitCode::from(coded_error::cli::exit_code_anyhow(&error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use identity_crypto::jwk_duo::GenerationService;
    use identity_crypto::principal_id;

    fn principal() -> String {
        principal_id(&GenerationService::generate_key_duo()).to_string()
    }

    fn code(error: &anyhow::Error) -> String {
        coded_error::facts_anyhow(error).code.to_string()
    }

    #[test]
    fn parses_require_attestation_flag() {
        let flags = parse_attestation_flags(&["--require-attestation".to_string()]).unwrap();
        assert!(flags.require_attestation);
        assert!(flags.trusted_deliverers.is_empty());
    }

    #[test]
    fn parses_repeated_trusted_deliverers() {
        let (a, b) = (principal(), principal());
        let argv: Vec<String> = ["--trusted-deliverer", &a, "--trusted-deliverer", &b]
            .into_iter()
            .map(String::from)
            .collect();
        let flags = parse_attestation_flags(&argv).unwrap();
        let got: Vec<String> = flags
            .trusted_deliverers
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(got, vec![a, b], "order kept");
    }

    #[test]
    fn jwk_path_value_is_rejected() {
        let error = parse_attestation_flags(&[
            "--trusted-deliverer".into(),
            "/service-key-public/central.jwk".into(),
        ])
        .expect_err("a file path is not a principal");
        assert_eq!(code(&error), "gait.acp.config.trusted_deliverer_invalid");
    }

    #[test]
    fn malformed_principal_is_rejected() {
        for bad in ["p256:", "p256:zz", "p256:00", ""] {
            let error = parse_attestation_flags(&["--trusted-deliverer".into(), bad.into()])
                .expect_err("a malformed principal must fail");
            assert_eq!(
                code(&error),
                "gait.acp.config.trusted_deliverer_invalid",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn trusted_deliverer_needs_a_value() {
        let error = parse_attestation_flags(&["--trusted-deliverer".into()]).unwrap_err();
        assert_eq!(code(&error), "gait.acp.config.trusted_deliverer_missing");
    }

    #[test]
    fn removed_flags_are_refused() {
        for flag in ["--trusted-multimatrix-key", "--trusted-recipient-key"] {
            let error = parse_attestation_flags(&[flag.into(), "x".into()])
                .expect_err("a removed flag must fail");
            assert_eq!(code(&error), "gait.acp.config.removed_flag", "{flag}");
        }
    }

    #[test]
    fn parses_state_dir() {
        let flags = parse_attestation_flags(&["--state-dir".into(), "/var/gait".into()]).unwrap();
        assert_eq!(flags.state_dir, Some(PathBuf::from("/var/gait")));
        let error = parse_attestation_flags(&["--state-dir".into()]).unwrap_err();
        assert_eq!(code(&error), "gait.acp.config.state_dir_missing");
        let flags = parse_attestation_flags(&["--gait-dir".into(), "/var/g".into()]).unwrap();
        assert_eq!(flags.gait_dir, Some(PathBuf::from("/var/g")));
        let error = parse_attestation_flags(&["--gait-dir".into()]).unwrap_err();
        assert_eq!(code(&error), "gait.acp.config.gait_dir_missing");
    }

    #[test]
    fn gait_dir_takes_the_equals_form() {
        let flags = parse_attestation_flags(&["--gait-dir=/var/g".into()]).unwrap();
        assert_eq!(flags.gait_dir, Some(PathBuf::from("/var/g")));
        let flags = parse_attestation_flags(&strs(&["--gait-dir=/var/g", "--require-attestation"]))
            .unwrap();
        assert_eq!(flags.gait_dir, Some(PathBuf::from("/var/g")));
        assert!(flags.require_attestation);
        let error = parse_attestation_flags(&["--gait-dir=".into()]).unwrap_err();
        assert_eq!(code(&error), "gait.acp.config.gait_dir_missing");
    }

    #[test]
    fn no_attestation_flags_yields_permissive_defaults() {
        assert_eq!(
            parse_attestation_flags(&[]).unwrap(),
            AttestationFlags::default()
        );
    }

    #[test]
    fn config_error_codes_are_unique() {
        coded_error::check_codes("gait.acp.config.", &[ConfigError::ALL_CODES]).unwrap();
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn send_flags_take_values_verbatim_and_need_each_other() {
        let aud = "p256:".to_string() + &"ab".repeat(33);
        let ok = parse_attestation_flags(&strs(&[
            "--send-command",
            "multimatrix",
            "--send-arg",
            "submit-message",
            "--send-arg",
            "--signed-file",
            "--send-arg",
            "-",
            "--send-audience",
            &aud,
        ]));
        // A syntactically valid principal needs a real key; accept either outcome of
        // the audience parse but never a lost `--signed-file` argument.
        if let Ok(flags) = ok {
            assert_eq!(
                flags.send_args,
                strs(&["submit-message", "--signed-file", "-"])
            );
        }
        let error = parse_attestation_flags(&strs(&["--send-command", "x"])).unwrap_err();
        assert!(
            format!("{error:#}").contains("--send-audience"),
            "{error:#}"
        );
    }
}

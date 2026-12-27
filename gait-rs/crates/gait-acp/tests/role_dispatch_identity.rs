//! The worker spawns `current_exe() __brain`, and the brain folds signed events,
//! so the agent identity must be loaded (and the process verifier installed)
//! BEFORE role argv dispatch.

use std::process::{Command, Stdio};

#[test]
fn role_argv_loads_the_agent_identity_before_dispatching() {
    let empty = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_gait-acp"))
        .arg("__brain")
        .env("GAIT_IDENTITY_DIR", empty.path())
        .env_remove("GAIT_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success(),
        "a role process with a broken identity must not start"
    );
    assert!(
        stderr.contains("load agent identity") || stderr.contains("is not private"),
        "the identity must be loaded before the role is dispatched, got: {stderr}"
    );
}

#[test]
fn a_relative_identity_dir_is_refused_by_the_top_process_and_the_roles() {
    let cwd = tempfile::tempdir().unwrap();
    for args in [&[][..], &["__brain"], &["__run-tool"], &["__supervise"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_gait-acp"))
            .args(args)
            .env("GAIT_IDENTITY_DIR", "rel-identity")
            .env_remove("GAIT_DIR")
            .current_dir(cwd.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(65), "{args:?}: {stderr}");
        for part in ["GAIT_IDENTITY_DIR", "rel-identity", "absolute path"] {
            assert!(stderr.contains(part), "{args:?} lacks {part}: {stderr}");
        }
    }
}

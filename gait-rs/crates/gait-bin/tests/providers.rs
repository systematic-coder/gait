//! `gait auth` for a provider defined in gait.jsonc.
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn gait_auth_add_finds_key_env_for_a_user_provider() {
    use std::os::unix::fs::PermissionsExt;
    // Throwaway home and gait dir: no real credential file is read.
    let home = tempfile::TempDir::new().unwrap();
    std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let gait_dir = tempfile::TempDir::new().unwrap();
    std::fs::write(
        gait_dir.path().join("gait.jsonc"),
        r#"{ "providers": [ { "id": "studio", "base_url": "http://10.0.0.5:8000/v1", "key_env": "STUDIO_API_KEY" } ] }"#,
    )
    .unwrap();

    let gait = |args: &[&str], stdin: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_gait"))
            .args(args)
            .env("GAIT_HOME", home.path())
            .env("GAIT_DIR", gait_dir.path())
            .env_remove("STUDIO_API_KEY")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    let add = gait(
        &["auth", "add", "--id", "studio", "--key-file", "-"],
        "studio-key\n",
    );
    assert_eq!(
        add.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let status = gait(&["auth", "status", "--id", "studio"], "");
    let status: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&status.stdout).trim()).unwrap();
    assert_eq!(
        status,
        serde_json::json!({"provider": "studio", "status": "api"})
    );
}

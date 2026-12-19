//! End-to-end test for `gait unlock --resource` (the `unlock` op in
//! src/ops/session.rs), spawned as a subprocess: one entry is chosen from the
//! paused item's resource list, and an entry outside that list is refused with
//! the allowed entries named. Follows the subprocess convention of reply.rs.
use std::path::Path;

fn make_session(ws: &Path, id: &str) -> std::path::PathBuf {
    let tx_path = gait_state::session::live::log_path(ws, id);
    std::fs::create_dir_all(tx_path.parent().unwrap()).unwrap();
    tx_path
}

fn seed_unlock(tx_path: &Path, items: &[gait_state::proto::gait::log::v1::SandboxUnlockItem]) {
    let body = gait_state::proto::events::sandbox_unlock(items);
    gait_state::proto::wire::append(tx_path, body).unwrap();
}

#[test]
fn gait_unlock_with_a_listed_resource_grants_it_and_an_unlisted_one_is_refused() {
    let ws = tempfile::TempDir::new().unwrap();
    std::fs::write(
        ws.path().join("gait.jsonc"),
        r#"{ "allow": ["read"], "sandbox": { "on": true, "readable": [], "writable": [], "network": false } }"#,
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_gait");
    let item = |id: &str| gait_state::proto::gait::log::v1::SandboxUnlockItem {
        id: id.into(),
        tool_name: "write".into(),
        resource: "/tmp/a/b.txt".into(),
        dimension: "write".into(),
        preview: None,
        config_key: Some("sandbox.writable".into()),
        config_value: Some("/tmp/a/b.txt".into()),
        resources: vec!["/tmp".into(), "/tmp/a".into(), "/tmp/a/b.txt".into()],
    };

    // A listed entry that is not the item's exact resource: granted, and the
    // chosen entry is what the grant persists.
    let tx = make_session(ws.path(), "suncl01");
    seed_unlock(&tx, &[item("u1")]);
    let output = std::process::Command::new(exe)
        .args([
            "unlock",
            "--id",
            "suncl01",
            "--scope",
            "global",
            "--resource",
            "/tmp/a",
            "--gait-dir",
        ])
        .arg(ws.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&output.stdout).trim()).unwrap();
    assert_eq!(value["persistedGrants"], serde_json::json!(1));
    let cfg = gait_state::config::load_config(ws.path());
    assert!(
        cfg.sandbox.writable.iter().any(|p| p == "/tmp/a"),
        "the chosen entry must be persisted, got {:?}",
        cfg.sandbox.writable
    );

    // An entry outside the item's list is refused, naming the item and the
    // entries it offers.
    let tx2 = make_session(ws.path(), "suncl02");
    seed_unlock(&tx2, &[item("u1")]);
    let output = std::process::Command::new(exe)
        .args([
            "unlock",
            "--id",
            "suncl02",
            "--resource",
            "/opt/elsewhere",
            "--gait-dir",
        ])
        .arg(ws.path())
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(65),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("'u1'"), "must name the item: {stderr}");
    assert!(
        stderr.contains("/tmp/a/b.txt"),
        "must list the allowed entries: {stderr}"
    );
}

// A pause with more than one pending item accepts no --resource: whichever
// layer says it (the CLI pre-check today, the op's exact-only validator
// after the dedup), the refusal names the exact-only rule — so this
// assertion holds before and after the dedup.
#[test]
fn unlock_with_several_items_and_no_resource_says_omit_resource() {
    let ws = tempfile::TempDir::new().unwrap();
    std::fs::write(
        ws.path().join("gait.jsonc"),
        r#"{ "allow": ["read"], "sandbox": { "on": true, "readable": [], "writable": [], "network": false } }"#,
    )
    .unwrap();
    let exe = env!("CARGO_BIN_EXE_gait");
    let item = |id: &str, resource: &str| gait_state::proto::gait::log::v1::SandboxUnlockItem {
        id: id.into(),
        tool_name: "write".into(),
        resource: resource.into(),
        dimension: "write".into(),
        preview: None,
        config_key: Some("sandbox.writable".into()),
        config_value: Some(resource.into()),
        resources: vec![],
    };

    let tx = make_session(ws.path(), "suncl03");
    seed_unlock(
        &tx,
        &[item("u1", "/tmp/one.txt"), item("u2", "/tmp/two.txt")],
    );
    let output = std::process::Command::new(exe)
        .args([
            "unlock",
            "--id",
            "suncl03",
            "--resource",
            "/tmp/wider.txt",
            "--gait-dir",
        ])
        .arg(ws.path())
        .output()
        .unwrap();
    assert_ne!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("a pause with more than one item is exact only"),
        "the multi-item pause must refuse --resource: {stderr}"
    );
}

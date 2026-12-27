// Tests Seatbelt enforcement — must run as a single isolated test binary.
// Each test function seals the process and cannot be undone; use `--test-threads=1`
// and mark as `#[ignore]` to prevent accidental sealing of the test suite process.
// Run manually: cargo test -p gait-core --test seatbelt_seal -- --ignored --test-threads=1

#[cfg(target_os = "macos")]
mod tests {
    use gait_core::sandbox::{platform_sandbox, NetworkPolicy, SandboxScope, SandboxStatus};
    #[test]
    #[ignore = "seals the process — run with: cargo test --test seatbelt_seal -- --ignored --test-threads=1"]
    fn seatbelt_apply_returns_active_and_enforces_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let allowed = tmp.path().join("allowed");
        std::fs::create_dir_all(&allowed).unwrap();

        let scope = SandboxScope {
            writable: vec![allowed.clone()],
            read_all: true,
            network: NetworkPolicy::Deny,
            ..Default::default()
        };

        // Apply the seal
        let status = platform_sandbox().apply(&scope).unwrap();
        assert!(
            matches!(status, SandboxStatus::Active),
            "Expected Active, got: {status:?}"
        );

        // In-scope write succeeds
        std::fs::write(allowed.join("ok.txt"), b"hello").expect("in-scope write must succeed");

        // Out-of-scope write denied
        let probe = std::env::temp_dir().join(format!("gait-seal-probe-{}", std::process::id()));
        let result = std::fs::write(&probe, b"should fail");
        assert!(
            result.is_err(),
            "out-of-scope write must be denied by Seatbelt"
        );
    }
}

// ── Confined-read enforcement tests ──────────────────────────────────────────
//
// These tests spawn `gait __run-tool` as a subprocess so the Seatbelt seal is
// applied to the hand process (not the test runner). The hand receives an Impulse
// with `read_all=false` and a confined `readable` list. We assert that:
//   (a) exec still works — dyld can load libc etc. under the platform read-set
//   (b) in-scope reads succeed
//   (c) out-of-scope reads are denied (EACCES/EPERM from the kernel)
//   (d) DNS resolves — resolver files are in the platform read-set
//
// The tests are `#[ignore]` so CI skips them; they require the `gait` binary on
// PATH (installed via `make install`) and macOS Seatbelt.
//
// Wire encoding: binary protobuf via prost (same as SubprocessSynapse in production).

#[cfg(target_os = "macos")]
mod confined_read_tests {
    use gait_core::proto::gait::sandbox::v1::{
        hand_response, network_scope::Mode, Feedback, HandResponse, Impulse, NetworkScope,
        OutputCaptureMode, OutputPresentation, Scope,
    };
    use pbjson_types::value::Kind;
    use prost::Message as _;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    /// Resolve the path to the `gait` binary for hand-spawning tests.
    ///
    /// Resolution order:
    /// 1. `GAIT_BIN` env var — explicit override (useful in CI / custom installs)
    /// 2. `<CARGO_MANIFEST_DIR>/target/debug/gait` — built by `cargo build -p gait-bin`
    ///    (set `GAIT_BIN` if your cargo target-dir is elsewhere)
    /// 3. `gait` on PATH — last resort (the `make install` path)
    ///
    /// The binary MUST understand `__run-tool`; an old installed binary (from a
    /// release build before Phase 2a) will exit non-zero with "unknown command".
    fn gait_bin() -> std::path::PathBuf {
        if let Ok(p) = std::env::var("GAIT_BIN") {
            return std::path::PathBuf::from(p);
        }
        // Try workspace-relative target/debug first.
        let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let candidates = [
            // standard target dir (no config override)
            std::path::PathBuf::from(manifest).join("target/debug/gait"),
        ];
        for c in &candidates {
            if c.exists() {
                return c.clone();
            }
        }
        // Fall back to PATH
        std::path::PathBuf::from("gait")
    }

    /// Spawn `gait __run-tool` with the given Impulse and return both Feedback
    /// and complete output, regardless of whether the tool returns or spools it.
    fn run_hand(codebase: &str, tool: &str, impulse: Impulse) -> (Feedback, String) {
        run_hand_with_env(codebase, codebase, tool, impulse, &[])
    }

    /// [`run_hand`] with its own gait dir (where `gait.jsonc` is read) and extra
    /// environment variables set on the hand process.
    fn run_hand_with_env(
        codebase: &str,
        gait_dir: &str,
        tool: &str,
        impulse: Impulse,
        envs: &[(&str, &std::path::Path)],
    ) -> (Feedback, String) {
        let exe = gait_bin();
        let impulse_bytes = impulse.encode_to_vec();
        let spool = (impulse.output_capture_mode == OutputCaptureMode::Spool as i32)
            .then(|| tempfile::NamedTempFile::new_in(codebase).unwrap());

        let mut command = Command::new(&exe);
        command.args([
            "__run-tool",
            "--gait-dir",
            gait_dir,
            "--codebase",
            codebase,
            "--session",
            "seatbelt-enforce-test",
            "--tool",
            tool,
        ]);
        if let Some(spool) = spool.as_ref() {
            command.arg("--output-spool").arg(spool.path());
        }
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn gait ({exe:?}): {e}\nSet GAIT_BIN or run `cargo build -p gait-bin`"));

        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&impulse_bytes).unwrap();
        drop(stdin);

        let out = child.wait_with_output().unwrap();
        if !out.status.success() {
            panic!(
                "gait __run-tool ({exe:?}) exited {}: stderr={}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let response = HandResponse::decode(out.stdout.as_slice()).expect("valid hand response");
        let feedback = match response.outcome {
            Some(hand_response::Outcome::Feedback(feedback)) => feedback,
            other => panic!("expected hand Feedback, got {other:?}"),
        };
        let output = match spool.as_ref() {
            Some(spool) => std::fs::read_to_string(spool.path()).unwrap(),
            None => feedback_string(&feedback),
        };
        (feedback, output)
    }

    /// Build an Impulse for `shell` with confined reads (read_all=false).
    /// `readable` contains the codebase path. `network_mode` selects network policy.
    fn shell_impulse(codebase: &str, cmd: &str, network_mode: Mode) -> Impulse {
        Impulse {
            tool: "shell".into(),
            args: Some(
                serde_json::from_value(
                    serde_json::json!({ "cmd": cmd, "reason": "confined-read enforcement test" }),
                )
                .expect("valid shell args struct"),
            ),
            requested: Some(Scope {
                read_all: false,
                readable: vec![codebase.into()],
                writable: vec![codebase.into()],
                network: Some(NetworkScope {
                    mode: network_mode as i32,
                    hosts: vec![],
                }),
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            prefetch: None,
            output_capture_mode: OutputCaptureMode::Spool as i32,
            output_presentation: OutputPresentation::Unspecified as i32,
        }
    }

    /// Extract the string value from a Feedback result, panicking if absent.
    fn feedback_string(fb: &Feedback) -> String {
        let val = fb.result.as_ref().expect("Feedback.result must be set");
        match &val.kind {
            Some(Kind::StringValue(s)) => s.clone(),
            Some(Kind::StructValue(s)) => serde_json::to_value(s)
                .map(|v| v.to_string())
                .unwrap_or_default(),
            other => panic!("unexpected result kind: {other:?}"),
        }
    }

    /// Use the gait-rs source tree itself as a stable codebase dir for these tests.
    fn codebase() -> String {
        // manifest_dir is gait-rs/ (the gait-core package root)
        std::env::var("CARGO_MANIFEST_DIR").unwrap()
    }

    // ── (a) exec works ────────────────────────────────────────────────────────
    //
    // A `shell echo hi` hand process is sealed with read_all=false. dyld must
    // be able to load /usr/lib, /usr/share/dyld, and the shared cache under
    // /private/var/db/dyld — all listed in platform_read_defaults().
    // If exec breaks, the hand exits non-zero and the test panics in run_hand().
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires gait binary and macOS Seatbelt"]
    fn confined_exec_succeeds() {
        let cb = codebase();
        let impulse = shell_impulse(&cb, "echo hi", Mode::Deny);
        let (_fb, result) = run_hand(&cb, "shell", impulse);
        // The shell tool returns a JSON object; the output field should contain "hi"
        assert!(
            result.contains("hi"),
            "exec under confined reads must succeed — got: {result}"
        );
    }

    // ── (b) in-scope read works ───────────────────────────────────────────────
    //
    // A `read` tool call for a file that IS in `readable` must succeed and return
    // the file content. We read Cargo.toml from the gait-rs package root.
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires gait binary and macOS Seatbelt"]
    fn confined_in_scope_read_succeeds() {
        let cb = codebase();
        let impulse = Impulse {
            tool: "read".into(),
            args: Some(
                serde_json::from_value(serde_json::json!({ "file_path": "Cargo.toml" }))
                    .expect("valid read args"),
            ),
            requested: Some(Scope {
                read_all: false,
                readable: vec![cb.clone()],
                writable: vec![],
                network: Some(NetworkScope {
                    mode: Mode::Deny as i32,
                    hosts: vec![],
                }),
                local_bind: false,
                read_deny: None,
                write_deny: None,
            }),
            prefetch: None,
            output_capture_mode: OutputCaptureMode::Returned as i32,
            output_presentation: OutputPresentation::Unspecified as i32,
        };
        let (_fb, result) = run_hand(&cb, "read", impulse);
        assert!(
            result.contains("gait-core"),
            "in-scope read must return file content — got: {result}"
        );
    }

    // ── (c) out-of-scope read denied ─────────────────────────────────────────
    //
    // Write a secret file to a home-directory path BEFORE spawning the hand.
    // The hand's Impulse has `readable=[codebase]` only. The HOME dir is NOT in
    // platform_read_defaults(), so the kernel must deny the read (EACCES/EPERM).
    //
    // We deliberately avoid /tmp because platform_read_defaults() includes /private
    // (full subtree), which resolves to /private/tmp via the /tmp symlink — so
    // /tmp paths are actually readable in confined-read mode. The home directory
    // (/Users/<user>) is truly out-of-scope.
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires gait binary and macOS Seatbelt"]
    fn confined_out_of_scope_read_denied() {
        // Write the secret BEFORE the hand is sealed.
        // Use the home dir — it's outside all platform_read_defaults() subtrees.
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let secret_path = format!("{home}/.gait-secret-test-{}", std::process::id());
        std::fs::write(&secret_path, b"s3cr3t").expect("pre-test secret write must succeed");

        let cb = codebase();
        // Use `shell cat` so we also exercise the denied-detection in run_tool.rs
        let impulse = shell_impulse(&cb, &format!("cat {secret_path}"), Mode::Deny);
        let (_fb, result) = run_hand(&cb, "shell", impulse);

        // Clean up AFTER the hand exits (the hand can't write here but we can)
        let _ = std::fs::remove_file(&secret_path);

        assert!(
            !result.contains("s3cr3t"),
            "out-of-scope read must NOT return the secret content — got: {result}"
        );
        // Seatbelt denies the read; the shell output should contain "Permission denied"
        // or "Operation not permitted".
        let denied_in_output = result.contains("Permission denied")
            || result.contains("Operation not permitted")
            || result.contains("error");
        assert!(
            denied_in_output,
            "out-of-scope read must signal denial — got: {result}"
        );
    }

    // ── (d) DNS still works ───────────────────────────────────────────────────
    //
    // Under confined-read + network-all scope, DNS resolution must work. The
    // platform_read_defaults() list includes /etc, /private/etc, /private/var/db/timezone,
    // and the mDNSResponder mach-lookup stanza is emitted for network-allow scopes.
    // We use `nslookup example.com` (always available on macOS) as the DNS probe.
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires gait binary and macOS Seatbelt"]
    fn confined_dns_still_works() {
        let cb = codebase();
        // nslookup will exit 0 and print the resolved IP when DNS works
        let impulse = shell_impulse(&cb, "nslookup example.com", Mode::All);
        let (_fb, result) = run_hand(&cb, "shell", impulse);
        assert!(
            result.contains("example.com") || result.contains("93.184"),
            "DNS resolution must succeed under confined reads + network-all — got: {result}"
        );
        assert!(
            !result.contains("SERVFAIL") && !result.contains("connection timed out"),
            "DNS must not fail — got: {result}"
        );
    }

    // ── (e) the machine identity dir is denied by the real hand seal ──────────
    //
    // The other deny test (`sealed_process_cannot_read_a_denied_folder` in the
    // sandbox crate) goes through `sandbox-exec`; gait itself seals in-process
    // via `sandbox_apply`, which once dropped trailing `deny` rules. This test
    // runs the real `gait __run-tool` hand with a blanket-read scope (the case
    // where only the deny rule stands between the shell and the folder), a
    // scratch machine dir named by MACHINE_IDENTITY_DIR, and a `cat` through
    // the shell tool. The folder lives under HOME, not /tmp, so no symlink
    // resolution is involved. The control run, with the variable unset, must
    // read the same file, so a pass means the machine-dir rule itself denied.
    // Needs a `gait` built from this tree: an older binary has no machine-dir
    // rule and fails the denial assertion, so point GAIT_BIN at a fresh build
    // (cargo-slot builds worktrees into their own target dir).
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires gait binary and macOS Seatbelt"]
    fn machine_dir_denied_under_real_seal() {
        let home = std::env::var("HOME").expect("HOME must be set");
        let machine = tempfile::Builder::new()
            .prefix(".gait-machine-dir-test-")
            .tempdir_in(&home)
            .expect("scratch machine dir under HOME");
        let marker = "m4ch1ne-dir-marker";
        let file = machine.path().join("scratch.txt");
        std::fs::write(&file, marker).unwrap();

        let cb = codebase();
        let blanket_read = |cmd: &str| {
            let mut impulse = shell_impulse(&cb, cmd, Mode::Deny);
            impulse.requested.as_mut().unwrap().read_all = true;
            impulse
        };
        let cat = format!("cat {}", file.display());

        let (_fb, control) = run_hand(&cb, "shell", blanket_read(&cat));
        assert!(
            control.contains(marker),
            "control: without MACHINE_IDENTITY_DIR the blanket-read hand must read the file — got: {control}"
        );

        let (_fb, denied) = run_hand_with_env(
            &cb,
            &cb,
            "shell",
            blanket_read(&cat),
            &[("MACHINE_IDENTITY_DIR", machine.path())],
        );
        assert!(
            !denied.contains(marker),
            "the machine dir must not be readable through the shell — got: {denied}"
        );
        assert!(
            denied.contains("Operation not permitted") || denied.contains("Permission denied"),
            "the denial must show up in the output — got: {denied}",
        );
    }

    // ── (f) a configured deny path is denied by the real hand seal ────────────
    //
    // Keys kept in a folder the hand has no built-in rule for are protected by
    // listing the folder under `sandbox.deny.read` in the gait dir's
    // `gait.jsonc`: an absolute path without glob characters becomes a kernel
    // deny subpath. The list is authoritative once present, so a real config
    // repeats the defaults it still wants. Same shape as (e): a blanket-read
    // scope, a `cat` through the shell tool, and a control run without the
    // config that must read the file.
    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires gait binary and macOS Seatbelt"]
    fn configured_deny_path_denied_under_real_seal() {
        let home = std::env::var("HOME").expect("HOME must be set");
        let keys = tempfile::Builder::new()
            .prefix(".gait-keys-dir-test-")
            .tempdir_in(&home)
            .expect("scratch keys dir under HOME");
        let marker = "k3ys-dir-marker";
        let file = keys.path().join("scratch.txt");
        std::fs::write(&file, marker).unwrap();

        let plain_gait_dir = tempfile::tempdir().expect("gait dir without config");
        let configured_gait_dir = tempfile::tempdir().expect("gait dir with deny config");
        std::fs::write(
            configured_gait_dir.path().join("gait.jsonc"),
            serde_json::json!({ "sandbox": { "deny": { "read": [keys.path()] } } }).to_string(),
        )
        .unwrap();

        let cb = codebase();
        let cat = format!("cat {}", file.display());
        let run = |gait_dir: &std::path::Path| {
            let mut impulse = shell_impulse(&cb, &cat, Mode::Deny);
            impulse.requested.as_mut().unwrap().read_all = true;
            run_hand_with_env(&cb, gait_dir.to_str().unwrap(), "shell", impulse, &[])
        };

        let (_fb, control) = run(plain_gait_dir.path());
        assert!(
            control.contains(marker),
            "control: without the config the blanket-read hand must read the file — got: {control}"
        );

        let (_fb, denied) = run(configured_gait_dir.path());
        assert!(
            !denied.contains(marker),
            "a configured deny path must not be readable through the shell — got: {denied}"
        );
        assert!(
            denied.contains("Operation not permitted") || denied.contains("Permission denied"),
            "the denial must show up in the output — got: {denied}",
        );
    }
}

#[cfg(target_os = "macos")]
mod parent_swap_tests {
    use std::process::Command;

    /// A sealed shell cannot rename a parent of a denied gait dir away.
    /// The gait dir is `<root>/gh/gd`; the seal allows writes under `<root>`
    /// and denies the gait dir. The parent test creates the temp root and runs
    /// this same test in a child process, so the seal never touches the shared
    /// test process. macOS only (Seatbelt); it does not run on Linux.
    #[test]
    #[ignore = "seals the process — run with: cargo test --test seatbelt_seal -- --ignored --test-threads=1"]
    fn a_sealed_shell_cannot_swap_a_denied_parent() {
        match std::env::var("GAIT_SEATBELT_CHILD_ROOT") {
            Err(_) => {
                let tmp = tempfile::tempdir().expect("temp root");
                let root = tmp.path();
                std::fs::create_dir_all(root.join("gh").join("gd")).unwrap();
                std::fs::create_dir_all(root.join("sibling")).unwrap();
                let exe = std::env::current_exe().expect("current test exe");
                let out = Command::new(exe)
                    .args([
                        "--exact",
                        "parent_swap_tests::a_sealed_shell_cannot_swap_a_denied_parent",
                        "--ignored",
                        "--nocapture",
                        "--test-threads=1",
                    ])
                    .env("GAIT_SEATBELT_CHILD_ROOT", root)
                    .output()
                    .expect("spawn child test process");
                print!("{}", String::from_utf8_lossy(&out.stdout));
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
                assert!(out.status.success(), "child test process failed");
                let stdout = String::from_utf8_lossy(&out.stdout);
                assert!(
                    stdout.contains("1 passed"),
                    "child must run exactly one test — got stdout: {stdout}"
                );
                assert!(
                    root.join("sibling2").exists(),
                    "positive control: sibling must have been renamed to sibling2"
                );
                assert!(
                    root.join("gh").join("gd").exists(),
                    "the gait dir must still be in place"
                );
                assert!(
                    !root.join("x").exists(),
                    "the denied parent must not have been moved to x"
                );
            }
            Ok(root) => child_body(std::path::PathBuf::from(root)),
        }
    }

    fn child_body(root: std::path::PathBuf) {
        let root = root.as_path();
        let gait_dir = root.join("gh").join("gd");
        let scope = gait_core::sandbox::SandboxScope {
            read_all: true,
            writable: vec![root.to_path_buf()],
            write_deny: gait_core::sandbox::DenyPaths {
                paths: vec![gait_dir.clone()],
            },
            ..Default::default()
        };
        let status = gait_core::sandbox::platform_sandbox()
            .apply(&scope)
            .unwrap();
        assert!(
            matches!(status, gait_core::sandbox::SandboxStatus::Active),
            "Expected Active, got: {status:?}"
        );
        let control = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "mv {} {}",
                root.join("sibling").display(),
                root.join("sibling2").display()
            ))
            .output()
            .unwrap();
        eprint!("{}", String::from_utf8_lossy(&control.stderr));
        assert!(
            control.status.success(),
            "positive control: renaming the sibling must succeed under the seal"
        );
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "mv {} {}",
                root.join("gh").display(),
                root.join("x").display()
            ))
            .output()
            .unwrap();
        assert!(!out.status.success(), "the denied parent was moved");
        assert!(gait_dir.exists(), "the gait dir must still be in place");
    }
}
